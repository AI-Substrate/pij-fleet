//! The HTTP accept loop, with an idle-connection timeout.
//!
//! `axum::serve` keeps an idle keep-alive connection open forever. On
//! 2026-09-27 one client (a dev server that never finished its responses)
//! leaked about 150 connections a minute into the daemon, which first froze it
//! at launchd's 256 open-file limit and would have frozen it again at any
//! limit. hyper's header read timeout closes a connection that has waited that
//! long for its NEXT request head. It is armed only between requests, so a
//! request in flight (a long-poll, a spawn wait) is never cut by it.

use std::future::Future;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::Router;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tower_service::Service;

/// How long a connection may sit between requests before the daemon closes it.
pub(crate) const IDLE_CONNECTION_TIMEOUT: Duration = Duration::from_secs(60);
const ACCEPT_ERROR_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Serve `router` until `shutdown` resolves, then drain open connections for
/// at most `drain`, and drop whatever is still open (F242).
///
/// Each request carries `ConnectInfo<SocketAddr>`, as
/// `into_make_service_with_connect_info` provided (plan 156 adopt reads it).
///
/// The drain lets a request in flight finish, but a stream never does (`pij
/// tail`, the extensions' event streams: 86 open on the live fleet), and an
/// unbounded wait kept the daemon from ever exiting on SIGINT. After `drain`
/// each remaining connection is dropped, which closes its socket; its client
/// sees the stream end and reconnects to the next daemon.
pub(crate) async fn serve(
    listener: TcpListener,
    router: Router,
    idle: Duration,
    drain: Duration,
    shutdown: impl Future<Output = ()> + Send,
) -> String {
    let make_service = router.into_make_service_with_connect_info::<SocketAddr>();
    let listener_address = match listener.local_addr() {
        Ok(address) => Some(address),
        Err(error) => {
            eprintln!("pij-rs: could not read HTTP listener address: {error}");
            None
        }
    };
    let address = listener_address.map_or_else(
        || "unknown address".to_string(),
        |address| address.to_string(),
    );
    eprintln!("pij-rs: HTTP listener started: {address}");
    let graceful = GracefulShutdown::new();
    let (drained, closed) = tokio::sync::watch::channel(());
    let mut shutdown = std::pin::pin!(shutdown);
    let mut last_accept_error = None;
    let mut suppressed_accept_errors = 0u64;
    loop {
        let (stream, remote) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    let now = Instant::now();
                    if last_accept_error
                        .is_none_or(|last: Instant| now.duration_since(last) >= ACCEPT_ERROR_LOG_INTERVAL)
                    {
                        eprintln!(
                            "pij-rs: HTTP listener {address} accept failed: {error} \
                             ({} repeated errors suppressed)",
                            suppressed_accept_errors
                        );
                        last_accept_error = Some(now);
                        suppressed_accept_errors = 0;
                    } else {
                        suppressed_accept_errors = suppressed_accept_errors.saturating_add(1);
                    }
                    if !is_connection_error(&error) {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        let mut connection_make_service = make_service.clone();
        let watcher = graceful.watcher();
        let mut closed = closed.clone();
        tokio::spawn(async move {
            std::future::poll_fn(|cx| {
                Service::<SocketAddr>::poll_ready(&mut connection_make_service, cx)
            })
            .await
            .expect("ConnectInfo make-service readiness is infallible");
            let service = connection_make_service
                .call(remote)
                .await
                .expect("ConnectInfo make-service call is infallible");
            let mut builder = Builder::new(TokioExecutor::new());
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout(idle);
            let connection = builder
                .serve_connection_with_upgrades(
                    TokioIo::new(stream),
                    TowerToHyperService::new(service),
                )
                .into_owned();
            let connection = watcher.watch(connection);
            tokio::select! {
                _ = connection => {}
                _ = closed.changed() => {}
            }
        });
    }
    drop(listener);
    eprintln!("pij-rs: HTTP listener accept loop ended: {address}");
    let _ = tokio::time::timeout(drain, graceful.shutdown()).await;
    drop(drained);
    address
}

pub(crate) fn spawn_listeners(
    listeners: impl IntoIterator<Item = TcpListener>,
    router: Router,
    idle: Duration,
    drain: Duration,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> JoinSet<String> {
    let mut tasks = JoinSet::new();
    for listener in listeners {
        let router = router.clone();
        let mut stop = shutdown.clone();
        tasks.spawn(async move {
            serve(listener, router, idle, drain, async move {
                let _ = stop.wait_for(|stopping| *stopping).await;
            })
            .await
        });
    }
    tasks
}

fn is_connection_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::time::{Duration, Instant};

    use axum::Router;
    use axum::body::{Body, Bytes};
    use axum::extract::ConnectInfo;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;
    use tokio_stream::StreamExt;

    const IDLE: Duration = Duration::from_millis(300);
    const DRAIN: Duration = Duration::from_secs(2);

    struct Served {
        addr: SocketAddr,
        stop: tokio::sync::oneshot::Sender<()>,
        served: JoinHandle<String>,
    }

    async fn start() -> (SocketAddr, tokio::sync::oneshot::Sender<()>) {
        let served = serving().await;
        (served.addr, served.stop)
    }

    async fn serving() -> Served {
        let router = Router::new()
            .route("/fast", get(|| async { "fast" }))
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(IDLE * 4).await;
                    "slow"
                }),
            )
            .route(
                "/peer",
                get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
            )
            .route(
                "/stream",
                get(|| async {
                    // One line, then never another and never an end: a tail.
                    let open = tokio_stream::once(Ok::<_, std::io::Error>(Bytes::from("open\n")));
                    Body::from_stream(
                        open.chain(tokio_stream::pending::<Result<Bytes, std::io::Error>>()),
                    )
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let served = tokio::spawn(super::serve(listener, router, IDLE, DRAIN, async {
            let _ = stopped.await;
        }));
        Served { addr, stop, served }
    }

    /// F242: a stream that never ends (a `pij tail`) holds the stop for at most
    /// the drain, then is dropped: its client reads the end of the stream.
    #[tokio::test]
    async fn an_open_stream_does_not_hold_the_stop() {
        let Served { addr, stop, served } = serving().await;
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(b"GET /stream HTTP/1.1\r\nHost: t\r\n\r\n")
            .await
            .expect("write");
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains("open") {
            let mut buffer = [0; 1024];
            let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
                .await
                .expect("the stream opens")
                .expect("read");
            assert_ne!(read, 0, "the stream is open");
            seen.extend_from_slice(&buffer[..read]);
        }
        let started = Instant::now();
        let _ = stop.send(());
        tokio::time::timeout(DRAIN + Duration::from_secs(5), served)
            .await
            .expect("the stop is not held by the stream")
            .expect("serve");
        assert!(started.elapsed() >= DRAIN, "the stream had the drain");
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest))
            .await
            .expect("the stream was dropped")
            .expect("read");
    }

    /// F242: a request in flight when the stop comes still gets its answer.
    #[tokio::test]
    async fn a_request_in_flight_completes_inside_the_drain() {
        let Served { addr, stop, served } = serving().await;
        // A request whose answer (IDLE * 4) takes longer than the stop takes
        // to come, and less than the drain.
        let slow = tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream
                .write_all(b"GET /slow HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
                .await
                .expect("write");
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).await.expect("read");
            String::from_utf8_lossy(&answer).into_owned()
        });
        tokio::time::sleep(IDLE / 3).await;
        let _ = stop.send(());
        let answer = slow.await.expect("slow request");
        assert!(answer.ends_with("slow"), "{answer}");
        tokio::time::timeout(DRAIN + Duration::from_secs(5), served)
            .await
            .expect("the stop")
            .expect("serve");
    }

    async fn request(stream: &mut TcpStream, path: &str) -> String {
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: t\r\n\r\n").as_bytes())
            .await
            .expect("write");
        let mut buffer = vec![0; 4096];
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
            .await
            .expect("response within 5 s")
            .expect("read");
        String::from_utf8_lossy(&buffer[..read]).into_owned()
    }

    #[tokio::test]
    async fn an_idle_keep_alive_connection_is_closed() {
        let (addr, _stop) = start().await;
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        assert!(request(&mut stream, "/fast").await.ends_with("fast"));
        // Keep-alive: the server now waits for the next request head. After the
        // idle timeout it must close, which the client reads as EOF.
        let mut buffer = [0; 64];
        let read = tokio::time::timeout(IDLE * 10, stream.read(&mut buffer))
            .await
            .expect("server closed the idle connection");
        assert_eq!(read.expect("read"), 0);
    }

    #[tokio::test]
    async fn a_request_in_flight_longer_than_the_timeout_is_not_cut() {
        let (addr, _stop) = start().await;
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        assert!(request(&mut stream, "/slow").await.ends_with("slow"));
    }

    #[tokio::test]
    async fn requests_still_carry_the_peer_address() {
        let (addr, _stop) = start().await;
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        let local = stream.local_addr().expect("local").to_string();
        assert!(request(&mut stream, "/peer").await.ends_with(&local));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn a_second_listener_serves_while_the_first_request_is_in_flight() {
        let local_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback bind");
        let local_addr = local_listener.local_addr().expect("loopback address");
        let remote_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("second loopback bind");
        let remote_addr = remote_listener
            .local_addr()
            .expect("second loopback address");
        let router = Router::new()
            .route("/fast", get(|| async { "fast" }))
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(IDLE * 4).await;
                    "slow"
                }),
            );
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let mut listeners = super::spawn_listeners(
            [local_listener, remote_listener],
            router,
            IDLE,
            DRAIN,
            shutdown,
        );
        let busy = tokio::spawn(async move {
            let mut stream = TcpStream::connect(local_addr).await.expect("local connect");
            request(&mut stream, "/slow").await
        });
        tokio::time::sleep(IDLE / 3).await;
        let mut remote = TcpStream::connect(remote_addr)
            .await
            .expect("remote connect");
        let remote_response =
            tokio::time::timeout(Duration::from_secs(2), request(&mut remote, "/fast"))
                .await
                .expect("remote listener responds while the local request is in flight");
        let busy_response = busy.await.expect("local request");
        let _ = stop.send(true);
        while listeners.join_next().await.is_some() {}

        assert!(remote_response.ends_with("fast"));
        assert!(busy_response.ends_with("slow"));
    }
}
