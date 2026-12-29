//! Private daemon, real CLI, job runner and restart, without CLI home setup.
use pij_core::config::{AdapterChoice, Adapters, Config};
use pij_core::model::{Harness, SeatDescriptor};
use pij_core::orchestration::{Project, ProjectUpdate};
use pij_daemon::{boot, build_services};
use pij_testkit::{FreshStore, fresh_dir, time::scaled};
use std::fs;
use std::path::Path;
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_pij-rs");

async fn cli(root: &Path, addr: &str, argv: &[&str]) -> String {
    let out = tokio::process::Command::new(BIN)
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("COPILOT_HOME", root.join(".copilot"))
        .arg("--state-dir")
        .arg(root)
        .args(["--addr", addr, "fyi-plugins"])
        .args(argv)
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[tokio::test]
async fn a_watch_survives_restart_and_handover_then_stops_when_approval_lapses() {
    let db = FreshStore::new();
    let root = fresh_dir("plugin-watch").canonicalize().unwrap();
    let mut config = Config {
        adapters: Adapters {
            registry: AdapterChoice::Real,
            spine: AdapterChoice::Real,
            queue: AdapterChoice::Real,
            liveness: AdapterChoice::Real,
            ..Default::default()
        },
        store_path: db.path(),
        bind_addr: "127.0.0.1:0".into(),
        ..Default::default()
    };
    let services = build_services(&config, &root.join("signals"))
        .await
        .unwrap();
    for seat in ["pij-first", "pij-second"] {
        services
            .registry
            .put(SeatDescriptor::new(
                seat,
                Harness::Omp,
                root.to_string_lossy(),
            ))
            .await
            .unwrap();
    }
    let store = services.watchdogs();
    store
        .create_project(&Project {
            slug: "demo".into(),
            description: None,
            repo: Some(root.display().to_string()),
            plan_path: None,
            prime_id: Some("pij-first".into()),
            created_by: "pij-first".into(),
            created_at: 1,
        })
        .await
        .unwrap();
    let watch = root.join("watch");
    let gate = root.join("go");
    nix::unistd::mkfifo(
        &gate,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    fs::write(
        &watch,
        r#"#!/bin/sh
echo start >> starts
"$1" bg emit before || exit 1
read -r go < go || exit 1
"$1" bg emit after || exit 1
exec /bin/sleep 20
"#,
    )
    .unwrap();
    fs::create_dir(root.join(".pij")).unwrap();
    fs::write(
        root.join(".pij/fyi-plugins.toml"),
        format!("[plugin.news]\nwatch=['./watch','{BIN}']\non_event=true"),
    )
    .unwrap();
    let daemon = boot(&config, root.clone()).await.unwrap();
    config.bind_addr = daemon.addr.to_string();
    let addr = &config.bind_addr;
    let denied = tokio::process::Command::new(BIN)
        .current_dir(&root)
        .env_clear()
        .env("HOME", &root)
        .arg("--state-dir")
        .arg(&root)
        .args([
            "--addr",
            addr,
            "fyi-plugins",
            "fire",
            "repo-health",
            "--text",
            "not allowed",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        !denied.status.success() && String::from_utf8_lossy(&denied.stdout).contains("on_event"),
        "{denied:?}"
    );
    cli(&root, addr, &["approve", "news"]).await;
    let wait = |seat: &'static str, text: &'static str| {
        let store = store.clone();
        async move {
            tokio::time::timeout(scaled(Duration::from_secs(10)), async {
                loop {
                    let pending = store.pending_fyis(&seat.into()).await.unwrap();
                    if pending.len() == 1 && pending[0].body.contains(text) {
                        return pending[0].body.clone();
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect(text)
        }
    };
    wait("pij-first", "before").await;
    daemon.shutdown().await.unwrap();
    store
        .update_project(
            "demo",
            &ProjectUpdate {
                prime_id: Some(Some("pij-second".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let daemon = boot(&config, root.clone()).await.unwrap();
    cli(&root, addr, &["approve", "news"]).await;
    use std::io::Write;
    let mut pipe = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(gate)
        .unwrap();
    pipe.write_all(b"go\n").unwrap();
    wait("pij-second", "after").await;
    let out = tokio::process::Command::new("/bin/sh")
        .current_dir(&root)
        .env_clear()
        .env("HOME", &root)
        .args([
            "-c",
            r#"exec "$1" --state-dir "$2" --addr "$3" fyi-plugins fire news --text hook"#,
            "hook",
            BIN,
            root.to_str().unwrap(),
            addr,
        ])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = wait("pij-second", "3 events").await;
    assert!(
        text.contains("before") && text.contains("after") && text.contains("hook"),
        "{text}"
    );
    assert_eq!(fs::read_to_string(root.join("starts")).unwrap(), "start\n");
    assert!(
        store
            .pending_fyis(&"pij-first".into())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        services
            .queue
            .flushable_fyi_count(&"pij-second".into())
            .await
            .unwrap(),
        0
    );
    fs::write(&watch, "#!/bin/sh\necho changed").unwrap();
    let jobs =
        pij_store::background::SqliteBackground::new(pij_store::open(&db.path()).await.unwrap());
    tokio::time::timeout(scaled(Duration::from_secs(12)), async {
        while jobs.plugin_watch("demo:news").await.unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("changed watcher stopped");
    fs::write(
        &watch,
        "#!/bin/sh\nif test -f healthy; then exec /bin/sleep 30; fi\nexit 7\n",
    )
    .unwrap();
    cli(&root, addr, &["approve", "news"]).await;
    let failure = wait("pij-second", "watch failed").await;
    assert!(
        failure.contains("exit 7") && failure.contains("3 events"),
        "{failure}"
    );
    let status = store.plugin_status("demo", "news", None).await.unwrap();
    assert!(status.watch_retry_ms > 0);
    fs::write(root.join("healthy"), "").unwrap();
    cli(&root, addr, &["approve", "news"]).await;
    assert_eq!(
        store
            .plugin_status("demo", "news", None)
            .await
            .unwrap()
            .watch_retry_ms,
        0
    );
    assert!(jobs.plugin_watch("demo:news").await.unwrap().is_some());
    fs::write(
        root.join(".pij/fyi-plugins.toml"),
        format!("[plugin.news]\nwatch=['./watch','{BIN}']\non_event=true\nenabled=false"),
    )
    .unwrap();
    tokio::time::timeout(scaled(Duration::from_secs(12)), async {
        while jobs.plugin_watch("demo:news").await.unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("disabled watcher stopped");
    daemon.shutdown().await.unwrap();
    fs::remove_dir_all(root).unwrap();
}
