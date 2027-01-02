use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Json, State};
use axum::http::HeaderMap;
use axum::routing::post;
use pij_core::config::PeerDefinition;
use pij_core::error::Result;
use pij_core::model::{
    DeliveryOrigin, Destination, Envelope, Event, Harness, Job, JobId, Outcome, Pane, ProcIdentity,
    Receipt, SeatDescriptor,
};
use pij_core::ports::{DeliveryAck, DeliveryEnqueue, Queue, Registry, SeatFilter, Spine, TmuxPort};
use pij_core::wire::{self, WireEvent};
use pij_testkit::fakes::{FakeLiveness, FakeQueue, FakeRegistry, FakeSpine, FakeTmux};

use super::*;
use crate::federation::{FederationPolicy, FederationService, WorkerStep};

#[derive(Default)]
struct CountingQueue {
    jobs: Mutex<Vec<Job>>,
}

impl CountingQueue {
    fn jobs(&self) -> Vec<Job> {
        self.jobs.lock().expect("queue mutex").clone()
    }
}

#[async_trait]
impl Queue for CountingQueue {
    async fn note_delivered(
        &self,
        _recipient: &SeatId,
        _msg_id: &str,
        _sender_machine: Option<&str>,
        _sender: &SeatId,
        _origin: DeliveryOrigin,
    ) -> Result<Option<DeliveryOrigin>> {
        // The counting request fixture models no ledger. Claiming would be a lie
        // about a path it does not have; refusing keeps the fixture honest, and
        // this route never direct-delivers in these tests.
        Err(pij_core::error::PijError::Adapter {
            adapter: "test/counting-queue".to_string(),
            message: "the counting request fixture does not model delivered ids".to_string(),
        })
    }

    async fn forget_delivered(
        &self,
        _recipient: &SeatId,
        _msg_id: &str,
        _sender_machine: Option<&str>,
        _sender: &SeatId,
    ) -> Result<()> {
        Ok(())
    }

    async fn admitted(
        &self,
        recipient: &SeatId,
        msg_id: &str,
        sender_machine: Option<&str>,
        sender: &SeatId,
    ) -> Result<bool> {
        let kind = format!("delivery:{}", recipient.as_str());
        Ok(self.jobs.lock().expect("queue mutex").iter().any(|job| {
            job.kind == kind
                && job.dedupe_key == msg_id
                && job.dedupe_origin.as_deref() == sender_machine
                && serde_json::from_str::<serde_json::Value>(&job.payload)
                    .is_ok_and(|payload| payload["from"] == sender.as_str())
        }))
    }

    async fn enqueue(&self, job: Job) -> Result<JobId> {
        let mut jobs = self.jobs.lock().expect("queue mutex");
        jobs.push(job);
        Ok(JobId(jobs.len() as u64))
    }

    async fn enqueue_delivery(&self, job: Job) -> Result<DeliveryEnqueue> {
        // Delegates to `enqueue` now that EVERY arrival consults the ledger, not
        // only forwarded ones (review F3). This fixture counts request-path
        // enqueues; it models no delivered ids, so it can never answer
        // AlreadyDelivered — and saying so by delegating is honest, where
        // refusing would make the request path 500 on its own success case.
        let id = self.enqueue(job).await?;
        Ok(DeliveryEnqueue::Queued {
            job_id: id,
            not_before_ms: 0,
        })
    }

    async fn claim(&self, _kinds: &[String], _worker: &str) -> Result<Option<(JobId, Job)>> {
        Ok(None)
    }

    async fn peek(&self, _kinds: &[String]) -> Result<Option<(JobId, Job)>> {
        Ok(None)
    }

    async fn next_claimable_in(
        &self,
        _kinds: &[String],
        _since: std::time::SystemTime,
    ) -> Result<Option<Duration>> {
        Ok(None)
    }

    async fn claimed_delivery(&self, _job: JobId) -> Result<Option<Job>> {
        Ok(None)
    }

    async fn terminal_delivery_state(
        &self,
        _job: JobId,
        _recipient: &SeatId,
    ) -> Result<Option<&'static str>> {
        Err(PijError::Adapter {
            adapter: "test/counting-queue".into(),
            message: "enqueue-only fixture cannot inspect terminal deliveries".into(),
        })
    }

    async fn heartbeat_delivery(
        &self,
        _job: JobId,
        _recipient: &SeatId,
        _attempt: u32,
    ) -> Result<bool> {
        Err(PijError::Adapter {
            adapter: "test/counting-queue".into(),
            message: "enqueue-only fixture cannot heartbeat deliveries".into(),
        })
    }

    async fn ack(&self, _job: JobId, _outcome: Outcome) -> Result<()> {
        Ok(())
    }

    async fn ack_delivery(&self, _job: JobId, _origin: DeliveryOrigin) -> Result<DeliveryAck> {
        Err(pij_core::error::PijError::Adapter {
            adapter: "test/counting-queue".to_string(),
            message: "the request path must not delivery-ack: it never claims".to_string(),
        })
    }

    /// This counter only ever observes the REQUEST path, which enqueues and
    /// returns; nothing here claims, so nothing here can retry. Refusing rather
    /// than silently succeeding keeps that true: if a future route learns to
    /// retry, this test fails loudly instead of counting a no-op as a success.
    async fn retry(&self, _job: JobId, _delay: std::time::Duration) -> Result<()> {
        Err(pij_core::error::PijError::Adapter {
            adapter: "test/counting-queue".to_string(),
            message: "the request path must not retry: it never claims".to_string(),
        })
    }

    async fn retire_recipient_jobs(
        &self,
        _recipients: &[SeatId],
        _tombstoned_before_ms: u64,
        _limit: usize,
        _at: u64,
        _spine: &dyn Spine,
    ) -> Result<Vec<Event>> {
        Err(PijError::Adapter {
            adapter: "test/counting-queue".into(),
            message: "enqueue-only fixture cannot retire jobs".into(),
        })
    }
    async fn record_delivery_deferral(
        &self,
        _job: JobId,
        _reason: &str,
        _draft_sha: Option<&str>,
        _at: u64,
        _spine: &dyn Spine,
    ) -> Result<Vec<Event>> {
        Err(PijError::Adapter {
            adapter: "test/counting-queue".into(),
            message: "enqueue-only fixture cannot record delivery deferrals".into(),
        })
    }

    async fn delivery_deferrals(
        &self,
        _recipient: &SeatId,
    ) -> Result<Vec<pij_core::model::DeliveryDeferral>> {
        Err(PijError::Adapter {
            adapter: "test/counting-queue".into(),
            message: "enqueue-only fixture cannot inspect delivery deferrals".into(),
        })
    }

    async fn defer(&self, _job: JobId, _delay: Duration) -> Result<pij_core::ports::DeferOutcome> {
        Err(pij_core::error::PijError::Adapter {
            adapter: "test/counting-queue".to_string(),
            message: "the enqueue-only fixture must not defer".to_string(),
        })
    }

    async fn release_deferred(&self, _job: JobId) -> Result<pij_core::ports::ReleaseOutcome> {
        Err(pij_core::error::PijError::Adapter {
            adapter: "test/counting-queue".to_string(),
            message: "the enqueue-only fixture must not release deferrals".to_string(),
        })
    }
    async fn hold_fyi(
        &self,
        _fyi: &pij_core::fyi::HeldFyi,
        _spine: &dyn Spine,
    ) -> Result<Vec<Event>> {
        Err(pij_core::error::PijError::Adapter {
            adapter: "test/counting-queue".to_string(),
            message: "the enqueue-only fixture does not hold FYIs".to_string(),
        })
    }
    /// Nothing is ever held here, so a ride-along claim finds nothing.
    async fn claim_fyis(
        &self,
        _recipient: &SeatId,
        _via: &str,
        _at: u64,
        _spine: &dyn Spine,
    ) -> Result<(Vec<pij_core::fyi::HeldFyi>, Vec<Event>)> {
        Ok((Vec::new(), Vec::new()))
    }
    async fn enqueue_delivery_carrying_fyis(
        &self,
        job: Job,
        _via: &str,
        _at: u64,
        _attach: pij_core::ports::AttachFyis,
        _spine: &dyn Spine,
    ) -> Result<(DeliveryEnqueue, Vec<Event>)> {
        // Nothing is ever held here: carrying FYIs is an ordinary enqueue.
        Ok((self.enqueue_delivery(job).await?, Vec::new()))
    }
    async fn pending_fyi_count(&self, _recipient: &SeatId) -> Result<u64> {
        Ok(0)
    }

    async fn enqueue_fyi_flush(
        &self,
        _job: Job,
        _via: &str,
        _at: u64,
        _attach: pij_core::ports::AttachFyis,
        _spine: &dyn Spine,
    ) -> Result<(Option<DeliveryEnqueue>, Vec<Event>)> {
        // Nothing is ever held here, so a flush carries nothing.
        Ok((None, Vec::new()))
    }

    async fn read_claimed_fyis(
        &self,
        _recipient: &SeatId,
        _claimed_at_ms: u64,
    ) -> Result<Vec<pij_core::fyi::HeldFyi>> {
        Ok(Vec::new())
    }

    async fn recover_native_delivery(&self, _job: JobId, _recipient: &SeatId) -> Result<bool> {
        Err(PijError::Adapter {
            adapter: "test/counting-queue".into(),
            message: "enqueue-only fixture cannot recover native deliveries".into(),
        })
    }

    async fn claim_extension(
        &self,
        _kinds: &[String],
        _worker: &str,
        _lease: pij_core::ports::ExtensionLease,
        _at: u64,
        _spine: &dyn Spine,
        _recovery_allowed: bool,
    ) -> Result<pij_core::ports::ExtensionClaim> {
        Err(PijError::Adapter {
            adapter: "test/counting-queue".into(),
            message: "enqueue-only fixture cannot claim an extension inbox".into(),
        })
    }

    async fn peek_parked(&self, _kinds: &[String]) -> Result<Vec<pij_core::ports::ParkedDelivery>> {
        Err(PijError::Adapter {
            adapter: "test/counting-queue".into(),
            message: "enqueue-only fixture cannot inspect parked deliveries".into(),
        })
    }

    async fn park_delivery(
        &self,
        _job: JobId,
        _recipient: &SeatId,
        _attempt: u32,
        _evidence: &pij_core::ports::ParkingEvidence<'_>,
        _spine: &dyn Spine,
    ) -> Result<(Option<Job>, Vec<Event>)> {
        Err(PijError::Adapter {
            adapter: "test/counting-queue".into(),
            message: "enqueue-only fixture cannot park deliveries".into(),
        })
    }
}

pub(super) async fn test_services(
    registry: Arc<FakeRegistry>,
    queue: Arc<dyn Queue>,
    spine: Arc<FakeSpine>,
) -> Services {
    let mut services = crate::build_services(
        &pij_core::config::Config::default(),
        std::path::Path::new("/tmp/pij-test-pane-signals"),
    )
    .await
    .expect("fake services");
    let store = services.governance.fixture_store();
    // Hermetic: no test reads the operator's real Claude process records.
    services.claude_homes = Arc::from([]);
    // Nor writes into a shared temp folder, nor meets this machine's disk floor.
    services.transfers = Arc::new(crate::transfers::Transfers::new(
        pij_testkit::fresh_dir("pij-http-transfers").join(crate::transfers::DIR),
        0,
    ));
    // Nor the operator's real cache-proxy sidecar (plan 229): a closed port.
    services.cache_proxy = Arc::new(crate::cache_proxy::CacheProxy::new(
        "http://127.0.0.1:9".to_string(),
    ));
    let bus = Arc::new(crate::events::EventBus::new(spine, 16).expect("event bus"));
    services.registry = Arc::new(crate::events::PublishedFakeRegistry::new(
        registry,
        bus.clone(),
    ));
    services.queue = queue;
    services.spine = bus.clone();
    services.event_bus = bus;
    services.roles = Arc::new(super::role::RoleService::new(
        services.registry.clone(),
        store.clone(),
        services.event_bus.clone(),
    ));
    // This helper scripts core port failures. Atomic-governance tests instead
    // use the complete shared-SQL graph in support/governance_http.rs.
    services.governance = Arc::new(super::governance::GovernanceService::new(
        store.clone(),
        services.event_bus.clone(),
        pij_testkit::fresh_dir("pij-http-governance"),
    ));
    // REBUILD the delivery service from the swapped parts. It was constructed by
    // `build_services` from the ORIGINAL fakes, so overwriting the fields above
    // left it holding a registry, queue and bus that no assertion could see — a
    // fixture that looks injected and is not.
    services.delivery = Arc::new(
        crate::delivery::DeliveryService::new(
            Arc::clone(&services.registry),
            Arc::clone(&services.queue),
            Arc::clone(&services.transport),
            Arc::clone(&services.interaction),
            Arc::clone(&services.event_bus),
        )
        .expect("delivery service"),
    );
    // Likewise the spawn hand-off (F211): its notices go through these parts.
    services.spawn_waits = Arc::new(crate::spawn_waits::SpawnWaits::new(Arc::new(
        crate::spawn_waits::ParentNotice::new(
            Arc::clone(&services.registry),
            Arc::clone(&services.event_bus),
            Arc::clone(&services.delivery),
        ),
    )));
    services.decisions = Arc::new(super::decisions::DecisionService::new(
        store.clone(),
        services.registry.clone(),
        services.event_bus.clone(),
        services.delivery.clone(),
        pij_core::config::AdapterChoice::Fake,
        pij_core::config::AdapterChoice::Fake,
    ));
    services.anomalies = Arc::new(super::anomalies::AnomalyService::new(
        store,
        services.registry.clone(),
        services.event_bus.clone(),
        services.liveness.clone(),
    ));
    services
}

async fn redelivery_fixture() -> (
    sqlx::SqlitePool,
    Services,
    Arc<FakeRegistry>,
    Arc<pij_store::SqliteSpine>,
) {
    let pool = pij_store::open("").await.expect("isolated queue");
    let queue = Arc::new(pij_store::SqliteQueue::new(pool.clone(), 300, 1_024).unwrap());
    let registry = Arc::new(FakeRegistry::new());
    for (id, harness) in [
        ("pij-reader", Harness::Omp),
        ("pij-parent", Harness::Pi),
        ("pij-stranger", Harness::Pi),
    ] {
        let mut seat = SeatDescriptor::new(id, harness, "/abs/tree");
        if id == "pij-reader" {
            seat.parent = Some("pij-parent".into());
        }
        registry.put(seat).await.unwrap();
    }
    let spine = Arc::new(pij_store::SqliteSpine::new(pool.clone()));
    let bus = Arc::new(crate::events::EventBus::new(spine.clone(), 32).unwrap());
    let mut services = test_services(registry.clone(), queue, Arc::new(FakeSpine::new())).await;
    services.registry = Arc::new(crate::events::PublishedFakeRegistry::new(
        registry.clone(),
        bus.clone(),
    ));
    services.spine = bus.clone();
    services.event_bus = bus.clone();
    services.roles = Arc::new(super::role::RoleService::new(
        services.registry.clone(),
        pij_store::SqliteOrchestration::new(pool.clone()),
        bus.clone(),
    ));
    services.delivery = Arc::new(
        crate::delivery::DeliveryService::new(
            services.registry.clone(),
            services.queue.clone(),
            services.transport.clone(),
            services.interaction.clone(),
            bus,
        )
        .unwrap(),
    );
    for id in ["lost-body", "successor"] {
        services
            .delivery
            .accept(Msg {
                from: "pij-parent".into(),
                from_machine: None,
                to: "pij-reader".into(),
                body: format!("body for {id}"),
                command: None,
                msg_id: id.into(),
                in_reply_to: None,
            })
            .await
            .unwrap();
    }
    (pool, services, registry, spine)
}

async fn redelivery_request(request: reqwest::RequestBuilder) -> serde_json::Value {
    request
        .bearer_auth("key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .expect("machine-decodable inbox envelope")
}

#[tokio::test]
async fn redelivery_heartbeat_renews_only_claim_age_until_consumption() {
    let (pool, services, _, spine) = redelivery_fixture().await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let inbox = format!("http://{addr}/v1/inbox?seat=pij-reader");
    let first = redelivery_request(client.get(&inbox)).await;
    let id = first["data"][0]["job_id"].as_u64().unwrap();
    sqlx::query("UPDATE jobs SET claimed_at=unixepoch()-40, lease_expirations=1 WHERE id=?")
        .bind(id as i64)
        .execute(&pool)
        .await
        .unwrap();
    let before = spine.tail(None, pij_core::model::Seq(0)).await.unwrap();
    let heartbeat = redelivery_request(
        client
            .post(format!("http://{addr}/v1/inbox/heartbeat"))
            .json(&serde_json::json!({"seat":"pij-reader","job_id":id})),
    )
    .await;
    assert_eq!(heartbeat["ok"], true, "{heartbeat}");
    assert_eq!(
        heartbeat["data"],
        serde_json::json!({"job_id":id,"state":"running"})
    );
    let golden: serde_json::Value = serde_json::from_str(&pij_testkit::fixtures::read(
        "golden/api/inbox-recovery.json",
    ))
    .unwrap();
    assert_eq!(heartbeat, golden["heartbeat"]["response"]);
    let claim: (String, i64, i64, i64, Option<i64>) = sqlx::query_as(
        "SELECT state, attempt, lease_expirations, unixepoch()-claimed_at, acked_at FROM jobs WHERE id=?",
    )
    .bind(id as i64)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (claim.0.as_str(), claim.1, claim.2, claim.4),
        ("running", 0, 1, None)
    );
    assert!(claim.3 <= 2, "heartbeat must reset claim age: {claim:?}");
    assert_eq!(
        spine.tail(None, pij_core::model::Seq(0)).await.unwrap(),
        before
    );
    let delivered: i64 = sqlx::query_scalar("SELECT count(*) FROM delivered_messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(delivered, 0, "holding is not ReaderRead");
    assert_eq!(
        redelivery_request(client.get(&inbox)).await["data"],
        serde_json::json!([])
    );
    let ack = redelivery_request(
        client
            .post(format!("http://{addr}/v1/inbox/ack"))
            .json(&serde_json::json!({"seat":"pij-reader","job_id":id})),
    )
    .await;
    assert_eq!(ack["ok"], true, "{ack}");
    let delivered: i64 = sqlx::query_scalar("SELECT count(*) FROM delivered_messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(delivered, 1, "only consumption records delivery");
    server.abort();
}

#[tokio::test]
async fn redelivery_heartbeat_reports_terminal_state_without_renewing_or_acknowledging() {
    for state in ["done", "failed"] {
        let (pool, services, _, spine) = redelivery_fixture().await;
        let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
        let client = reqwest::Client::new();
        let first =
            redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
        let id = first["data"][0]["job_id"].as_u64().unwrap();
        let mut ack = serde_json::json!({"seat":"pij-reader","job_id":id});
        if state == "failed" {
            ack["delivery_outcome"] = "undelivered:harness-swallowed".into();
        }
        assert_eq!(
            redelivery_request(
                client
                    .post(format!("http://{addr}/v1/inbox/ack"))
                    .json(&ack),
            )
            .await["ok"],
            true
        );
        let before = spine.tail(None, pij_core::model::Seq(0)).await.unwrap();
        let before_row: (String, Option<i64>, Option<i64>) =
            sqlx::query_as("SELECT state,claimed_at,acked_at FROM jobs WHERE id=?")
                .bind(id as i64)
                .fetch_one(&pool)
                .await
                .unwrap();
        let heartbeat = redelivery_request(
            client
                .post(format!("http://{addr}/v1/inbox/heartbeat"))
                .json(&serde_json::json!({"seat":"pij-reader","job_id":id})),
        )
        .await;
        assert_eq!(heartbeat["ok"], true, "{heartbeat}");
        assert_eq!(
            heartbeat["data"],
            serde_json::json!({"job_id":id,"state":state})
        );
        assert_eq!(
            spine.tail(None, pij_core::model::Seq(0)).await.unwrap(),
            before
        );
        let after_row: (String, Option<i64>, Option<i64>) =
            sqlx::query_as("SELECT state,claimed_at,acked_at FROM jobs WHERE id=?")
                .bind(id as i64)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(after_row, before_row);
        let wrong_recipient = redelivery_request(
            client
                .post(format!("http://{addr}/v1/inbox/heartbeat"))
                .json(&serde_json::json!({"seat":"pij-stranger","job_id":id})),
        )
        .await;
        assert_eq!(wrong_recipient["ok"], false);
        server.abort();
    }
}

#[tokio::test]
async fn redelivery_heartbeat_rejects_wrong_recipient_control_pending_and_native_claims() {
    for case in [
        "wrong-recipient",
        "control",
        "pending",
        "native",
        "tombstoned",
    ] {
        let (pool, services, registry, _) = redelivery_fixture().await;
        let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
        let client = reqwest::Client::new();
        let first =
            redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
        let mut id = first["data"][0]["job_id"].as_u64().unwrap();
        match case {
            "control" => {
                sqlx::query(
                    "UPDATE jobs SET payload=json_set(payload, '$.command', 'compact') WHERE id=?",
                )
                .bind(id as i64)
                .execute(&pool)
                .await
                .unwrap();
            }
            "pending" => {
                id = sqlx::query_scalar::<_, i64>("SELECT id FROM jobs WHERE state='pending'")
                    .fetch_one(&pool)
                    .await
                    .unwrap() as u64;
            }
            "native" => {
                let mut seat = registry.get(&"pij-reader".into()).await.unwrap().unwrap();
                seat.harness = Harness::Claude;
                registry.put(seat).await.unwrap();
            }
            "tombstoned" => {
                registry
                    .tombstone(&"pij-reader".into(), "host exited")
                    .await
                    .unwrap();
            }
            _ => {}
        }
        let before: (String, Option<i64>, i64, Option<i64>) = sqlx::query_as(
            "SELECT state, claimed_at, lease_expirations, acked_at FROM jobs WHERE id=?",
        )
        .bind(id as i64)
        .fetch_one(&pool)
        .await
        .unwrap();
        let seat = if case == "wrong-recipient" {
            "pij-stranger"
        } else {
            "pij-reader"
        };
        let rejected = redelivery_request(
            client
                .post(format!("http://{addr}/v1/inbox/heartbeat"))
                .json(&serde_json::json!({"seat":seat,"job_id":id})),
        )
        .await;
        assert_eq!(rejected["ok"], false, "{case}: {rejected}");
        let after: (String, Option<i64>, i64, Option<i64>) = sqlx::query_as(
            "SELECT state, claimed_at, lease_expirations, acked_at FROM jobs WHERE id=?",
        )
        .bind(id as i64)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(after, before, "{case} must not alter a claim");
        server.abort();
    }
}

#[tokio::test]
async fn redelivery_working_seat_renews_expired_claim_without_spending_lease_budget() {
    let (pool, services, registry, spine) = redelivery_fixture().await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let inbox = format!("http://{addr}/v1/inbox?seat=pij-reader");
    let first = redelivery_request(client.get(&inbox)).await;
    let id = first["data"][0]["job_id"].as_u64().unwrap();
    let mut seat = registry.get(&"pij-reader".into()).await.unwrap().unwrap();
    seat.state = pij_core::model::SystemState::Working;
    registry.put(seat).await.unwrap();
    let before = spine.tail(None, pij_core::model::Seq(0)).await.unwrap();
    for _ in 0..4 {
        sqlx::query("UPDATE jobs SET claimed_at=unixepoch()-61 WHERE id=?")
            .bind(id as i64)
            .execute(&pool)
            .await
            .unwrap();
        let page = redelivery_request(client.get(&inbox)).await;
        assert_eq!(
            page["data"],
            serde_json::json!([]),
            "a busy claim is not reclaimed: {page}"
        );
        let state: (String, i64, i64, i64) = sqlx::query_as(
            "SELECT state, attempt, lease_expirations, unixepoch()-claimed_at FROM jobs WHERE id=?",
        )
        .bind(id as i64)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((state.0.as_str(), state.1, state.2), ("running", 0, 0));
        assert!(state.3 <= 2, "working seat must renew the claim: {state:?}");
    }
    assert_eq!(
        spine.tail(None, pij_core::model::Seq(0)).await.unwrap(),
        before
    );
    server.abort();
}

#[tokio::test]
async fn redelivery_silent_extension_after_heartbeat_parks_after_three_leases() {
    for tombstoned_working in [false, true] {
        let (pool, services, registry, spine) = redelivery_fixture().await;
        let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
        let client = reqwest::Client::new();
        let inbox = format!("http://{addr}/v1/inbox?seat=pij-reader");
        let first = redelivery_request(client.get(&inbox)).await;
        let id = first["data"][0]["job_id"].as_u64().unwrap();
        let heartbeat = redelivery_request(
            client
                .post(format!("http://{addr}/v1/inbox/heartbeat"))
                .json(&serde_json::json!({"seat":"pij-reader","job_id":id})),
        )
        .await;
        assert_eq!(heartbeat["ok"], true, "{heartbeat}");
        if tombstoned_working {
            let mut seat = registry.get(&"pij-reader".into()).await.unwrap().unwrap();
            seat.state = pij_core::model::SystemState::Working;
            registry.put(seat).await.unwrap();
            registry
                .tombstone(&"pij-reader".into(), "host exited during turn")
                .await
                .unwrap();
        }
        for expiration in 1..=3 {
            sqlx::query("UPDATE jobs SET claimed_at=unixepoch()-61 WHERE id=?")
                .bind(id as i64)
                .execute(&pool)
                .await
                .unwrap();
            let page = redelivery_request(client.get(&inbox)).await;
            assert_eq!(
                page["data"][0]["message"]["msg_id"],
                if expiration == 3 {
                    "successor"
                } else {
                    "lost-body"
                }
            );
            let state: (String, i64) =
                sqlx::query_as("SELECT state, lease_expirations FROM jobs WHERE id=?")
                    .bind(id as i64)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(
                state,
                (
                    if expiration == 3 { "failed" } else { "running" }.into(),
                    expiration
                )
            );
        }
        let parked: Vec<_> = spine
            .tail(None, pij_core::model::Seq(0))
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "delivery.parked")
            .collect();
        assert_eq!(parked.len(), 1);
        let payload: serde_json::Value = serde_json::from_str(&parked[0].payload).unwrap();
        assert_eq!(payload["jobId"], id);
        assert_eq!(payload["outcome"], "undelivered:lease-exhausted");
        let delivered: i64 = sqlx::query_scalar("SELECT count(*) FROM delivered_messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(delivered, 0);
        server.abort();
    }
}

#[tokio::test]
async fn redelivery_extension_three_expired_leases_park_and_unblock_serial_head() {
    let (pool, services, _, spine) = redelivery_fixture().await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/v1/inbox?seat=pij-reader");
    let first = redelivery_request(client.get(&url)).await;
    assert_eq!(
        first["data"][0]["message"]["msg_id"], "lost-body",
        "{first}"
    );
    let id = first["data"][0]["job_id"].as_u64().unwrap();
    for attempt in 1..=3 {
        sqlx::query("UPDATE jobs SET claimed_at = unixepoch() - 61 WHERE id = ?")
            .bind(id as i64)
            .execute(&pool)
            .await
            .unwrap();
        let next = redelivery_request(client.get(&url)).await;
        assert_eq!(
            next["data"][0]["message"]["msg_id"],
            if attempt == 3 {
                "successor"
            } else {
                "lost-body"
            }
        );
        assert_eq!(
            next["data"][0]["attempt"],
            if attempt == 3 { 0 } else { attempt }
        );
    }
    let parked = redelivery_request(client.get(format!("{url}&peek=true"))).await;
    assert_eq!(parked["data"][0]["message"]["msg_id"], "successor");
    assert_eq!(parked["data"][1]["job_id"], id);
    assert_eq!(parked["data"][1]["state"], "failed");
    assert_eq!(parked["data"][1]["outcome"], "undelivered:lease-exhausted");
    let golden: serde_json::Value = serde_json::from_str(&pij_testkit::fixtures::read(
        "golden/api/inbox-recovery.json",
    ))
    .unwrap();
    assert_eq!(parked["data"][1]["outcome"], golden["outcomes"]["lease"]);
    let stale = redelivery_request(
        client
            .post(format!("http://{addr}/v1/inbox/ack"))
            .json(&serde_json::json!({"seat":"pij-reader","job_id":id})),
    )
    .await;
    assert_eq!(stale["ok"], false);
    let parked_events: Vec<_> = spine
        .tail(None, pij_core::model::Seq(0))
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "delivery.parked")
        .collect();
    assert_eq!(parked_events.len(), 1);
    assert_eq!(parked_events[0].seat, Some("pij-parent".into()));
    let payload: serde_json::Value = serde_json::from_str(&parked_events[0].payload).unwrap();
    assert_eq!(payload["recipient"], "pij-reader");
    assert_eq!(payload["messageId"], "lost-body");
    assert_eq!(payload, golden["lease_parked_event"]);
    server.abort();
}

#[tokio::test]
async fn redelivery_swallowed_ack_is_failure_not_reader_read_and_rejects_wrong_recipient() {
    let (pool, services, _, spine) = redelivery_fixture().await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let first =
        redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
    let id = first["data"][0]["job_id"].as_u64().unwrap();
    for seat in ["pij-stranger", "pij-reader"] {
        let result = redelivery_request(
            client
                .post(format!("http://{addr}/v1/inbox/ack"))
                .json(&serde_json::json!({"seat":seat,"job_id":id,
                "delivery_outcome":"undelivered:harness-swallowed"})),
        )
        .await;
        assert_eq!(result["ok"], seat == "pij-reader", "{result}");
    }
    let row: (String, String) = sqlx::query_as("SELECT state, outcome FROM jobs WHERE id = ?")
        .bind(id as i64)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        row,
        ("failed".into(), "undelivered:harness-swallowed".into())
    );
    let delivered: i64 = sqlx::query_scalar("SELECT count(*) FROM delivered_messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        delivered, 0,
        "a swallowed injection is not delivery evidence"
    );
    let events: Vec<_> = spine
        .tail(None, pij_core::model::Seq(0))
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "delivery.parked")
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].seat, Some("pij-parent".into()));
    let next =
        redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
    assert_eq!(next["data"][0]["message"]["msg_id"], "successor");
    server.abort();
}

#[tokio::test]
async fn redelivery_operator_release_requires_parent_or_authoritative_prime_and_running_head() {
    let (pool, services, registry, _) = redelivery_fixture().await;
    let roles = services.roles.clone();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let pending: i64 = sqlx::query_scalar("SELECT min(id) FROM jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    let release = |actor: &str, job: i64, evidence: &str| {
        client
            .post(format!("http://{addr}/v1/inbox/release"))
            .json(&serde_json::json!({
                "seat":"pij-reader", "job_id":job, "evidence":evidence,
                "caller":{"PIJ_SESSION_ID":actor}
            }))
    };
    let unclaimed =
        redelivery_request(release("pij-parent", pending, "observed silent injection")).await;
    assert_eq!(unclaimed["ok"], false, "pending is not a running head");
    let first =
        redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
    let id = first["data"][0]["job_id"].as_i64().unwrap();
    let denied = redelivery_request(release("pij-stranger", id, "observed silent injection")).await;
    assert_eq!(denied["ok"], false);
    assert_eq!(denied["details"]["code"], "E-RS-OWNERSHIP");
    let blank = redelivery_request(release("pij-parent", id, " ")).await;
    assert_eq!(blank["ok"], false);
    let parent = redelivery_request(release("pij-parent", id, "observed silent injection")).await;
    assert_eq!(parent["ok"], true, "{parent}");
    assert_eq!(parent["data"]["outcome"], "undelivered:operator-released");
    let repeated = redelivery_request(release("pij-parent", id, "stale operator")).await;
    assert_eq!(repeated["ok"], false);
    let second =
        redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
    let second_id = second["data"][0]["job_id"].as_i64().unwrap();
    // A stale descriptor role is not authority.
    let mut stranger = registry.get(&"pij-stranger".into()).await.unwrap().unwrap();
    stranger.role = Some("prime".into());
    registry.put(stranger).await.unwrap();
    let spoof =
        redelivery_request(release("pij-stranger", second_id, "descriptor role only")).await;
    assert_eq!(spoof["ok"], false);
    roles
        .assert_role(
            &"pij-stranger".into(),
            &"pij-stranger".into(),
            Some("prime".into()),
        )
        .await
        .unwrap();
    let prime = redelivery_request(release("pij-stranger", second_id, "authoritative prime")).await;
    assert_eq!(prime["ok"], true, "{prime}");
    server.abort();
}

#[tokio::test]
async fn redelivery_failure_ack_refuses_controls_native_recipients_and_unknown_outcomes() {
    for (harness, command, outcome) in [
        (
            Harness::Omp,
            Some("compact"),
            "undelivered:harness-swallowed",
        ),
        (Harness::Claude, None, "undelivered:harness-swallowed"),
        (Harness::Copilot, None, "undelivered:harness-swallowed"),
        (Harness::Omp, None, "undelivered:lease-exhausted"),
    ] {
        let (_, services, registry, _) = redelivery_fixture().await;
        let mut target = registry.get(&"pij-reader".into()).await.unwrap().unwrap();
        target.harness = harness;
        registry.put(target).await.unwrap();
        let queue = services.queue.clone();
        let (id, mut job) = queue
            .claim(&["delivery:pij-reader".into()], "test-reader")
            .await
            .unwrap()
            .unwrap();
        if let Some(command) = command {
            queue.ack(id, Outcome::Done).await.unwrap();
            let mut body: Msg = serde_json::from_str(&job.payload).unwrap();
            body.command = Some(command.into());
            job.payload = serde_json::to_string(&body).unwrap();
            job.serial_key = "pij-control".into();
            job.kind = "delivery:pij-control".into();
            body.to = "pij-control".into();
            job.payload = serde_json::to_string(&body).unwrap();
            let mut control = SeatDescriptor::new("pij-control", harness, "/abs/tree");
            control.parent = Some("pij-parent".into());
            registry.put(control).await.unwrap();
            queue.enqueue(job).await.unwrap();
        }
        let (seat, id) = if command.is_some() {
            let (id, _) = queue
                .claim(&["delivery:pij-control".into()], "test-reader")
                .await
                .unwrap()
                .unwrap();
            ("pij-control", id)
        } else {
            ("pij-reader", id)
        };
        let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
        let result = redelivery_request(
            reqwest::Client::new()
                .post(format!("http://{addr}/v1/inbox/ack"))
                .json(&serde_json::json!({"seat":seat,"job_id":id,"delivery_outcome":outcome})),
        )
        .await;
        assert_eq!(result["ok"], false, "{harness:?}: {result}");
        assert!(
            queue.claimed_delivery(id).await.unwrap().is_some(),
            "a refused failure acknowledgement must leave its claim untouched"
        );
        if harness != Harness::Omp || command.is_some() {
            let release = redelivery_request(
                reqwest::Client::new()
                    .post(format!("http://{addr}/v1/inbox/release"))
                    .json(
                        &serde_json::json!({"seat":seat,"job_id":id,"evidence":"observed loss",
                    "caller":{"PIJ_SESSION_ID":"pij-parent"}}),
                    ),
            )
            .await;
            assert_eq!(
                release["ok"], false,
                "authorized release must reject {harness:?} controls/native: {release}"
            );
            assert!(queue.claimed_delivery(id).await.unwrap().is_some());
        }
        server.abort();
    }
}

#[tokio::test]
async fn redelivery_operator_release_racing_consumption_has_one_terminal_winner() {
    let (pool, services, _, spine) = redelivery_fixture().await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let claim =
        redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
    let id = claim["data"][0]["job_id"].as_u64().unwrap();
    let (release, ack) = tokio::join!(
        redelivery_request(client.post(format!("http://{addr}/v1/inbox/release")).json(
            &serde_json::json!({"seat":"pij-reader","job_id":id,"evidence":"observed loss",
                "caller":{"PIJ_SESSION_ID":"pij-parent"}})
        )),
        redelivery_request(
            client
                .post(format!("http://{addr}/v1/inbox/ack"))
                .json(&serde_json::json!({"seat":"pij-reader","job_id":id}))
        ),
    );
    assert_ne!(
        release["ok"], ack["ok"],
        "exactly one terminal transition: {release} {ack}"
    );
    let state: String = sqlx::query_scalar("SELECT state FROM jobs WHERE id = ?")
        .bind(id as i64)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        state,
        if release["ok"] == true {
            "failed"
        } else {
            "done"
        }
    );
    let events = spine.tail(None, pij_core::model::Seq(0)).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "delivery.parked")
            .count(),
        usize::from(release["ok"] == true)
    );
    let next =
        redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
    assert_eq!(next["data"][0]["message"]["msg_id"], "successor");
    server.abort();
}

#[tokio::test]
async fn redelivery_parking_rolls_back_if_its_durable_event_cannot_commit() {
    let (pool, services, _, spine) = redelivery_fixture().await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let claim =
        redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
    let id = claim["data"][0]["job_id"].as_u64().unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_park BEFORE INSERT ON spine_events \
        WHEN NEW.kind = 'delivery.parked' BEGIN SELECT RAISE(ABORT, 'scripted spine failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let failure = || {
        client
            .post(format!("http://{addr}/v1/inbox/ack"))
            .json(&serde_json::json!({"seat":"pij-reader","job_id":id,
            "delivery_outcome":"undelivered:harness-swallowed"}))
    };
    let refused = redelivery_request(failure()).await;
    assert_eq!(refused["ok"], false);
    let state: String = sqlx::query_scalar("SELECT state FROM jobs WHERE id = ?")
        .bind(id as i64)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        state, "running",
        "event failure cannot silently retire a body"
    );
    let receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM spine_events \
        WHERE kind='delivery.outcome' AND json_extract(payload,'$.outcome.reason') \
            = 'undelivered:harness-swallowed'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        receipts, 0,
        "the sender receipt rolls back with the parked event"
    );
    sqlx::query("DROP TRIGGER reject_park")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(redelivery_request(failure()).await["ok"], true);
    let rows = spine.tail(None, pij_core::model::Seq(0)).await.unwrap();
    assert_eq!(
        rows.iter()
            .filter(|event| event.kind == "delivery.parked")
            .count(),
        1
    );
    server.abort();
}

#[tokio::test]
async fn redelivery_split_authority_refuses_recovery_without_changing_ordinary_reads() {
    let file = pij_testkit::FreshStore::new();
    let policy = pij_core::config::Config {
        store_path: file.path(),
        adapters: pij_core::config::Adapters {
            queue: pij_core::config::AdapterChoice::Real,
            ..Default::default()
        },
        ..Default::default()
    };
    let services = crate::build_services(&policy, std::path::Path::new("/unused-recovery-test"))
        .await
        .unwrap();
    let mut target = SeatDescriptor::new("pij-reader", Harness::Omp, "/abs/tree");
    target.parent = Some("pij-parent".into());
    services.registry.put(target).await.unwrap();
    services
        .registry
        .put(SeatDescriptor::new("pij-parent", Harness::Omp, "/abs/tree"))
        .await
        .unwrap();
    services
        .delivery
        .accept(Msg {
            from: "pij-parent".into(),
            from_machine: None,
            to: "pij-reader".into(),
            body: "durable body".into(),
            command: None,
            msg_id: "split-body".into(),
            in_reply_to: None,
        })
        .await
        .unwrap();
    let pool = pij_store::open(&file.path()).await.unwrap();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let claim =
        redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
    let id = claim["data"][0]["job_id"]
        .as_u64()
        .expect("ordinary claim still works");
    let failed = redelivery_request(
        client
            .post(format!("http://{addr}/v1/inbox/ack"))
            .json(&serde_json::json!({"seat":"pij-reader","job_id":id,
            "delivery_outcome":"undelivered:harness-swallowed"})),
    )
    .await;
    assert_eq!(failed["details"]["code"], "E-RS-INBOX-AUTHORITY-SPLIT");
    let released = redelivery_request(client.post(format!("http://{addr}/v1/inbox/release")).json(
        &serde_json::json!({"seat":"pij-reader","job_id":id,"evidence":"observed loss",
            "caller":{"PIJ_SESSION_ID":"pij-parent"}}),
    ))
    .await;
    assert_eq!(released["details"]["code"], "E-RS-INBOX-AUTHORITY-SPLIT");
    sqlx::query("UPDATE jobs SET lease_expirations=2, claimed_at=unixepoch()-61 WHERE id=?")
        .bind(id as i64)
        .execute(&pool)
        .await
        .unwrap();
    let expired =
        redelivery_request(client.get(format!("http://{addr}/v1/inbox?seat=pij-reader"))).await;
    assert_eq!(expired["details"]["code"], "E-RS-INBOX-AUTHORITY-SPLIT");
    let state: (String, i64) =
        sqlx::query_as("SELECT state, lease_expirations FROM jobs WHERE id=?")
            .bind(id as i64)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        state,
        ("running".into(), 2),
        "refusal rolls back terminal recovery"
    );
    let events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM spine_events WHERE kind='delivery.parked'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(events, 0);
    let ack = redelivery_request(
        client
            .post(format!("http://{addr}/v1/inbox/ack"))
            .json(&serde_json::json!({"seat":"pij-reader","job_id":id})),
    )
    .await;
    assert_eq!(ack["ok"], true, "ordinary consumption remains supported");
    server.abort();
}

#[tokio::test]
async fn redelivery_release_reads_authority_after_prior_ordered_reparent_or_prime_unset() {
    for prime in [false, true] {
        let (pool, services, registry, spine) = redelivery_fixture().await;
        let target = SeatId::from("pij-reader");
        let actor = SeatId::from(if prime { "pij-stranger" } else { "pij-parent" });
        if prime {
            services
                .roles
                .assert_role(&actor, &actor, Some("prime".into()))
                .await
                .unwrap();
        }
        let id = services.delivery.claim_inbox(&target, false).await.unwrap()[0].job_id;
        let queue = services.queue.clone();
        let bus = services.event_bus.clone();
        let raw_spine = spine.clone();
        let changed_seat = target.clone();
        let changed_actor = actor.clone();
        let (entered, admitted) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let prior = tokio::spawn(async move {
            bus.publish_committed(async move {
                entered.send(()).unwrap();
                released.await.unwrap();
                let event = if prime {
                    pij_store::SqliteOrchestration::new(pool)
                        .assert_role_committed(&changed_actor, &changed_actor, None, 1)
                        .await?
                } else {
                    let mut changed = registry.get(&changed_seat).await?.unwrap();
                    changed.parent = None;
                    registry.put(changed.clone()).await?;
                    let mut event = Event {
                        seq: None,
                        v: 1,
                        at: 1,
                        kind: "seat.put".into(),
                        seat: Some(changed_seat),
                        payload: serde_json::to_string(&changed).unwrap(),
                    };
                    event.seq = Some(raw_spine.append(event.clone()).await?);
                    event
                };
                Ok((event, ()))
            })
            .await
        });
        admitted.await.unwrap();
        let (started, starting) = tokio::sync::oneshot::channel();
        let mut request = tokio::spawn(async move {
            started.send(()).unwrap();
            services
                .delivery
                .release_inbox_head(&target, id, "observed loss", actor, services.roles.clone())
                .await
        });
        starting.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut request)
                .await
                .is_err(),
            "release waits behind the already-admitted authority mutation"
        );
        release.send(()).unwrap();
        prior.await.unwrap().unwrap();
        let error = request
            .await
            .unwrap()
            .expect_err("former authority must be refused");
        assert!(
            matches!(error, PijError::GovernanceRefused { code, .. } if code == "E-RS-OWNERSHIP")
        );
        assert!(queue.claimed_delivery(id).await.unwrap().is_some());
        assert!(
            spine
                .tail(None, pij_core::model::Seq(0))
                .await
                .unwrap()
                .iter()
                .all(|event| event.kind != "delivery.parked")
        );
    }
}

pub(super) async fn spawn(router: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("address");
    let joined = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve");
    });
    (addr, joined)
}

/// `peers` are `(alias, key)` pairings this test daemon accepts.
pub(super) fn config(local_key: &str, peers: &[(&str, &str)]) -> HttpConfig {
    HttpConfig {
        auth: AuthRing::new(
            local_key.to_string(),
            peers
                .iter()
                .map(|(alias, key)| ((*alias).to_string(), (*key).to_string())),
        )
        .expect("test pairing"),
        machine_alias: "workstation".to_string(),
    }
}

pub(super) fn federation_policy() -> FederationPolicy {
    FederationPolicy {
        poll_interval: Duration::from_millis(10),
        max_retry_delay: Duration::from_millis(100),
        event_buffer_capacity: 16,
        first_attempt_wait: Duration::from_millis(50),
    }
}

fn expect_event(frame: StreamFrame) -> (String, u64, Event) {
    match frame {
        StreamFrame::Event {
            machine,
            cursor,
            event,
        } => (machine, cursor, event),
        StreamFrame::PeerState { .. } => panic!("expected event frame"),
    }
}

#[tokio::test]
async fn typing_release_wakes_an_already_waiting_inbox_reader() {
    let registry = Arc::new(FakeRegistry::new());
    let seat = SeatId::from("pij-waiting");
    registry
        .put(SeatDescriptor::new(seat.clone(), Harness::Omp, "/abs/tree"))
        .await
        .expect("seat");
    let services = test_services(
        registry,
        Arc::new(FakeQueue::new(1_024).expect("queue")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services
        .delivery
        .accept(Msg {
            from: "pij-sender".into(),
            from_machine: None,
            to: seat.clone(),
            body: "waiting".to_string(),
            msg_id: "waiting".to_string(),
            in_reply_to: None,
            command: None,
        })
        .await
        .expect("send");
    let claim = services
        .delivery
        .claim_inbox(&seat, false)
        .await
        .expect("claim")
        .remove(0);
    let state = AppState {
        registration: RegistrationService::new(
            Arc::clone(&services.registry),
            Arc::clone(&services.liveness),
            Arc::clone(&services.event_bus),
            Vec::new(),
            Arc::clone(&services.roles),
        )
        .with_native_delivery(Arc::clone(&services.delivery)),
        services,
        auth: AuthRing::local("key".to_string()),
        machine_alias: "local".to_string(),
        typing_lock: Arc::new(tokio::sync::Mutex::new(())),
        double_seat_lock: Arc::new(tokio::sync::Mutex::new(())),
        typing_grace_ms: DEFAULT_TYPING_GRACE_MS,
        federation: None,
        held: Default::default(),
        route_counts: route_counts_table(),
    };
    let held = hold_inbox(
        State(state.clone()),
        Json(HoldRequest {
            job_id: claim.job_id,
            event: HeldEvent {
                seat: seat.clone(),
                msg_id: "waiting".to_string(),
                reason: "human-typing".to_string(),
                since_ms: 7,
            },
        }),
    )
    .await;
    assert_eq!(held.status(), StatusCode::OK);
    let waiting = inbox(
        State(state.clone()),
        Query(InboxQuery {
            seat: seat.clone(),
            wait: true,
            peek: false,
            native_session: None,
            pid: None,
            proc_start: None,
            during_turn: false,
        }),
    );
    tokio::pin!(waiting);
    // Poll through the empty claim to establish subscription before releasing.
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(std::future::Future::poll(
            waiting.as_mut(),
            cx
        )))
        .await
        .is_pending()
    );
    let released = release_inbox(
        State(state),
        Json(ReleaseRequest {
            job_id: claim.job_id,
            event: ReleasedEvent {
                seat,
                msg_id: "waiting".to_string(),
                at_ms: 8,
            },
        }),
    )
    .await;
    assert_eq!(released.status(), StatusCode::OK);
    let response = tokio::time::timeout(Duration::from_millis(250), waiting)
        .await
        .expect("release wakes the existing reader without another send");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let response: Envelope<Vec<crate::delivery::InboxClaim>> =
        serde_json::from_slice(&body).expect("inbox response");
    assert_eq!(response.data.expect("claims")[0].job_id, claim.job_id);
}

#[tokio::test]
async fn typing_release_declaration_clears_running_and_terminal_holds_after_restart() {
    for terminal in [false, true] {
        let registry = Arc::new(FakeRegistry::new());
        let seat = SeatId::from("pij-release-declaration");
        registry
            .put(SeatDescriptor::new(seat.clone(), Harness::Omp, "/abs/tree"))
            .await
            .expect("seat");
        let queue = Arc::new(FakeQueue::new(1_024).expect("queue"));
        let services = test_services(registry, queue.clone(), Arc::new(FakeSpine::new())).await;
        services
            .delivery
            .accept(Msg {
                from: "pij-sender".into(),
                from_machine: None,
                to: seat.clone(),
                body: "survives restart".to_string(),
                msg_id: "declaration".to_string(),
                in_reply_to: None,
                command: None,
            })
            .await
            .expect("send");
        let (addr, server) = spawn(router_with_config(services.clone(), config("key", &[]))).await;
        let client = reqwest::Client::new();
        let claim = typing_claim(&client, addr, &seat).await.remove(0);
        typing_post(&client, addr, "/v1/hold", &serde_json::json!({
            "seat": seat, "job_id": claim.job_id, "msg_id": "declaration", "reason": "human-typing", "since_ms": 7,
        })).await;
        server.abort();
        let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
        queue.advance(Duration::from_millis(DEFAULT_TYPING_GRACE_MS));
        let claim = typing_claim(&client, addr, &seat).await.remove(0);
        if terminal {
            typing_post(
                &client,
                addr,
                "/v1/inbox/ack",
                &serde_json::json!({"seat": seat, "job_id": claim.job_id}),
            )
            .await;
        }
        let response = typing_post(
            &client,
            addr,
            "/v1/release",
            &serde_json::json!({
                "seat": seat, "job_id": claim.job_id, "msg_id": "declaration", "at_ms": 8,
            }),
        )
        .await;
        assert_eq!(response["data"]["released"], false);
        assert_eq!(
            response["data"]["reason"],
            if terminal { "terminal" } else { "not-deferred" }
        );
        let state = typing_post(&client, addr, "/v1/state", &serde_json::json!({"id": seat})).await;
        assert_eq!(
            state["data"]["held"],
            serde_json::json!([]),
            "queue no-op must not leave stale held evidence"
        );
        if !terminal {
            typing_post(
                &client,
                addr,
                "/v1/inbox/ack",
                &serde_json::json!({"seat": seat, "job_id": claim.job_id}),
            )
            .await;
        }
        assert_eq!(queue.acked(), [(claim.job_id, Outcome::Done)]);
        server.abort();
    }
}

async fn typing_post(
    client: &reqwest::Client,
    addr: SocketAddr,
    path: &str,
    body: &serde_json::Value,
) -> serde_json::Value {
    let response = client
        .post(format!("http://{addr}{path}"))
        .bearer_auth("key")
        .json(body)
        .send()
        .await
        .expect("typing request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response.json().await.expect("typing response")
}

async fn typing_claim(
    client: &reqwest::Client,
    addr: SocketAddr,
    seat: &SeatId,
) -> Vec<crate::delivery::InboxClaim> {
    let response: Envelope<Vec<crate::delivery::InboxClaim>> = client
        .get(format!("http://{addr}/v1/inbox"))
        .bearer_auth("key")
        .query(&[("seat", seat.as_str())])
        .send()
        .await
        .expect("inbox")
        .json()
        .await
        .expect("inbox envelope");
    response.data.expect("claims")
}

#[tokio::test]
async fn typing_not_live_names_absent_and_terminal_noops_on_both_routes() {
    let registry = Arc::new(FakeRegistry::new());
    let seat = SeatId::from("pij-noop");
    registry
        .put(SeatDescriptor::new(seat.clone(), Harness::Omp, "/abs/tree"))
        .await
        .expect("seat");
    let queue = Arc::new(FakeQueue::new(1_024).expect("queue"));
    let spine = Arc::new(FakeSpine::new());
    let services = test_services(registry, queue.clone(), spine.clone()).await;
    services
        .delivery
        .accept(Msg {
            from: "pij-sender".into(),
            from_machine: None,
            to: seat.clone(),
            body: "already read".to_string(),
            msg_id: "terminal".to_string(),
            in_reply_to: None,
            command: None,
        })
        .await
        .expect("send");
    let claimed = services
        .delivery
        .claim_inbox(&seat, false)
        .await
        .expect("claim")
        .remove(0);
    services
        .delivery
        .acknowledge_inbox(
            &seat,
            claimed.job_id,
            &crate::delivery::NativeInboxIdentity {
                native_session: None,
                pid: None,
                proc_start: None,
            },
            None,
        )
        .await
        .expect("terminal");
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    for (job_id, reason) in [(JobId(999_999), "absent"), (claimed.job_id, "terminal")] {
        for (path, outcome) in [("/v1/hold", "held"), ("/v1/release", "released")] {
            let response = typing_post(&client, addr, path, &serde_json::json!({
                "seat": seat, "job_id": job_id, "msg_id": "terminal", "reason": "human-typing", "since_ms": 7, "at_ms": 8,
            })).await;
            assert_eq!(response["data"][outcome], false);
            assert_eq!(
                response["data"]["noop"], true,
                "{path} {reason}: {response}"
            );
            assert_eq!(response["data"]["reason"], reason);
        }
    }
    assert_eq!(queue.acked().len(), 1);
    let events = spine.tail(Some(&seat), Seq(0)).await.expect("events");
    assert!(events.iter().all(|event| event.kind != "delivery.held"));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "delivery.released")
            .count(),
        2,
        "release declarations remain facts even when queue mutation is a no-op"
    );
    server.abort();
}

#[tokio::test]
async fn typing_unknown_claim_after_restart_is_harmless_and_keeps_pending_body() {
    let registry = Arc::new(FakeRegistry::new());
    let seat = SeatId::from("pij-restart");
    registry
        .put(SeatDescriptor::new(seat.clone(), Harness::Omp, "/abs/tree"))
        .await
        .expect("seat");
    let queue = Arc::new(FakeQueue::new(1_024).expect("queue"));
    let spine = Arc::new(FakeSpine::new());
    let services = test_services(registry, queue.clone(), spine.clone()).await;
    services
        .delivery
        .accept(Msg {
            from: "pij-sender".into(),
            from_machine: None,
            to: seat.clone(),
            body: "pending body".to_string(),
            msg_id: "restart-body".to_string(),
            in_reply_to: None,
            command: None,
        })
        .await
        .expect("send");
    let claim = services
        .delivery
        .claim_inbox(&seat, false)
        .await
        .expect("old client claim")
        .remove(0);
    queue
        .defer(claim.job_id, Duration::ZERO)
        .await
        .expect("previous hold returned row");
    // An obsolete job id after restart cannot mutate a different pending body.
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    typing_post(&client, addr, "/v1/hold", &serde_json::json!({
        "seat": seat, "job_id": 999_999, "msg_id": "restart-body", "reason": "human-typing", "since_ms": 10,
    })).await;
    assert!(
        spine
            .tail(Some(&seat), Seq(0))
            .await
            .expect("events")
            .iter()
            .all(|event| event.kind != "delivery.held")
    );
    assert!(queue.acked().is_empty());
    let claims = typing_claim(&client, addr, &seat).await;
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].job_id, claim.job_id);
    assert_eq!(claims[0].message.body, "pending body");
    server.abort();
}

#[tokio::test]
async fn typing_pending_holds_allow_bypass_rehold_and_restart_in_order() {
    let registry = Arc::new(FakeRegistry::new());
    let seat = SeatId::from("pij-typist");
    registry
        .put(SeatDescriptor::new(seat.clone(), Harness::Omp, "/abs/tree"))
        .await
        .expect("seat");
    let queue = Arc::new(FakeQueue::new(1_024).expect("queue"));
    let spine = Arc::new(FakeSpine::new());
    let services = test_services(registry, queue.clone(), spine.clone()).await;
    for msg_id in ["first", "second"] {
        services
            .delivery
            .accept(Msg {
                from: "pij-sender".into(),
                from_machine: None,
                to: seat.clone(),
                body: msg_id.to_string(),
                msg_id: msg_id.to_string(),
                in_reply_to: None,
                command: None,
            })
            .await
            .expect("send");
    }
    let (addr, server) = spawn(router_with_config(services.clone(), config("key", &[]))).await;
    let client = reqwest::Client::new();
    let hold = |msg_id, job_id| serde_json::json!({"seat": seat, "job_id": job_id, "msg_id": msg_id, "reason": "human-typing", "since_ms": 10});
    let mut held_ids = BTreeMap::new();
    for msg_id in ["first", "second"] {
        let claims = typing_claim(&client, addr, &seat).await;
        assert_eq!(
            claims.len(),
            1,
            "a pending hold frees the serial key for the next message"
        );
        assert_eq!(claims[0].message.msg_id, msg_id);
        held_ids.insert(msg_id, claims[0].job_id);
        typing_post(&client, addr, "/v1/hold", &hold(msg_id, claims[0].job_id)).await;
    }
    assert_eq!(
        queue.live_len(),
        2,
        "holds are pending, not owned by dead clients"
    );
    assert!(queue.acked().is_empty());
    let grace = Duration::from_millis(
        typing_contract()["grace"]["default_ms"]
            .as_u64()
            .expect("grace"),
    );
    assert!(
        queue.retried().is_empty(),
        "typing holds are not failed attempts"
    );
    assert!(typing_claim(&client, addr, &seat).await.is_empty());
    services
        .delivery
        .accept(Msg {
            from: "pij-sender".into(),
            from_machine: None,
            to: seat.clone(),
            body: String::new(),
            msg_id: "bypass".to_string(),
            in_reply_to: None,
            command: Some("compact".to_string()),
        })
        .await
        .expect("control command");
    let bypass = typing_claim(&client, addr, &seat).await.remove(0);
    assert_eq!(bypass.message.msg_id, "bypass");
    typing_post(
        &client,
        addr,
        "/v1/inbox/ack",
        &serde_json::json!({"seat": seat, "job_id": bypass.job_id, "control_outcome": {"outcome":"executed"}}),
    )
    .await;
    queue.advance(grace - Duration::from_millis(1));
    assert!(
        typing_claim(&client, addr, &seat).await.is_empty(),
        "not reoffered before grace"
    );
    queue.advance(Duration::from_millis(1));
    for msg_id in ["first", "second"] {
        let claims = typing_claim(&client, addr, &seat).await;
        assert_eq!(claims[0].message.msg_id, msg_id);
        typing_post(&client, addr, "/v1/hold", &hold(msg_id, claims[0].job_id)).await;
    }
    assert!(
        held_ids.values().all(|job_id| queue.attempts(*job_id) == 0),
        "re-holds preserve attempt budgets"
    );
    assert_eq!(
        spine
            .tail(Some(&seat), Seq(0))
            .await
            .expect("events")
            .iter()
            .filter(|event| event.kind == "delivery.held")
            .count(),
        2,
        "re-holds never duplicate active events"
    );
    server.abort();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    for msg_id in ["first", "second"] {
        typing_post(&client, addr, "/v1/release", &serde_json::json!({"seat": seat, "job_id": held_ids[msg_id], "msg_id": msg_id, "at_ms": 20})).await;
        let claims = typing_claim(&client, addr, &seat).await;
        assert_eq!(
            claims.len(),
            1,
            "release clears the pending deferral, even after router restart"
        );
        assert_eq!(
            claims[0].message.msg_id, msg_id,
            "restart preserves queue order"
        );
        typing_post(
            &client,
            addr,
            "/v1/inbox/ack",
            &serde_json::json!({"seat": seat, "job_id": claims[0].job_id}),
        )
        .await;
    }
    assert_eq!(queue.live_len(), 0);
    assert_eq!(queue.acked().len(), 3);
    server.abort();
}

#[tokio::test]
async fn state_projects_live_delivery_deferrals_and_clears_success_or_terminal_rows() {
    for terminal in [false, true] {
        let registry = Arc::new(FakeRegistry::new());
        let seat = SeatId::from("pij-state-deferral");
        let pane = "%state-deferral";
        let mut descriptor = SeatDescriptor::new(seat.clone(), Harness::Claude, "/abs/tree");
        descriptor.pane = Some(pane.into());
        descriptor.proc = Some(ProcIdentity {
            pid: 7,
            proc_start: 11,
        });
        registry.put(descriptor).await.unwrap();
        let queue = Arc::new(FakeQueue::new(1_024).unwrap());
        let services =
            test_services(registry.clone(), queue.clone(), Arc::new(FakeSpine::new())).await;
        let tmux = Arc::new(FakeTmux::new().with_attached_tap(pane));
        tmux.arrange_pane(pane);
        let worker = crate::pointer::DrainWorker::new(
            registry,
            queue.clone(),
            Arc::new(pij_testkit::fakes::FakeTransport::unreachable()),
            tmux.clone(),
            Arc::new(pij_harnesses::InteractionGate::new(tmux.clone())),
            services.event_bus.clone(),
            crate::pointer::PointerPolicy {
                cadence: Duration::from_secs(90),
                announcement_limit: 3,
            },
        )
        .unwrap();
        let message = Msg {
            from: "sender".into(),
            to: seat.clone(),
            msg_id: "deferred-body".into(),
            body: "preserved body".into(),
            from_machine: None,
            in_reply_to: None,
            command: None,
        };
        let job_id = queue
            .enqueue(Job {
                kind: pij_core::delivery::delivery_kind(&seat),
                serial_key: seat.to_string(),
                payload: serde_json::to_string(&message).unwrap(),
                dedupe_key: message.msg_id.clone(),
                dedupe_origin: None,
                attempt: 0,
            })
            .await
            .unwrap();
        let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
        let client = reqwest::Client::new();
        for _ in 0..3 {
            assert_eq!(worker.drain_once().await.unwrap(), 1);
        }
        let response =
            typing_post(&client, addr, "/v1/state", &serde_json::json!({"id": seat})).await;
        let deferred = &response["data"]["deliveryDeferrals"][0];
        assert_eq!(deferred["job_id"], job_id.0);
        assert_eq!(deferred["msg_id"], message.msg_id);
        assert_eq!(deferred["reason"], "unrecognized");
        assert_eq!(deferred["count"], 3);
        assert!(deferred["since_ms"].as_u64().is_some_and(|at| at > 0));

        if terminal {
            queue
                .claim(&[pij_core::delivery::delivery_kind(&seat)], "terminal")
                .await
                .unwrap()
                .unwrap();
            queue
                .ack(
                    job_id,
                    Outcome::Failed {
                        reason: "recipient closed".into(),
                    },
                )
                .await
                .unwrap();
        } else {
            tmux.arrange_clear_composer(pane);
            assert_eq!(worker.drain_once().await.unwrap(), 1);
        }
        let response =
            typing_post(&client, addr, "/v1/state", &serde_json::json!({"id": seat})).await;
        assert_eq!(response["data"]["deliveryDeferrals"], serde_json::json!([]));
        assert_eq!(response["data"]["held"], serde_json::json!([]));
        assert!(
            queue
                .peek(&[pij_core::delivery::delivery_kind(&seat)])
                .await
                .unwrap()
                .is_none()
        );
        server.abort();
    }
}

#[tokio::test]
async fn typing_state_projects_active_holds_only() {
    let registry = Arc::new(FakeRegistry::new());
    let seat = SeatId::from("pij-state");
    registry
        .put(SeatDescriptor::new(seat.clone(), Harness::Omp, "/abs/tree"))
        .await
        .expect("seat");
    let services = test_services(
        registry,
        Arc::new(FakeQueue::new(1_024).expect("queue")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    for (kind, msg_id) in [
        ("delivery.held", "released"),
        ("delivery.released", "released"),
        ("delivery.held", "active"),
    ] {
        let payload = if kind == "delivery.held" {
            serde_json::json!({"seat": seat, "msg_id": msg_id, "reason": "human-typing", "since_ms": 7})
        } else {
            serde_json::json!({"seat": seat, "msg_id": msg_id, "at_ms": 8})
        };
        services
            .event_bus
            .publish(Event {
                seq: None,
                v: 1,
                at: 10,
                kind: kind.to_string(),
                seat: Some(seat.clone()),
                payload: payload.to_string(),
            })
            .await
            .expect("event");
    }
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let response = typing_post(
        &reqwest::Client::new(),
        addr,
        "/v1/state",
        &serde_json::json!({"id": seat}),
    )
    .await;
    assert_eq!(
        response["data"]["held"],
        serde_json::json!([{"seat": seat, "msg_id": "active", "reason": "human-typing", "since_ms": 7}])
    );
    server.abort();
}

#[tokio::test]
async fn typing_hold_projections_follow_terminal_outcomes_and_sequence() {
    use pij_core::model::DeliveryOutcome;

    for terminal in [
        DeliveryOutcome::Refused {
            reason: "operator denied".to_string(),
        },
        DeliveryOutcome::Delivered {
            origin: DeliveryOrigin::VerifiedArrival,
        },
    ] {
        let services = test_services(
            Arc::new(FakeRegistry::new()),
            Arc::new(FakeQueue::new(1_024).expect("queue")),
            Arc::new(FakeSpine::new()),
        )
        .await;
        let state = AppState {
            registration: RegistrationService::new(
                Arc::clone(&services.registry),
                Arc::clone(&services.liveness),
                Arc::clone(&services.event_bus),
                Vec::new(),
                Arc::clone(&services.roles),
            )
            .with_native_delivery(Arc::clone(&services.delivery)),
            services,
            auth: AuthRing::local("key".to_string()),
            machine_alias: "local".to_string(),
            typing_lock: Arc::new(tokio::sync::Mutex::new(())),
            double_seat_lock: Arc::new(tokio::sync::Mutex::new(())),
            typing_grace_ms: DEFAULT_TYPING_GRACE_MS,
            federation: None,
            held: Default::default(),
            route_counts: route_counts_table(),
        };
        let seat = SeatId::from("pij-held");
        let other_seat = SeatId::from("pij-other");
        let held = serde_json::json!({
            "seat": seat, "msg_id": "held", "reason": "human-typing", "since_ms": 7,
        });
        let outcome = |msg_id: &str, outcome: &DeliveryOutcome| serde_json::json!({"msg_id": msg_id, "outcome": outcome, "transport": "claude-uds"});
        let queued = DeliveryOutcome::Queued {
            reason: None,
            next_retry_at: None,
            draft_sha: None,
        };
        let pending = DeliveryOutcome::Held {
            reason: "awaiting approval".to_string(),
        };
        // Constant timestamps deliberately make durable sequence the only ordering signal.
        for (event_seat, kind, payload, expected) in [
            (&seat, "delivery.held", held.clone(), true),
            (
                &other_seat,
                "delivery.outcome",
                outcome("held", &terminal),
                true,
            ),
            (
                &seat,
                "delivery.outcome",
                outcome("held-other", &terminal),
                true,
            ),
            (&seat, "delivery.outcome", outcome("held", &queued), true),
            (&seat, "delivery.outcome", outcome("held", &pending), true),
            (&seat, "delivery.outcome", outcome("held", &terminal), false),
            (&seat, "delivery.outcome", outcome("held", &queued), false),
            (&seat, "delivery.outcome", outcome("held", &pending), false),
            (&seat, "delivery.held", held.clone(), true),
            (
                &seat,
                "delivery.released",
                serde_json::json!({"seat": seat, "msg_id": "held", "at_ms": 8}),
                false,
            ),
            (&seat, "delivery.held", held, true),
            (&seat, "delivery.outcome", outcome("held", &terminal), false),
        ] {
            state
                .services
                .event_bus
                .publish(Event {
                    seq: None,
                    v: wire::EVENT_VERSION,
                    at: 10,
                    kind: kind.to_string(),
                    seat: Some(event_seat.clone()),
                    payload: payload.to_string(),
                })
                .await
                .expect("event");
            let actual = is_held(&state, &seat, "held").await.expect("held lookup");
            let holds = active_holds(&state, &seat).await.expect("held projection");
            assert_eq!(actual, expected, "{terminal:?}: {kind} {payload}");
            assert_eq!(
                holds.len(),
                usize::from(expected),
                "{terminal:?}: {kind} {payload}"
            );
            if expected {
                assert_eq!(holds[0].msg_id, "held");
                assert_eq!(holds[0].seat, seat);
            }
        }
    }
}

fn typing_contract() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../testkit/fixtures/delivery/hold-events.json"
    ))
    .expect("frozen typing contract")
}

#[tokio::test]
async fn typing_registration_flattens_grace_without_persisting_it_on_the_seat() {
    // Separate processes exercise the real environment read without racing other tests.
    let expected = match std::env::var("PIJ_TEST_GRACE_EXPECTED") {
        Ok(value) => value.parse::<u64>().expect("expected grace"),
        Err(_) => {
            let default = typing_contract()["grace"]["default_ms"]
                .as_u64()
                .expect("default");
            for (value, expected) in [
                (None, default),
                (Some("4321"), 4_321),
                (Some("invalid"), default),
            ] {
                let mut child =
                    std::process::Command::new(std::env::current_exe().expect("test binary"));
                child.args(["--exact", "http::tests::typing_registration_flattens_grace_without_persisting_it_on_the_seat", "--nocapture"])
                    .env("PIJ_TEST_GRACE_EXPECTED", expected.to_string())
                    .env_remove("PIJ_TYPING_GRACE_MS");
                if let Some(value) = value {
                    child.env("PIJ_TYPING_GRACE_MS", value);
                }
                let output = child.output().expect("isolated registration witness");
                assert!(
                    output.status.success(),
                    "grace {value:?}: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        }
    };
    let identity = ProcIdentity {
        pid: 43,
        proc_start: 20260902152500,
    };
    let registry = Arc::new(FakeRegistry::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("queue")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let response: serde_json::Value = reqwest::Client::new()
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&serde_json::json!({
            "id": "pij-grace", "harness": "omp", "folder": "/abs/tree",
            "pid": identity.pid, "proc_start": identity.proc_start
        }))
        .send()
        .await
        .expect("registration")
        .json()
        .await
        .expect("envelope");
    assert_eq!(response["data"]["typing_grace_ms"], expected);
    assert_eq!(response["data"]["id"], "pij-grace");
    assert!(response["data"].get("descriptor").is_none());
    let seat = registry
        .get(&SeatId::from("pij-grace"))
        .await
        .expect("read seat")
        .expect("registered");
    assert!(
        serde_json::to_value(seat)
            .expect("seat json")
            .get("typing_grace_ms")
            .is_none()
    );
    server.abort();
}

#[test]
fn typing_hold_and_release_are_known_wire_events() {
    let contract = typing_contract();
    for key in ["held", "released"] {
        let event = Event {
            seq: None,
            v: wire::EVENT_VERSION,
            at: contract[key]["at"].as_u64().expect("timestamp"),
            kind: contract[key]["kind"].as_str().expect("kind").to_string(),
            seat: Some(contract[key]["seat"].as_str().expect("seat").into()),
            payload: serde_json::to_string(&contract[key]["payload"]).expect("payload"),
        };
        let line = wire::encode_event(&event).expect("encode event");
        assert!(matches!(
            wire::decode_event_line(1, &line).expect("decode event"),
            WireEvent::Known(_)
        ));
    }
}

#[tokio::test]
async fn typing_hold_release_match_contract_and_are_idempotent() {
    let contract = typing_contract();
    let registry = Arc::new(FakeRegistry::new());
    let seat: SeatId = contract["held"]["seat"].as_str().expect("seat").into();
    registry
        .put(SeatDescriptor::new(seat.clone(), Harness::Omp, "/abs/tree"))
        .await
        .expect("recipient");
    let queue = Arc::new(FakeQueue::new(1_024).expect("queue"));
    let spine = Arc::new(FakeSpine::new());
    let services = test_services(registry, queue.clone(), spine.clone()).await;
    services
        .delivery
        .accept(Msg {
            from: "pij-sender".into(),
            from_machine: None,
            to: seat.clone(),
            body: "held body".to_string(),
            msg_id: contract["held"]["payload"]["msg_id"]
                .as_str()
                .expect("id")
                .to_string(),
            in_reply_to: None,
            command: None,
        })
        .await
        .expect("send");
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let claims: Envelope<Vec<crate::delivery::InboxClaim>> = client
        .get(format!("http://{addr}/v1/inbox"))
        .bearer_auth("key")
        .query(&[("seat", seat.as_str())])
        .send()
        .await
        .expect("claim")
        .json()
        .await
        .expect("claim envelope");
    let claims = claims.data.expect("claims");
    assert_eq!(claims.len(), 1);
    for (key, repeats) in [("hold_request", 2), ("release_request", 1)] {
        let mut request = contract[key]["body"].clone();
        request["job_id"] = serde_json::json!(claims[0].job_id);
        for _ in 0..repeats {
            let response = client
                .post(format!(
                    "http://{addr}{}",
                    contract[key]["path"].as_str().expect("path")
                ))
                .bearer_auth("key")
                .json(&request)
                .send()
                .await
                .expect("request");
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let body: serde_json::Value = response.json().await.expect("envelope");
            assert_eq!(body, contract[key]["response"]);
        }
    }
    let events = spine.tail(Some(&seat), Seq(0)).await.expect("events");
    for key in ["held", "released"] {
        let rows: Vec<_> = events
            .iter()
            .filter(|event| event.kind == contract[key]["kind"].as_str().expect("kind"))
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seat.as_ref(), Some(&seat));
        // Compare the actual spine payload bytes, not a re-serialized producer type.
        assert_eq!(
            rows[0].payload.as_bytes(),
            serde_json::to_vec(&contract[key]["payload"]).expect("golden payload")
        );
    }
    assert!(
        queue.acked().is_empty(),
        "hold and release never acknowledge"
    );
    let next = typing_claim(&client, addr, &seat).await;
    assert_eq!(next.len(), 1);
    let mut release = contract["release_request"]["body"].clone();
    release["job_id"] = serde_json::json!(next[0].job_id);
    let repeat: serde_json::Value = client
        .post(format!("http://{addr}/v1/release"))
        .bearer_auth("key")
        .json(&release)
        .send()
        .await
        .expect("optimistic release")
        .json()
        .await
        .expect("release envelope");
    assert_eq!(repeat["data"]["released"], false);
    typing_post(
        &client,
        addr,
        "/v1/inbox/ack",
        &serde_json::json!({
            "seat": seat, "job_id": next[0].job_id,
        }),
    )
    .await;
    assert_eq!(
        queue.acked(),
        [(next[0].job_id, Outcome::Done)],
        "duplicate release preserves current claim ownership"
    );
    for path in ["/v1/hold", "/v1/release"] {
        let denied = client
            .post(format!("http://{addr}{path}"))
            .json(&serde_json::json!({}))
            .send()
            .await
            .expect("unauthorized");
        assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    server.abort();
}

#[tokio::test]
async fn typing_receipt_is_queued_until_ack_then_reader_read_for_omp_and_pi() {
    let contract = typing_contract();
    for harness in [Harness::Omp, Harness::Pi] {
        let registry = Arc::new(FakeRegistry::new());
        let mut seat = SeatDescriptor::new("pij-reader", harness, "/abs/tree");
        seat.proc = Some(ProcIdentity {
            pid: 42,
            proc_start: 7,
        });
        seat.pane = Some("%42".to_string());
        registry.put(seat).await.expect("bound recipient");
        let queue = Arc::new(FakeQueue::new(1_024).expect("queue"));
        let services = test_services(registry, queue.clone(), Arc::new(FakeSpine::new())).await;
        let message = Msg {
            from: "pij-sender".into(),
            from_machine: None,
            to: "pij-reader".into(),
            body: "ordinary push".to_string(),
            msg_id: "receipt-guard".to_string(),
            in_reply_to: None,
            command: None,
        };
        let before = services
            .delivery
            .accept(message.clone())
            .await
            .expect("push");
        assert_eq!(
            serde_json::to_value(before.outcome).expect("receipt"),
            contract["receipt_note"]["current_outcome_before_ack"]
        );
        let claims = services
            .delivery
            .claim_inbox(&message.to, false)
            .await
            .expect("claim");
        assert_eq!(claims.len(), 1);
        assert!(queue.acked().is_empty());
        let (addr, server) = spawn(router_with_config(services.clone(), config("key", &[]))).await;
        let response = reqwest::Client::new()
            .post(format!("http://{addr}/v1/inbox/ack"))
            .bearer_auth("key")
            .json(&InboxAckRequest {
                delivery_outcome: None,
                seat: message.to.clone(),
                job_id: claims[0].job_id,
                native: crate::delivery::NativeInboxIdentity {
                    native_session: None,
                    pid: None,
                    proc_start: None,
                },
                control_outcome: None,
            })
            .send()
            .await
            .expect("ack");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let after = services
            .delivery
            .accept(message)
            .await
            .expect("same-message receipt");
        assert_eq!(
            serde_json::to_value(after.outcome).expect("receipt"),
            contract["receipt_note"]["current_outcome_after_ack"]
        );
        assert_eq!(queue.acked(), [(claims[0].job_id, Outcome::Done)]);
        server.abort();
    }
}

#[test]
fn send_request_uses_resolved_destination_object_and_optional_reply_id() {
    let request = SendRequest {
        fyi: false,
        force: false,
        reason: None,
        from: "pij-a".into(),
        from_machine: Some("desktop".to_string()),
        to: Destination::local("pij-b"),
        body: "answer".to_string(),
        msg_id: "m-2".to_string(),
        in_reply_to: Some("m-1".to_string()),
    };
    let json = serde_json::to_value(&request).expect("send request json");
    assert_eq!(json["to"]["seat"], "pij-b");
    assert!(
        json["to"].is_object(),
        "the daemon never parses human address strings"
    );
    assert_eq!(json["in_reply_to"], "m-1");
    assert_eq!(json["from_machine"], "desktop");

    let without_reply: SendRequest = serde_json::from_value(serde_json::json!({
        "from": "pij-a",
        "to": { "seat": "pij-b" },
        "body": "hello",
        "msg_id": "m-3"
    }))
    .expect("in_reply_to is optional");
    assert_eq!(without_reply.to, Destination::local("pij-b"));
    assert_eq!(without_reply.in_reply_to, None);
}

#[tokio::test]
async fn auth_ring_covers_every_declared_route_and_scopes_peer_keys() {
    let services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (addr, server) = spawn(router_with_config(
        services,
        config("local-secret", &[("laptop", "peer-secret")]),
    ))
    .await;
    let client = reqwest::Client::new();

    // The per-job-token hook is the named exception; the scope walk covers it.
    for endpoint in Endpoint::ALL
        .into_iter()
        .filter(|endpoint| endpoint.auth() == RouteAuth::Bearer)
    {
        for key in [None, Some("unpaired-secret")] {
            let mut request = client.request(
                endpoint.method(),
                format!("http://{addr}{}", endpoint.path()),
            );
            if let Some(key) = key {
                request = request.bearer_auth(key);
            }
            let response = request.send().await.expect("unauthenticated request");
            assert_eq!(
                response.status(),
                reqwest::StatusCode::UNAUTHORIZED,
                "{} must inherit whole-router auth (key {key:?})",
                endpoint.path()
            );
        }
    }

    let roster = client
        .get(format!("http://{addr}/v1/seats?scope=local"))
        .bearer_auth("peer-secret")
        .send()
        .await
        .expect("peer-authenticated local roster");
    assert_eq!(roster.status(), reqwest::StatusCode::OK);
    // Without scope=local a peer could read through this daemon into every
    // machine it is paired with.
    let fanned = client
        .get(format!("http://{addr}/v1/seats"))
        .bearer_auth("peer-secret")
        .send()
        .await
        .expect("peer fan-in roster");
    assert_eq!(fanned.status(), reqwest::StatusCode::FORBIDDEN);

    server.abort();
}

#[tokio::test]
async fn extension_identity_survives_sqlite_registration_readbacks_and_legacy_refresh_clears_it() {
    let pool = pij_store::open("").await.expect("isolated SQLite");
    let bus = Arc::new(
        crate::events::EventBus::new(Arc::new(pij_store::SqliteSpine::new(pool.clone())), 16)
            .expect("shared SQL event bus"),
    );
    let registry = Arc::new(pij_store::SqliteRegistry::new(pool.clone(), bus.clone()));
    let mut services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("queue")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.registry = registry.clone();
    services.spine = bus.clone();
    services.event_bus = bus.clone();
    services.roles = Arc::new(super::role::RoleService::new(
        registry.clone(),
        pij_store::SqliteOrchestration::new(pool.clone()),
        bus.clone(),
    ));
    services.governance = Arc::new(super::governance::GovernanceService::new(
        pij_store::SqliteOrchestration::new(pool.clone()),
        bus,
        pij_testkit::fresh_dir("pij-extension-identity"),
    ));
    services.liveness = Arc::new(FakeLiveness::new().with_proc(ProcIdentity {
        pid: 144,
        proc_start: 20260909090000,
    }));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();

    // The same process may refresh from an older extension. Absence must clear
    // its prior attestation, not accidentally inherit a build from the registry.
    for identity in [
        Some(("0123456789+dirty", "/work/144/.pi/extensions/pij")),
        Some(("hash:abcdef123456", "/installed/pij")),
        None,
    ] {
        let mut claim = serde_json::json!({
            "id": "pij-extension-identity",
            "harness": "omp",
            "folder": "/abs/tree",
            "pane": "%144",
            "pid": 144,
            "proc_start": 20260909090000_u64,
        });
        if let Some((build, path)) = identity {
            claim["extension_build"] = serde_json::json!(build);
            claim["extension_path"] = serde_json::json!(path);
        }
        let expected_build = serde_json::json!(identity.map(|(build, _)| build));
        let expected_path = serde_json::json!(identity.map(|(_, path)| path));
        let assert_identity = |seat: &serde_json::Value| {
            assert_eq!(seat.get("extension_build"), Some(&expected_build));
            assert_eq!(seat.get("extension_path"), Some(&expected_path));
        };

        let response = client
            .post(format!("http://{addr}/v1/register"))
            .bearer_auth("key")
            .json(&claim)
            .send()
            .await
            .expect("register");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let registered: Envelope<serde_json::Value> = response.json().await.expect("registration");
        assert_identity(&registered.data.expect("registered seat"));

        let stored = registry
            .get(&SeatId::from("pij-extension-identity"))
            .await
            .expect("SQLite read")
            .expect("persisted seat");
        assert_identity(&serde_json::to_value(stored).expect("stored descriptor"));

        let response = client
            .post(format!("http://{addr}/v1/whoami"))
            .bearer_auth("key")
            .json(&serde_json::json!({ "seat": "pij-extension-identity" }))
            .send()
            .await
            .expect("whoami");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let whoami: Envelope<serde_json::Value> = response.json().await.expect("whoami envelope");
        assert_identity(&whoami.data.expect("whoami seat"));

        let response = client
            .get(format!("http://{addr}/v1/seats"))
            .bearer_auth("key")
            .send()
            .await
            .expect("list");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let listed: Envelope<serde_json::Value> = response.json().await.expect("list envelope");
        let roster = listed.data.expect("listed roster");
        let seats = roster["seats"].as_array().expect("listed seats");
        assert_identity(
            seats
                .iter()
                .find(|seat| seat["id"] == "pij-extension-identity")
                .expect("registered seat in list"),
        );

        let response = client
            .post(format!("http://{addr}/v1/state"))
            .bearer_auth("key")
            .json(&serde_json::json!({ "argv": ["state", "pij-extension-identity"] }))
            .send()
            .await
            .expect("state");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let state: Envelope<serde_json::Value> = response.json().await.expect("state envelope");
        assert_identity(&state.data.expect("state data"));
    }
    server.abort();
    pool.close().await;
}

async fn retired_registration_refusal_contract(harness: Harness, proof: Option<&str>) {
    let old_proc = ProcIdentity {
        pid: 154,
        proc_start: 1,
    };
    let new_proc = ProcIdentity {
        pid: 155,
        proc_start: 2,
    };
    let mut old = SeatDescriptor::new("pij-retired-154", Harness::Omp, "/abs/tree");
    old.proc = Some(old_proc);
    old.harness_session = Some("saved-omp-session".into());
    old.tombstoned_at = Some(154);
    old.tombstone_reason = Some("observed-dead".into());
    old.parent = Some("pij-original-parent".into());
    if proof == Some("process") {
        old.proc = Some(new_proc);
    }
    if proof == Some("spawn") {
        old.spawn_id = Some("launch-154".into());
    }
    let registry = Arc::new(FakeRegistry::new().with_seat(old.clone()));
    let spine = Arc::new(FakeSpine::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).unwrap()),
        spine.clone(),
    )
    .await;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(new_proc));
    let before = spine
        .tail(Some(&old.id), pij_core::model::Seq(0))
        .await
        .unwrap();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&serde_json::json!({
            "id": old.id, "harness": harness.as_str(), "folder": "/abs/other-tree",
            "pid": new_proc.pid, "proc_start": new_proc.proc_start,
            "HARNESS_SESSION_ID": "foreign-omp-session", "parent": "pij-new-parent",
            "spawn_id": if proof == Some("spawn") { old.spawn_id.as_deref() } else { None },
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let envelope: serde_json::Value = response.json().await.unwrap();
    server.abort();
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{envelope}");
    assert_eq!(envelope["v"], 2);
    assert_eq!(envelope["command"], "pij register");
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["error"], "refused");
    let mut expected =
        "seat pij-retired-154 is retired (observed-dead, 154); a different session may not take it"
            .to_string();
    if harness != old.harness {
        expected.push_str(&format!(
            "; harness mismatch: row omp, claim {}",
            harness.as_str()
        ));
    }
    assert_eq!(envelope["meta"], expected);
    // The typed discriminator a self-named client advances on (#44), never the prose.
    assert_eq!(
        envelope["details"],
        serde_json::json!({ "code": "E-RS-SEAT-RETIRED", "seat": "pij-retired-154" })
    );
    assert_eq!(registry.get(&old.id).await.unwrap(), Some(old.clone()));
    // A refusal writes nothing but D2's one `registration.refused` record.
    let after: Vec<_> = spine
        .tail(Some(&old.id), pij_core::model::Seq(0))
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.kind != "registration.refused")
        .collect();
    assert_eq!(after, before);
}

#[tokio::test]
async fn retired_registration_refuses_foreign_session_without_writing() {
    retired_registration_refusal_contract(Harness::Omp, None).await;
}

#[tokio::test]
async fn retired_registration_refuses_pi_process_continuity_on_omp_row() {
    retired_registration_refusal_contract(Harness::Pi, Some("process")).await;
}

#[tokio::test]
async fn retired_registration_refuses_claude_spawn_continuity_on_omp_row() {
    retired_registration_refusal_contract(Harness::Claude, Some("spawn")).await;
}

#[tokio::test]
async fn registration_corroborates_process_and_refuses_shared_process_aliases() {
    let identity = ProcIdentity {
        pid: 42,
        proc_start: 20260829103052,
    };
    let registry = Arc::new(FakeRegistry::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let registration = Registration {
        supersedes: None,
        id: "pij-parent".to_string(),
        harness: "omp".to_string(),
        folder: "/abs/tree".to_string(),
        extension_build: None,
        extension_path: None,
        pane: Some("%42".to_string()),
        pid: Some(identity.pid),
        proc_start: Some(identity.proc_start),
        spawn_id: Some("spawn-1".to_string()),
        model: Some("provider/model".to_string()),
        actual_model: None,
        actual_model_observed: false,
        provider: Some("provider".to_string()),
        effort: Some("high".to_string()),
        parent: None,
        role: None,
        relay: false,
        native_precedence: None,
    };

    let mut registration_with_session =
        serde_json::to_value(&registration).expect("registration json");
    registration_with_session["harnessSession"] = serde_json::json!("omp-native-42");
    let response = client
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&registration_with_session)
        .send()
        .await
        .expect("register");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let accepted: Envelope<SeatDescriptor> = response.json().await.expect("descriptor envelope");
    let accepted = accepted.data.expect("descriptor");
    assert_eq!(accepted.proc, Some(identity));
    assert_eq!(accepted.harness_session.as_deref(), Some("omp-native-42"));
    // Two narrow reads (F185), never the whole roster: the claimed pane's live
    // rows, judged before the lock (F196), then the claim's related rows.
    assert_eq!(registry.calls(), ["list", "list", "put:pij-parent"]);

    let self_declaration = Registration {
        spawn_id: Some("self-declared-spawn".to_string()),
        model: Some("self-declared/model".to_string()),
        actual_model: None,
        actual_model_observed: false,
        provider: Some("self-declared".to_string()),
        effort: Some("low".to_string()),
        ..registration.clone()
    };
    let response = client
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&self_declaration)
        .send()
        .await
        .expect("repeat registration");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let accepted: Envelope<SeatDescriptor> = response.json().await.expect("descriptor envelope");
    let accepted = accepted.data.expect("descriptor");
    assert_eq!(accepted.spawn_id.as_deref(), Some("spawn-1"));
    assert_eq!(accepted.model.as_deref(), Some("provider/model"));
    assert_eq!(accepted.provider.as_deref(), Some("provider"));
    assert_eq!(accepted.effort.as_deref(), Some("high"));
    assert_eq!(accepted.harness_session.as_deref(), Some("omp-native-42"));
    assert_eq!(
        registry.calls(),
        [
            "list",
            "list",
            "put:pij-parent",
            "list",
            "list",
            "put:pij-parent"
        ]
    );

    let alias = Registration {
        id: "pij-child-alias".to_string(),
        ..registration
    };
    let response = client
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&alias)
        .send()
        .await
        .expect("alias registration");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let refusal = response.text().await.expect("refusal");
    assert!(
        refusal.contains("subagent of pij-parent"),
        "collision names the existing seat: {refusal}"
    );
    assert_eq!(
        registry.calls(),
        [
            "list",
            "list",
            "put:pij-parent",
            "list",
            "list",
            "put:pij-parent",
            "list",
            "list",
        ],
        "a refused alias is never persisted"
    );

    server.abort();
}

#[tokio::test]
async fn paneless_registration_returns_the_identity_export_it_requires() {
    let identity = ProcIdentity {
        pid: 43,
        proc_start: 20260902152500,
    };
    let registry = Arc::new(FakeRegistry::new());
    let mut services = test_services(
        registry,
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&Registration {
            supersedes: None,
            id: "pij-paneless".to_string(),
            harness: "omp".to_string(),
            folder: "/abs/tree".to_string(),
            extension_build: None,
            extension_path: None,
            pane: None,
            pid: Some(identity.pid),
            proc_start: Some(identity.proc_start),
            spawn_id: None,
            model: None,
            actual_model: None,
            actual_model_observed: false,
            provider: None,
            effort: None,
            parent: None,
            role: None,
            relay: false,
            native_precedence: None,
        })
        .send()
        .await
        .expect("register paneless seat");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let registered: Envelope<SeatDescriptor> = response.json().await.expect("register envelope");
    assert_eq!(registered.data.expect("descriptor").pane, None);
    assert_eq!(
        registered.meta.as_deref(),
        Some(
            "verified external shim callers resolve this paneless seat from their native host/session automatically; other clients must pass id pij-paneless explicitly or export PIJ_SESSION_ID=pij-paneless"
        )
    );

    server.abort();
}

#[test]
fn registration_binding_absent_preserves_descriptor_shape() {
    let descriptor = SeatDescriptor::new("pij-old-response", Harness::Omp, "/tmp/binding");
    let old_wire = serde_json::to_value(descriptor).expect("old descriptor response");
    let response: RegistrationResponse =
        serde_json::from_value(old_wire.clone()).expect("binding defaults absent");
    assert!(response.binding.is_none());
    assert_eq!(
        serde_json::to_value(response).expect("serialize response"),
        old_wire
    );
}

async fn assert_registration_binding_fixture(expected_key: &str, previous_key: Option<&str>) {
    // Resolved through the testkit corpus helper, NOT a relative path string:
    // this fixture already moved once (out of the plan folder, which post-flight
    // archives), and the path-string version of this line silently pointed at a
    // deleted file while the working tree still had the fix. A helper makes the
    // next move a COMPILE error instead of a NotFound panic at test time.
    let fixture: serde_json::Value =
        serde_json::from_str(&pij_testkit::fixtures::read("register-response.json"))
            .expect("parse shared register response fixture");
    let expected = &fixture[expected_key];
    let descriptor: SeatDescriptor =
        serde_json::from_value(expected.clone()).expect("fixture descriptor");
    let identity = descriptor.proc.expect("fixture process identity");
    let registry = Arc::new(FakeRegistry::new());
    if let Some(previous_key) = previous_key {
        registry
            .put(
                serde_json::from_value(fixture[previous_key].clone()).expect("previous descriptor"),
            )
            .await
            .expect("seed previous binding");
    }
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&serde_json::json!({
            "id": descriptor.id,
            "harness": descriptor.harness,
            "folder": descriptor.folder,
            "pane": descriptor.pane,
            "pid": identity.pid,
            "proc_start": identity.proc_start,
            "model": descriptor.model,
            "provider": descriptor.provider,
            "effort": descriptor.effort,
        }))
        .send()
        .await
        .expect("register fixture claim");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let accepted: Envelope<serde_json::Value> = response.json().await.expect("register envelope");
    server.abort();
    // Captured135 fields stay exact; later plans add documented wire fields.
    let observed = accepted.data.as_ref().expect("register response body");
    let expected_object = expected.as_object().expect("fixture object");
    let observed_object = observed.as_object().expect("response object");
    for (key, value) in expected_object {
        assert_eq!(
            observed_object.get(key),
            Some(value),
            "{expected_key} fixture: key `{key}`"
        );
    }
    let unexpected: Vec<&String> = observed_object
        .keys()
        .filter(|key| {
            !expected_object.contains_key(*key)
                && !matches!(
                    key.as_str(),
                    "typing_grace_ms"
                        | "native_extension_delivery"
                        | "extension_build"
                        | "extension_path"
                )
        })
        .collect();
    assert!(
        unexpected.is_empty(),
        "{expected_key} fixture: response grew undocumented keys {unexpected:?}"
    );
    assert_eq!(
        observed.get("native_extension_delivery"),
        Some(&serde_json::json!(false))
    );
    let stored = registry
        .get(&descriptor.id)
        .await
        .expect("read committed descriptor");
    assert_eq!(
        stored,
        Some(descriptor),
        "binding is response-only, not durable state"
    );
}

#[tokio::test]
async fn registration_binding_created_matches_shared_fixture() {
    assert_registration_binding_fixture("created", None).await;
}

#[tokio::test]
async fn registration_binding_rebound_matches_shared_fixture() {
    assert_registration_binding_fixture("rebound", Some("created")).await;
}

#[tokio::test]
async fn registration_binding_same_matches_shared_fixture() {
    assert_registration_binding_fixture("same", Some("rebound")).await;
}

#[tokio::test]
async fn spawned_registration_adopts_prebind_row_and_preserves_port() {
    let registry = Arc::new(FakeRegistry::new());
    let tmux = Arc::new(FakeTmux::new().with_pane(Pane {
        id: "%caller".to_string(),
        session: "fleet".to_string(),
        window: "orchestrator".to_string(),
        title: String::new(),
        cursor_x: None,
        cursor_y: None,
    }));
    let identity = ProcIdentity {
        pid: 42,
        proc_start: 20260831090000,
    };
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.tmux = tmux.clone();
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();

    let spawned = client
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&SpawnRequest {
            id: None,
            harness: Harness::Copilot,
            allow_retired: false,
            executable: None,
            model: Some("provider/model".to_string()),
            effort: Some("high".to_string()),
            cwd: "/abs/tree".to_string(),
            session: Some("fleet".to_string()),
            caller_pane: None,
            name: None,
            parent: Some("pij-parent".into()),
            accept_inbound: false,
            wait_seconds: None,
            no_wait: true,
            resume: None,
            role: None,
            caller: None,
            no_cache_proxy: false,
            trust_folder: false,
            spawn_id: None,
            alt: None,
            as_role: None,
        })
        .send()
        .await
        .expect("spawn request");
    assert_eq!(spawned.status(), reqwest::StatusCode::OK);

    // Build the registration from what the launched process and tmux observe,
    // never from the spawn response. Using that response's assigned id here hid
    // the real mismatch: the registering runtime can claim a different id.
    let launch = tmux
        .calls()
        .into_iter()
        .find(|call| call.starts_with("new_window:"))
        .expect("observed launch");
    let launched_seat_id = launch
        .split('"')
        .find_map(|arg| arg.strip_prefix("PIJ_SESSION_ID="))
        .expect("launched seat id")
        .to_string();
    let launched_spawn_id = launch
        .split('"')
        .find_map(|arg| arg.strip_prefix("PIJ_SPAWN_ID="))
        .expect("launched spawn id")
        .to_string();
    let launched_pane = tmux
        .list_panes()
        .await
        .expect("launched panes")
        .into_iter()
        .find(|pane| pane.id != "%caller")
        .expect("spawned pane");
    let prebind = registry
        .list(SeatFilter::default())
        .await
        .expect("pre-bind roster")
        .into_iter()
        .find(|seat| seat.id.as_str() == launched_seat_id)
        .expect("pre-bind row");
    assert!(
        !prebind.native_extension_delivery,
        "spawn is not runtime attestation"
    );
    assert!(!launch.contains("--ui-server") && !launch.contains("--port"));
    assert_eq!(
        prebind.spawn_id.as_deref(),
        Some(launched_spawn_id.as_str())
    );
    assert_eq!(prebind.pane.as_deref(), Some(launched_pane.id.as_str()));

    let registered = client
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&Registration {
            supersedes: None,
            id: "pij-runtime-name".to_string(),
            harness: "copilot".to_string(),
            folder: "/abs/tree".to_string(),
            extension_build: None,
            extension_path: None,
            pane: Some(launched_pane.id.clone()),
            pid: Some(identity.pid),
            proc_start: Some(identity.proc_start),
            spawn_id: Some(launched_spawn_id.clone()),
            model: None,
            actual_model: None,
            actual_model_observed: false,
            provider: None,
            effort: None,
            parent: None,
            role: None,
            relay: false,
            native_precedence: None,
        })
        .send()
        .await
        .expect("registration");
    assert_eq!(registered.status(), reqwest::StatusCode::OK);
    let accepted: Envelope<serde_json::Value> = registered
        .json()
        .await
        .expect("spawned registration envelope");
    assert_eq!(
        accepted.data.expect("bound descriptor")["binding"],
        "rebound",
        "a spawned placeholder row is rebound, not created"
    );

    let seats = registry
        .list(SeatFilter::default())
        .await
        .expect("bound roster");
    let bound = seats.iter().find(|seat| seat.proc == Some(identity));
    assert_eq!(
        (
            seats.len(),
            bound.map(|seat| seat.id.as_str()),
            bound.map(|seat| seat.native_extension_delivery),
        ),
        (1, Some(launched_seat_id.as_str()), Some(false)),
        "the launched identity is adopted once without inventing native attestation"
    );
    let bound = bound.expect("bound launched row");
    assert_eq!(bound.spawn_id.as_deref(), Some(launched_spawn_id.as_str()));
    assert_eq!(bound.pane.as_deref(), Some(launched_pane.id.as_str()));
    assert_eq!(
        bound.parent.as_ref().map(SeatId::as_str),
        Some("pij-parent"),
        "the first bind cannot erase the parent persisted by spawn"
    );

    server.abort();
}

#[tokio::test]
async fn retired_harness_spawn_refuses_before_pane_or_descriptor_mutation() {
    let policy: pij_core::config::Config = serde_json::from_value(serde_json::json!({
        "retired_harnesses": ["pi"]
    }))
    .expect("retired harness config");
    let mut services = crate::build_services(
        &policy,
        std::path::Path::new("/tmp/pij-test-retired-harness-signals"),
    )
    .await
    .expect("fake services");
    let registry = services.registry.clone();
    let tmux = Arc::new(FakeTmux::new());
    services.tmux = tmux.clone();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&serde_json::json!({
            "id": "pij-retired",
            "harness": "pi",
            "cwd": "/abs/tree",
            "session": "fleet",
            "no_wait": true
        }))
        .send()
        .await
        .expect("spawn request");
    let status = response.status();
    let body: serde_json::Value = response.json().await.expect("spawn envelope");
    server.abort();

    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["meta"],
        "harness pi is retired on this machine; use omp (or pass --allow-retired)"
    );
    assert!(tmux.calls().is_empty(), "retired spawn never touches tmux");
    assert!(
        registry
            .get(&"pij-retired".into())
            .await
            .expect("registry read")
            .is_none(),
        "retired spawn writes no descriptor"
    );
}

#[tokio::test]
async fn retired_harness_override_cannot_launch_without_its_spine_event() {
    let registry = Arc::new(FakeRegistry::new());
    let spine = Arc::new(FakeSpine::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("queue policy")),
        spine.clone(),
    )
    .await;
    services.retired_harnesses = vec![Harness::Pi].into();
    let tmux = Arc::new(FakeTmux::new());
    services.tmux = tmux.clone();
    spine.script_append_error("override audit unavailable");
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&serde_json::json!({
            "id": "pij-unaudited",
            "harness": "pi",
            "allow_retired": true,
            "cwd": "/abs/tree",
            "session": "fleet",
            "no_wait": true
        }))
        .send()
        .await
        .expect("spawn request");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(tmux.calls().is_empty());
    assert!(
        registry
            .get(&"pij-unaudited".into())
            .await
            .expect("registry read")
            .is_none()
    );
    assert!(
        spine.is_empty(),
        "failed audit writes no accepted-override event"
    );
    server.abort();
}

/// Plan 190, AC10: ping names the daemon process, so two spawn readings can be
/// shown to come from one daemon (the counter resets on restart).
#[tokio::test]
async fn ping_reports_the_daemon_pid() {
    let services = crate::build_services(
        &pij_core::config::Config::default(),
        std::path::Path::new("/tmp/pij-test-ping-pid-signals"),
    )
    .await
    .expect("fake services");
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let health: serde_json::Value = reqwest::Client::new()
        .get(format!("http://{addr}/health"))
        .bearer_auth("key")
        .send()
        .await
        .expect("health request")
        .json()
        .await
        .expect("health envelope");
    assert_eq!(health["data"]["pid"], serde_json::json!(std::process::id()));
    assert!(
        health["data"].get("ddocs").is_some(),
        "ping names the ddocs it resolved, or null"
    );
    server.abort();
}

/// F222: ping counts the requests the daemon has answered, by route template
/// and outcome, and `GET /v1/seats` by query shape. A request with no key and
/// a path the router doesn't serve are counted too, without adding keys.
#[tokio::test]
async fn ping_counts_requests_by_route_and_seats_reads_by_query_shape() {
    let services = crate::build_services(
        &pij_core::config::Config::default(),
        std::path::Path::new("/tmp/pij-test-ping-route-counts"),
    )
    .await
    .expect("fake services");
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let get = |path: &str| {
        client
            .get(format!("http://{addr}{path}"))
            .bearer_auth("key")
    };
    for path in [
        "/v1/seats?scope=local",
        "/v1/seats?scope=local",
        "/v1/seats",
        "/v1/no-such-route",
    ] {
        get(path).send().await.expect("request");
    }
    // No caller evidence: whoami refuses.
    let whoami = client
        .post(format!("http://{addr}/v1/whoami"))
        .bearer_auth("key")
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("whoami");
    assert!(!whoami.status().is_success());
    client
        .get(format!("http://{addr}/v1/seats"))
        .bearer_auth("wrong")
        .send()
        .await
        .expect("unauthenticated");
    let health: serde_json::Value = get("/health")
        .send()
        .await
        .expect("health")
        .json()
        .await
        .expect("health envelope");
    let requests = &health["data"]["requests"];
    let outcomes = |route: &str| {
        let count = &requests["routes"][route];
        (count["ok"].as_u64(), count["refused"].as_u64())
    };
    assert_eq!(outcomes("GET /v1/seats"), (Some(3), Some(1)), "{requests}");
    assert_eq!(
        outcomes("POST /v1/whoami"),
        (Some(0), Some(1)),
        "{requests}"
    );
    assert_eq!(outcomes("(unmatched)"), (Some(0), Some(1)), "{requests}");
    // F231: each route's handler time rides beside its counts.
    let seats = &requests["routes"]["GET /v1/seats"];
    assert!(
        seats["active_us"].as_u64().is_some_and(|us| us > 0),
        "{requests}"
    );
    assert_eq!(seats["held_us"], 0, "{requests}");
    assert_eq!(
        requests["seats_queries"],
        serde_json::json!({"scope=local": 2, "(none)": 2}),
        "{requests}"
    );
    // The ping reading itself is counted once it is answered.
    assert_eq!(requests["total"], 6, "{requests}");
    assert!(
        requests["routes"].get("GET /health").is_none(),
        "{requests}"
    );
    server.abort();
}

/// F222: `GET /v1/seats/related` answers the rows a registration reads about
/// itself, by id, native session or pid, and nothing else. Its own closed row is
/// among them, though the roster leaves closed rows out: that row is how a closed
/// seat's extension learns to stop retrying.
#[tokio::test]
async fn related_seats_answer_own_rows_closed_ones_included_and_nothing_else() {
    let mut closed = SeatDescriptor::new("pij-closed-own", Harness::Copilot, "/abs/tree");
    closed.harness_session = Some("closed-session".into());
    closed.tombstoned_at = Some(10);
    closed.tombstone_reason = Some("owner-close".into());
    let mut same_session = SeatDescriptor::new("pij-same-session", Harness::Copilot, "/abs/tree");
    same_session.harness_session = Some("native-session".into());
    let mut same_process = SeatDescriptor::new("pij-same-process", Harness::Omp, "/abs/tree");
    same_process.proc = Some(ProcIdentity {
        pid: 4242,
        proc_start: 7,
    });
    let mut unrelated = SeatDescriptor::new("pij-unrelated", Harness::Copilot, "/abs/tree");
    unrelated.harness_session = Some("another-session".into());
    unrelated.proc = Some(ProcIdentity {
        pid: 4343,
        proc_start: 7,
    });
    let registry = Arc::new(
        FakeRegistry::new()
            .with_seat(closed)
            .with_seat(same_session)
            .with_seat(same_process)
            .with_seat(unrelated),
    );
    let services = test_services(
        registry,
        Arc::new(FakeQueue::new(1_024).unwrap()),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let related = client
        .get(format!(
            "http://{addr}/v1/seats/related?id=pij-closed-own&session=native-session&pid=4242"
        ))
        .bearer_auth("key")
        .send()
        .await
        .expect("related");
    assert_eq!(related.status(), reqwest::StatusCode::OK);
    let related: serde_json::Value = related.json().await.expect("related envelope");
    let seats = related["data"]["seats"].as_array().expect("seats");
    let ids: Vec<&str> = seats
        .iter()
        .filter_map(|seat| seat["id"].as_str())
        .collect();
    assert_eq!(
        ids,
        ["pij-closed-own", "pij-same-process", "pij-same-session"],
        "{related}"
    );
    assert_eq!(seats[0]["tombstoned_at"], 10, "{related}");
    let unnamed = client
        .get(format!("http://{addr}/v1/seats/related"))
        .bearer_auth("key")
        .send()
        .await
        .expect("unnamed");
    assert_eq!(unnamed.status(), reqwest::StatusCode::BAD_REQUEST);
    server.abort();
}

#[tokio::test]
async fn retired_harness_override_launches_and_records_policy_exception() {
    let policy = pij_core::config::Config {
        retired_harnesses: vec![Harness::Pi],
        ..Default::default()
    };
    let mut services = crate::build_services(
        &policy,
        std::path::Path::new("/tmp/pij-test-retired-override-signals"),
    )
    .await
    .expect("fake services");
    let registry = services.registry.clone();
    let spine = services.spine.clone();
    let tmux = Arc::new(FakeTmux::new());
    services.tmux = tmux.clone();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let health: serde_json::Value = client
        .get(format!("http://{addr}/health"))
        .bearer_auth("key")
        .send()
        .await
        .expect("health request")
        .json()
        .await
        .expect("health envelope");
    assert_eq!(
        health["data"]["retired_harnesses"],
        serde_json::json!(["pi"])
    );

    for (id, harness) in [("pij-retired-allowed", "pi"), ("pij-current", "omp")] {
        let response = client
            .post(format!("http://{addr}/v1/spawn"))
            .bearer_auth("key")
            .json(&serde_json::json!({
                "id": id,
                "harness": harness,
                "allow_retired": true,
                "cwd": "/abs/tree",
                "session": "fleet",
                "no_wait": true
            }))
            .send()
            .await
            .expect("spawn request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: Envelope<SpawnResponse> = response.json().await.expect("spawn envelope");
        let launched = body.data.expect("spawn result");
        assert!(launched.dispatched);
        assert_eq!(launched.seat.harness.as_str(), harness);
        assert_eq!(
            registry
                .get(&id.into())
                .await
                .expect("registry read")
                .expect("persisted descriptor"),
            launched.seat
        );
        let overrides: Vec<Event> = spine
            .tail(Some(&id.into()), Seq(0))
            .await
            .expect("spine read")
            .into_iter()
            .filter(|event| event.kind == "spawn.retired-harness-override")
            .collect();
        if harness == "pi" {
            assert_eq!(overrides.len(), 1);
            let payload: serde_json::Value =
                serde_json::from_str(&overrides[0].payload).expect("override payload");
            assert_eq!(
                payload,
                serde_json::json!({
                    "harness": "pi",
                    "allow_retired": true,
                    "spawn_id": launched.seat.spawn_id
                })
            );
            assert_eq!(overrides[0].seat.as_ref(), Some(&launched.seat.id));
        } else {
            assert!(
                overrides.is_empty(),
                "current harness needs no policy exception"
            );
        }
    }
    assert_eq!(
        tmux.calls()
            .iter()
            .filter(|call| call.starts_with("new_window:"))
            .count(),
        2
    );
    server.abort();
}

#[tokio::test]
async fn executable_harness_mismatch_refuses_before_launch_or_override_event() {
    let policy = pij_core::config::Config {
        retired_harnesses: vec![Harness::Pi],
        ..Default::default()
    };
    let mut services = crate::build_services(
        &policy,
        std::path::Path::new("/tmp/pij-test-bin-mismatch-signals"),
    )
    .await
    .expect("fake services");
    let registry = services.registry.clone();
    let spine = services.spine.clone();
    let tmux = Arc::new(FakeTmux::new());
    services.tmux = tmux.clone();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&serde_json::json!({
            "id": "pij-bin-mismatch",
            "harness": "pi",
            "allow_retired": true,
            "executable": "/opt/harnesses/omp",
            "cwd": "/abs/tree",
            "session": "fleet",
            "no_wait": true
        }))
        .send()
        .await
        .expect("spawn request");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.expect("spawn envelope");
    assert!(
        body["meta"]
            .as_str()
            .expect("refusal")
            .contains("use --harness omp")
    );
    assert!(tmux.calls().is_empty());
    assert!(
        registry
            .get(&"pij-bin-mismatch".into())
            .await
            .expect("registry read")
            .is_none()
    );
    assert!(
        spine
            .tail(Some(&"pij-bin-mismatch".into()), Seq(0))
            .await
            .expect("spine read")
            .is_empty()
    );
    server.abort();
}

/// F148: a status file created but not yet written (the window between a
/// writer's create and its write) is no exit yet, never a malformed one:
/// read as malformed, a child's exit became a 500 (Linux CI).
#[tokio::test]
async fn an_empty_spawn_status_is_not_yet_an_exit() {
    let dir = pij_testkit::fresh_dir("pij-spawn-status");
    let path = dir.join("s-empty.status");
    std::fs::write(&path, "").expect("created, not yet written");
    assert_eq!(super::read_spawn_exit(&path).await.expect("no error"), None);
    std::fs::write(&path, "exit_code=1\n").expect("written");
    assert_eq!(super::read_spawn_exit(&path).await.expect("read"), Some(1));
    std::fs::write(&path, "garbage").expect("written");
    assert!(
        super::read_spawn_exit(&path).await.is_err(),
        "still malformed"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn spawn_wait_reports_child_exit_with_log_tail() {
    let registry = Arc::new(FakeRegistry::new());
    let tmux = Arc::new(
        FakeTmux::new().with_standing_capture("omp: model selector refused\nchild stopped"),
    );
    let spine = Arc::new(FakeSpine::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine.clone(),
    )
    .await;
    services.tmux = tmux;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&SpawnRequest {
            id: Some("pij-exits-before-bind".into()),
            harness: Harness::Omp,
            allow_retired: false,
            executable: None,
            model: Some("bad/model".to_string()),
            effort: None,
            cwd: "/abs/tree".to_string(),
            session: Some("fleet".to_string()),
            caller_pane: None,
            name: None,
            parent: None,
            accept_inbound: false,
            wait_seconds: Some(1),
            no_wait: false,
            resume: None,
            role: None,
            caller: None,
            no_cache_proxy: false,
            trust_folder: false,
            spawn_id: None,
            alt: None,
            as_role: None,
        })
        .send();
    let report_exit = async {
        let spawned = loop {
            if let Some(spawned) = registry
                .get(&SeatId::from("pij-exits-before-bind"))
                .await
                .expect("read pre-bind row")
            {
                break spawned;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let spawn_id = spawned.spawn_id.expect("spawn correlator");
        let root = std::env::temp_dir().join("pij-rs-spawn");
        std::fs::create_dir_all(&root).expect("spawn evidence directory");
        std::fs::write(root.join(format!("{spawn_id}.status")), "1\n").expect("child exit status");
        (
            root.join(format!("{spawn_id}.log")),
            root.join(format!("{spawn_id}.status")),
        )
    };

    let (response, (log_path, status_path)) = tokio::join!(response, report_exit);
    let response = response.expect("spawn response");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
    let body = response.text().await.expect("failure envelope");
    assert!(body.contains("spawn.failed"), "{body}");
    assert!(body.contains("exit code 1"), "{body}");
    assert!(body.contains(log_path.to_string_lossy().as_ref()), "{body}");
    assert!(body.contains("model selector refused"), "{body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("failure JSON");
    let details = parsed["details"]
        .as_object()
        .expect("structured failure details");
    assert_eq!(details.len(), 8, "details shape must stay exact");
    assert_eq!(details["dispatched"], true);
    assert_eq!(details["bound"], false);
    assert_eq!(details["seat"], "pij-exits-before-bind");
    assert!(details["pane"].as_str().is_some());
    assert!(details["spawn_id"].as_str().is_some());
    assert_eq!(details["pid"], serde_json::Value::Null);
    assert_eq!(details["reason"], "child exited before registration");
    assert!(
        details["close"].as_str().is_some_and(
            |close| close.starts_with("pij close pij-exits-before-bind; tmux kill-pane -t %")
        ),
        "{details:?}"
    );
    let events = spine
        .tail(
            Some(&SeatId::from("pij-exits-before-bind")),
            pij_core::model::Seq(0),
        )
        .await
        .expect("failure event");
    assert_eq!(
        events.last().map(|event| event.kind.as_str()),
        Some("spawn.failed")
    );

    let _ = std::fs::remove_file(log_path);
    let _ = std::fs::remove_file(status_path);
    server.abort();
}

/// F265: a key reused by a raw HTTP caller after an earlier rowless launch
/// with it (a daemon killed mid-launch) finds that launch's status file. The
/// new launch never reads it as its own child's exit: it waits, and times out.
#[tokio::test]
async fn a_reused_keys_stale_status_file_is_never_read_as_this_launchs_exit() {
    const REUSED: &str = "s-f265f265f265f265f265f265f265f265";
    let registry = Arc::new(FakeRegistry::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.tmux = Arc::new(FakeTmux::new());
    let (status_path, log_path) = super::spawn_evidence_paths(REUSED);
    std::fs::create_dir_all(status_path.parent().unwrap()).expect("evidence dir");
    std::fs::write(&status_path, "exit_code=7\n").expect("an earlier launch's exit");
    std::fs::write(&log_path, "an earlier launch's log\n").expect("its log");
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let (status, body) = post_spawn(addr, &keyed_spawn(REUSED, Some(1))).await;
    assert_eq!(status, 504, "its own wait timed out: {body}");
    assert_ne!(
        body["details"]["reason"], "child exited before registration",
        "{body}"
    );
    assert!(!body.to_string().contains("exit code 7"), "{body}");
    assert!(!body.to_string().contains("an earlier launch"), "{body}");
    let _ = std::fs::remove_file(status_path);
    let _ = std::fs::remove_file(log_path);
    server.abort();
}

/// Plan 181 ac-0002: a Codex spawn that times out says what is on its screen.
/// The capture is the update prompt recorded from pane %114 on 2026-10-28.
#[tokio::test]
async fn codex_spawn_timeout_names_the_prompt_on_screen() {
    let registry = Arc::new(FakeRegistry::new());
    let tmux = Arc::new(FakeTmux::new().with_standing_capture(include_str!(
        "../../../harnesses/tests/fixtures/2026-10-28-codex-v0.164-pane-114-update-prompt.txt"
    )));
    let mut services = test_services(
        registry,
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.tmux = tmux;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&SpawnRequest {
            id: Some("pij-compatible-emu".into()),
            harness: Harness::Codex,
            allow_retired: false,
            executable: None,
            model: Some("gpt-6.1-sol".to_string()),
            effort: Some("low".to_string()),
            cwd: "/abs/tree".to_string(),
            session: Some("fleet".to_string()),
            caller_pane: None,
            name: None,
            parent: None,
            accept_inbound: false,
            wait_seconds: Some(1),
            no_wait: false,
            resume: None,
            role: None,
            caller: None,
            no_cache_proxy: false,
            trust_folder: false,
            spawn_id: None,
            alt: None,
            as_role: None,
        })
        .send()
        .await
        .expect("spawn response");
    assert_eq!(response.status(), reqwest::StatusCode::GATEWAY_TIMEOUT);
    let parsed: serde_json::Value =
        serde_json::from_str(&response.text().await.expect("body")).expect("failure JSON");
    assert_eq!(
        parsed["details"]["reason"],
        "timed out after 1s waiting for registration: Codex is showing its update prompt \
         (`Update available · 0.164.0 → 0.165.0`)"
    );
    server.abort();
}

fn trust_fixture(name: &str) -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../testkit/fixtures/harnesses")
            .join(name),
    )
    .expect("read a harness fixture")
}

/// F215: spawn `id` of `harness` with no parent, against `tmux`.
async fn trust_spawn(
    tmux: Arc<FakeTmux>,
    harness: Harness,
    id: &str,
    wait_seconds: u64,
    trust_folder: bool,
) -> (reqwest::StatusCode, serde_json::Value, Arc<FakeSpine>) {
    let spine = Arc::new(FakeSpine::new());
    let mut services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine.clone(),
    )
    .await;
    services.tmux = tmux;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&SpawnRequest {
            harness,
            parent: None,
            trust_folder,
            ..f211_spawn(id, wait_seconds)
        })
        .send()
        .await
        .expect("spawn response");
    let status = response.status();
    let body = serde_json::from_str(&response.text().await.expect("body")).expect("JSON");
    server.abort();
    (status, body, spine)
}

/// F215: a Copilot or Claude spawn that meets its folder-trust prompt is
/// refused at once (not after the 30 s wait), naming the prompt, the folder
/// and the safe key. Nothing is pressed and nothing is killed: the pane is
/// left live on the prompt, and the spawn's failure is on the spine.
#[tokio::test]
async fn a_folder_trust_prompt_refuses_the_spawn_at_once_naming_its_safe_key() {
    for (harness, fixture, key) in [
        (
            Harness::Copilot,
            "copilot-1.0.114-folder-trust.txt",
            "press Enter to choose the highlighted `1. Yes`, which trusts the folder for \
             this session only",
        ),
        // R264-001: the guidance follows the highlighted row, not the default.
        (
            Harness::Copilot,
            "copilot-1.0.114-folder-trust-second-row.txt",
            "press Up once, then Enter, to choose `1. Yes`",
        ),
        (
            Harness::Claude,
            "claude-2.1.328-folder-trust.txt",
            "press Down once, then Enter, to choose `Yes, I trust this folder`",
        ),
        // R264's C34 follow-up: a live 60x12 pane has scrolled the heading away.
        (
            Harness::Claude,
            "claude-2.1.329-folder-trust-short.txt",
            "press Down once, then Enter, to choose `Yes, I trust this folder`",
        ),
    ] {
        let tmux = Arc::new(FakeTmux::new().with_standing_capture(trust_fixture(fixture)));
        let started = std::time::Instant::now();
        let (status, body, spine) =
            trust_spawn(tmux.clone(), harness, "pij-trusting-wren", 30, false).await;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{harness:?} waited out the timeout"
        );
        assert_eq!(status, reqwest::StatusCode::CONFLICT, "{body}");
        let reason = body["details"]["reason"].as_str().expect("reason");
        assert!(
            reason.contains("folder-trust prompt for /abs/tree"),
            "{reason}"
        );
        assert!(reason.contains(key), "{reason}");
        assert!(reason.contains("--trust-folder"), "{reason}");
        assert!(reason.contains("left live on the prompt"), "{reason}");
        assert_eq!(body["details"]["bound"], false, "{body}");
        let pane = body["details"]["pane"].as_str().expect("pane");
        assert!(reason.contains(&format!("in pane {pane}")), "{reason}");
        assert!(
            !tmux.calls().iter().any(|call| call.starts_with("kill:")
                || call.starts_with("enter:")
                || call.starts_with("down:")
                || call.starts_with("up:")),
            "{:?}",
            tmux.calls()
        );
        let events = spine
            .tail(
                Some(&SeatId::from("pij-trusting-wren")),
                pij_core::model::Seq(0),
            )
            .await
            .expect("events");
        assert_eq!(
            events.last().map(|event| event.kind.as_str()),
            Some("spawn.failed")
        );
    }
}

/// F215: with --trust-folder, Claude's prompt is answered one key at a time
/// from what it highlights: Down off `No, exit`, then Enter on `Yes, I trust
/// this folder`. Never Enter first.
#[tokio::test]
async fn trust_folder_moves_claude_off_no_exit_before_it_presses_enter() {
    let tmux = Arc::new(
        FakeTmux::new()
            .script_capture(trust_fixture("claude-2.1.328-folder-trust.txt"))
            .with_standing_capture(trust_fixture("claude-2.1.328-folder-trust-yes-row.txt")),
    );
    let (status, body, _) =
        trust_spawn(tmux.clone(), Harness::Claude, "pij-trusted-wren", 2, true).await;
    // Nothing registers in a fake, so the wait still ends at its deadline.
    assert_eq!(status, reqwest::StatusCode::GATEWAY_TIMEOUT, "{body}");
    let keys: Vec<String> = tmux
        .calls()
        .into_iter()
        .filter(|call| {
            call.starts_with("enter:") || call.starts_with("down:") || call.starts_with("up:")
        })
        .map(|call| call.split(':').next().unwrap_or_default().to_string())
        .collect();
    assert_eq!(keys.first().map(String::as_str), Some("down"), "{keys:?}");
    assert!(
        keys[1..].iter().all(|key| key == "enter") && keys.len() >= 2,
        "{keys:?}"
    );
}

/// F211: an omp spawn of `id` under `pij-parent`, waiting `wait_seconds`.
fn f211_spawn(id: &str, wait_seconds: u64) -> SpawnRequest {
    SpawnRequest {
        id: Some(id.into()),
        harness: Harness::Omp,
        allow_retired: false,
        executable: None,
        model: None,
        effort: None,
        cwd: "/abs/tree".to_string(),
        session: Some("fleet".to_string()),
        caller_pane: None,
        name: None,
        parent: Some("pij-parent".into()),
        accept_inbound: false,
        wait_seconds: Some(wait_seconds),
        no_wait: false,
        resume: None,
        role: None,
        caller: None,
        no_cache_proxy: false,
        trust_folder: false,
        spawn_id: None,
        alt: None,
        as_role: None,
    }
}

/// F211: the failure answer names the seat its spawn left, so the caller can
/// close it (pij-sure-eagle's spawn answered `adapter` and named nothing).
fn assert_names_the_seat(details: &serde_json::Value, id: &str, spawned: &SeatDescriptor) {
    let pane = spawned.pane.as_deref().expect("launched pane");
    assert_eq!(details["seat"], id, "{details}");
    assert_eq!(details["pane"], pane, "{details}");
    assert_eq!(
        details["spawn_id"].as_str(),
        spawned.spawn_id.as_deref(),
        "{details}"
    );
    assert_eq!(
        details["close"],
        format!("pij close {id}; tmux kill-pane -t {pane}"),
        "{details}"
    );
}

/// F211: a spawn that stopped waiting (here a timeout) answers with the seat,
/// its pane, its spawn id and how to close it. When the harness comes up
/// anyway and registers, the spawning parent is told once, by a notice.
#[tokio::test]
async fn a_timed_out_spawn_names_its_seat_and_a_late_registration_tells_the_parent() {
    let registry = Arc::new(FakeRegistry::new().with_seat(SeatDescriptor::new(
        "pij-parent",
        Harness::Omp,
        "/abs/tree",
    )));
    let spine = Arc::new(FakeSpine::new());
    let identity = ProcIdentity {
        pid: 13_311,
        proc_start: 20260902013311,
    };
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine.clone(),
    )
    .await;
    services.tmux = Arc::new(FakeTmux::new());
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&f211_spawn("pij-late-binder", 1))
        .send()
        .await
        .expect("spawn response");
    assert_eq!(response.status(), reqwest::StatusCode::GATEWAY_TIMEOUT);
    let failure: serde_json::Value = response.json().await.expect("failure JSON");
    let spawned = registry
        .get(&SeatId::from("pij-late-binder"))
        .await
        .expect("read pre-bind row")
        .expect("pre-bind row");
    assert_names_the_seat(&failure["details"], "pij-late-binder", &spawned);

    let register = |id: &'static str| {
        client
            .post(format!("http://{addr}/v1/register"))
            .bearer_auth("key")
            .json(&Registration {
                supersedes: None,
                id: id.to_string(),
                harness: "omp".to_string(),
                folder: "/abs/tree".to_string(),
                extension_build: None,
                extension_path: None,
                pane: spawned.pane.clone(),
                pid: Some(identity.pid),
                proc_start: Some(identity.proc_start),
                spawn_id: spawned.spawn_id.clone(),
                model: None,
                actual_model: None,
                actual_model_observed: false,
                provider: None,
                effort: None,
                parent: None,
                role: None,
                relay: false,
                native_precedence: None,
            })
            .send()
    };
    assert_eq!(
        register("runtime-candidate")
            .await
            .expect("late registration")
            .status(),
        200
    );
    let unreported = || async {
        spine
            .tail(Some(&SeatId::from("pij-late-binder")), Seq(0))
            .await
            .expect("seat events")
            .into_iter()
            .filter(|event| event.kind == crate::spawn_waits::REPORTED)
            .collect::<Vec<_>>()
    };
    let mut reported = Vec::new();
    for _ in 0..200 {
        reported = unreported().await;
        if !reported.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(reported.len(), 1, "the parent is told once");
    let payload: serde_json::Value = serde_json::from_str(&reported[0].payload).expect("payload");
    assert_eq!(payload["parent"], "pij-parent");
    assert_eq!(payload["spawn_id"].as_str(), spawned.spawn_id.as_deref());
    assert!(
        payload["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("timed out")),
        "{payload}"
    );
    assert!(!payload["notice"].is_null(), "a notice was sent: {payload}");

    assert_eq!(
        register("pij-late-binder")
            .await
            .expect("re-registration")
            .status(),
        200
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(unreported().await.len(), 1, "never twice");
    server.abort();
}

/// F211: an adapter error while the spawn watches its launch (here tmux's
/// pane inventory) is answered like any other failure after the launch: with
/// the seat, its pane, its spawn id and how to close it, never a bare
/// `adapter` error that names nothing.
#[tokio::test]
async fn an_adapter_error_while_waiting_names_the_seat_it_left() {
    let registry = Arc::new(FakeRegistry::new());
    let spine = Arc::new(FakeSpine::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine.clone(),
    )
    .await;
    services.tmux = Arc::new(FakeTmux::new().with_list_pane_failures(1));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&f211_spawn("pij-unwatched", 5))
        .send()
        .await
        .expect("spawn response");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    let failure: serde_json::Value = response.json().await.expect("failure JSON");
    assert_eq!(failure["error"], "adapter");
    let spawned = registry
        .get(&SeatId::from("pij-unwatched"))
        .await
        .expect("read pre-bind row")
        .expect("pre-bind row");
    assert_names_the_seat(&failure["details"], "pij-unwatched", &spawned);
    assert!(
        failure["details"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("could not list tmux panes")),
        "{failure}"
    );
    let events = spine
        .tail(Some(&SeatId::from("pij-unwatched")), Seq(0))
        .await
        .expect("seat events");
    assert_eq!(
        events.last().map(|event| event.kind.as_str()),
        Some("spawn.failed")
    );
    server.abort();
}

/// F255: a caller's key for its spawn.
const KEY: &str = "s-0123456789abcdef0123456789abcdef";

/// F255: an unnamed spawn (a memorable id), keyed with `key`.
fn keyed_spawn(key: &str, wait_seconds: Option<u64>) -> SpawnRequest {
    SpawnRequest {
        id: None,
        no_wait: wait_seconds.is_none(),
        wait_seconds,
        spawn_id: Some(key.to_string()),
        ..f211_spawn("unused", 0)
    }
}

fn launches(tmux: &FakeTmux) -> usize {
    tmux.calls()
        .iter()
        .filter(|call| call.starts_with("new_window"))
        .count()
}

async fn post_spawn(addr: SocketAddr, request: &SpawnRequest) -> (u16, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(request)
        .send()
        .await
        .expect("spawn response");
    let status = response.status().as_u16();
    (status, response.json().await.expect("spawn JSON"))
}

/// F255: the same keyed spawn sent again, after its answer was lost, is
/// answered with the seat its launch made, unbound and then bound, and
/// nothing is launched a second time.
#[tokio::test]
async fn a_keyed_spawn_sent_again_is_answered_with_its_seat_and_never_launches_twice() {
    let registry = Arc::new(FakeRegistry::new().with_seat(SeatDescriptor::new(
        "pij-parent",
        Harness::Omp,
        "/abs/tree",
    )));
    let identity = ProcIdentity {
        pid: 25_501,
        proc_start: 20261121025501,
    };
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let tmux = Arc::new(FakeTmux::new());
    services.tmux = tmux.clone();
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let (status, first) = post_spawn(addr, &keyed_spawn(KEY, None)).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(
        first["data"]["spawn_id"], KEY,
        "the caller's key is the launch's"
    );
    let seat = first["data"]["id"].as_str().expect("seat id").to_string();
    let (status, again) = post_spawn(addr, &keyed_spawn(KEY, None)).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["data"]["id"], seat.as_str());
    assert_eq!(launches(&tmux), 1);

    let row = registry
        .get(&SeatId::from(seat.as_str()))
        .await
        .expect("read row")
        .expect("pre-bind row");
    let registered = reqwest::Client::new()
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&Registration {
            supersedes: None,
            id: seat.clone(),
            harness: "omp".to_string(),
            folder: "/abs/tree".to_string(),
            extension_build: None,
            extension_path: None,
            pane: row.pane.clone(),
            pid: Some(identity.pid),
            proc_start: Some(identity.proc_start),
            spawn_id: Some(KEY.to_string()),
            model: None,
            actual_model: None,
            actual_model_observed: false,
            provider: None,
            effort: None,
            parent: None,
            role: None,
            relay: false,
            native_precedence: None,
        })
        .send()
        .await
        .expect("registration");
    assert_eq!(registered.status(), 200);
    let (status, bound) = post_spawn(addr, &keyed_spawn(KEY, Some(5))).await;
    assert_eq!(status, 200, "{bound}");
    assert_eq!(bound["data"]["id"], seat.as_str());
    assert_eq!(
        bound["data"]["pid"], identity.pid,
        "answered bound: {bound}"
    );
    assert_eq!(launches(&tmux), 1);
    assert_eq!(registry.list(SeatFilter::default()).await.unwrap().len(), 2);
    server.abort();
}

/// F255: a key repeats one request. Sent with a different request, after its
/// seat closed, or in a shape pij never mints, it is refused and nothing is
/// launched.
#[tokio::test]
async fn a_spawn_id_answers_only_its_own_request_and_only_while_its_seat_lives() {
    let registry = Arc::new(FakeRegistry::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let tmux = Arc::new(FakeTmux::new());
    services.tmux = tmux.clone();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let (status, first) = post_spawn(addr, &keyed_spawn(KEY, None)).await;
    assert_eq!(status, 200, "{first}");
    let seat = SeatId::from(first["data"]["id"].as_str().expect("seat id"));

    let others = [
        SpawnRequest {
            parent: Some("pij-someone-else".into()),
            ..keyed_spawn(KEY, None)
        },
        SpawnRequest {
            cwd: "/abs/elsewhere".to_string(),
            ..keyed_spawn(KEY, None)
        },
        SpawnRequest {
            harness: Harness::Codex,
            ..keyed_spawn(KEY, None)
        },
        SpawnRequest {
            id: Some("pij-named-otherwise".into()),
            ..keyed_spawn(KEY, None)
        },
    ];
    for other in &others {
        let (status, refused) = post_spawn(addr, other).await;
        assert_eq!(status, 400, "{refused}");
        assert!(
            refused["meta"]
                .as_str()
                .is_some_and(|meta| meta.contains("for a different request")),
            "{refused}"
        );
    }
    for malformed in [
        "s-0123456789ABCDEF0123456789abcdef",
        "s-0123",
        "../../etc/passwd",
        "s-0123456789abcdef0123456789abcdeg",
    ] {
        let (status, refused) = post_spawn(addr, &keyed_spawn(malformed, None)).await;
        assert_eq!(status, 400, "{malformed}: {refused}");
    }
    registry.tombstone(&seat, "closed").await.expect("close");
    let (status, refused) = post_spawn(addr, &keyed_spawn(KEY, None)).await;
    assert_eq!(status, 400, "{refused}");
    assert!(
        refused["meta"]
            .as_str()
            .is_some_and(|meta| meta.contains("has since closed")),
        "{refused}"
    );
    assert_eq!(launches(&tmux), 1);
    server.abort();
}

/// F255: once the daemon is stopping, a spawn is refused before it launches
/// anything, with a code its caller sends it again on.
#[tokio::test]
async fn a_stopping_daemon_launches_nothing() {
    let registry = Arc::new(FakeRegistry::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let tmux = Arc::new(FakeTmux::new());
    services.tmux = tmux.clone();
    services.spawn_waits.stop().await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let (status, refused) = post_spawn(addr, &keyed_spawn(KEY, Some(5))).await;
    assert_eq!(status, 503, "{refused}");
    assert_eq!(refused["details"]["code"], super::STOPPING_CODE);
    assert_eq!(launches(&tmux), 0);
    assert!(
        registry
            .list(SeatFilter::default())
            .await
            .unwrap()
            .is_empty()
    );
    server.abort();
}

/// R309-01: holds the row write of the launch keyed [`KEY`] until released,
/// a deterministic point between `new_window` and the descriptor write.
struct HeldRowWrite {
    inner: Arc<FakeRegistry>,
    reached: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl HeldRowWrite {
    async fn hold(&self, descriptor: &SeatDescriptor) {
        if descriptor.spawn_id.as_deref() != Some(KEY) {
            return;
        }
        if let Some(reached) = self.reached.lock().await.take() {
            let _ = reached.send(());
        }
        if let Some(release) = self.release.lock().await.take() {
            let _ = release.await;
        }
    }
}

#[async_trait]
impl Registry for HeldRowWrite {
    async fn get(&self, seat: &SeatId) -> Result<Option<SeatDescriptor>> {
        self.inner.get(seat).await
    }
    async fn put(&self, descriptor: SeatDescriptor) -> Result<Seq> {
        self.put_reporting(descriptor).await.map(|(seq, _)| seq)
    }
    async fn put_reporting(
        &self,
        descriptor: SeatDescriptor,
    ) -> Result<(Seq, pij_core::ports::PutBinding)> {
        self.hold(&descriptor).await;
        self.inner.put_reporting(descriptor).await
    }
    async fn put_reporting_keeping_parent(
        &self,
        descriptor: SeatDescriptor,
    ) -> Result<(Seq, pij_core::ports::PutBinding)> {
        self.hold(&descriptor).await;
        self.inner.put_reporting_keeping_parent(descriptor).await
    }
    async fn list(&self, filter: SeatFilter) -> Result<Vec<SeatDescriptor>> {
        self.inner.list(filter).await
    }
    async fn tombstone(&self, seat: &SeatId, reason: &str) -> Result<Seq> {
        self.inner.tombstone(seat, reason).await
    }
    async fn tombstone_if_unchanged(
        &self,
        expected: SeatDescriptor,
        reason: String,
    ) -> Result<Seq> {
        self.inner.tombstone_if_unchanged(expected, reason).await
    }
    async fn set_activity(
        &self,
        seat: &SeatId,
        state: pij_core::model::SystemState,
        reason: Option<&str>,
    ) -> Result<Option<Seq>> {
        self.inner.set_activity(seat, state, reason).await
    }
}

/// R309-01: a daemon whose launch of [`KEY`] stops at its row write until
/// `release` is sent; `reached` fires when it gets there.
async fn held_row_daemon() -> (
    AppState,
    Arc<FakeRegistry>,
    Arc<FakeTmux>,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let registry = Arc::new(FakeRegistry::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let tmux = Arc::new(FakeTmux::new());
    services.tmux = tmux.clone();
    let (reached_tx, reached) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    services.registry = Arc::new(HeldRowWrite {
        inner: registry.clone(),
        reached: tokio::sync::Mutex::new(Some(reached_tx)),
        release: tokio::sync::Mutex::new(Some(release_rx)),
    });
    (
        super::test_state(services),
        registry,
        tmux,
        reached,
        release,
    )
}

fn spawn_launch(state: &AppState) -> tokio::task::JoinHandle<Response> {
    let state = state.clone();
    tokio::spawn(async move {
        super::launch_seat(
            &state,
            keyed_spawn(KEY, None),
            ExistingSeatPolicy { allow_absent: true },
            "pij spawn",
        )
        .await
    })
}

/// R309-01: the request is dropped after its pane is launched and before its
/// row is written (a stop's drain cut, or a client gone). The row is still
/// written, and the same key sent again waits for it and answers with that
/// seat: one pane, one row.
#[tokio::test]
async fn a_request_cut_before_its_row_still_writes_it_and_a_resend_launches_nothing() {
    let (state, registry, tmux, reached, release) = held_row_daemon().await;
    let first = spawn_launch(&state);
    reached.await.expect("the launch reached its row write");
    assert_eq!(launches(&tmux), 1);
    first.abort();
    let _ = first.await;
    let again = spawn_launch(&state);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!again.is_finished(), "the resend waits for the first row");
    release.send(()).expect("release the row write");
    let answer = tokio::time::timeout(Duration::from_secs(5), again)
        .await
        .expect("the resend is answered")
        .expect("resend task");
    assert_eq!(answer.status(), StatusCode::OK);
    let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
        .await
        .expect("answer body");
    let answer: serde_json::Value = serde_json::from_slice(&body).expect("answer JSON");
    assert_eq!(answer["data"]["spawn_id"], KEY);
    let rows = registry.list(SeatFilter::default()).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(answer["data"]["id"], rows[0].id.as_str());
    assert_eq!(launches(&tmux), 1, "launched once");
}

/// R309-01: the daemon's stop waits for a launch already past its check to
/// write its row, and refuses any spawn after it.
#[tokio::test]
async fn the_stop_waits_for_a_launch_past_its_check_to_write_its_row() {
    let (state, registry, tmux, reached, release) = held_row_daemon().await;
    let first = spawn_launch(&state);
    reached.await.expect("the launch reached its row write");
    let waits = Arc::clone(&state.services.spawn_waits);
    let stop = tokio::spawn(async move { waits.stop().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!stop.is_finished(), "the stop waits for the row");
    release.send(()).expect("release the row write");
    tokio::time::timeout(Duration::from_secs(5), stop)
        .await
        .expect("the stop returns once the row is written")
        .expect("stop task");
    assert_eq!(registry.list(SeatFilter::default()).await.unwrap().len(), 1);
    let _ = first.await;
    let refused = spawn_launch(&state).await.expect("refusal");
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(launches(&tmux), 1);
}

/// F276 (B332-01): holds the revive of [`RETIRED`] at its row write until
/// released; `reached` fires when it gets there, after its pane launched.
struct HeldReviveRow {
    inner: Arc<dyn Registry>,
    reached: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

const RETIRED: &str = "pij-long-retired";

#[async_trait]
impl Registry for HeldReviveRow {
    async fn get(&self, seat: &SeatId) -> Result<Option<SeatDescriptor>> {
        self.inner.get(seat).await
    }
    async fn put(&self, descriptor: SeatDescriptor) -> Result<Seq> {
        self.inner.put(descriptor).await
    }
    async fn put_reporting(
        &self,
        descriptor: SeatDescriptor,
    ) -> Result<(Seq, pij_core::ports::PutBinding)> {
        self.inner.put_reporting(descriptor).await
    }
    async fn put_reporting_keeping_parent(
        &self,
        descriptor: SeatDescriptor,
    ) -> Result<(Seq, pij_core::ports::PutBinding)> {
        self.inner.put_reporting_keeping_parent(descriptor).await
    }
    async fn put_lifting_owner_close(
        &self,
        descriptor: SeatDescriptor,
        keep_parent: bool,
    ) -> Result<(Seq, pij_core::ports::PutBinding)> {
        if descriptor.id.as_str() == RETIRED {
            if let Some(reached) = self.reached.lock().await.take() {
                let _ = reached.send(());
            }
            if let Some(release) = self.release.lock().await.take() {
                let _ = release.await;
            }
        }
        self.inner
            .put_lifting_owner_close(descriptor, keep_parent)
            .await
    }
    async fn list(&self, filter: SeatFilter) -> Result<Vec<SeatDescriptor>> {
        self.inner.list(filter).await
    }
    async fn list_live_with(&self, also: &[SeatId]) -> Result<Vec<SeatDescriptor>> {
        self.inner.list_live_with(also).await
    }
    async fn tombstone(&self, seat: &SeatId, reason: &str) -> Result<Seq> {
        self.inner.tombstone(seat, reason).await
    }
    async fn tombstone_if_unchanged(
        &self,
        expected: SeatDescriptor,
        reason: String,
    ) -> Result<Seq> {
        self.inner.tombstone_if_unchanged(expected, reason).await
    }
    async fn set_activity(
        &self,
        seat: &SeatId,
        state: pij_core::model::SystemState,
        reason: Option<&str>,
    ) -> Result<Option<Seq>> {
        self.inner.set_activity(seat, state, reason).await
    }
}

/// F276: real registry, queue and spine with fake tmux, and [`RETIRED`]
/// tombstoned eight days ago with one body queued for it.
async fn long_retired_with_queued_work() -> (Services, pij_testkit::FreshStore, sqlx::SqlitePool) {
    let store = pij_testkit::FreshStore::new();
    let config = pij_core::config::Config {
        store_path: store.path(),
        adapters: pij_core::config::Adapters {
            registry: pij_core::config::AdapterChoice::Real,
            queue: pij_core::config::AdapterChoice::Real,
            spine: pij_core::config::AdapterChoice::Real,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut services = crate::build_services(
        &config,
        &std::path::Path::new(&store.path()).with_extension("signals"),
    )
    .await
    .unwrap();
    services.tmux = Arc::new(FakeTmux::new());
    services.liveness = Arc::new(FakeLiveness::new());
    for id in ["pij-live-sender", RETIRED] {
        services
            .registry
            .put(SeatDescriptor::new(id, Harness::Copilot, "/tmp"))
            .await
            .unwrap();
    }
    services
        .delivery
        .send(
            "pij-live-sender".into(),
            RETIRED.into(),
            "queued while it was gone",
        )
        .await
        .unwrap();
    services
        .registry
        .tombstone(&RETIRED.into(), "test: retired")
        .await
        .unwrap();
    let pool = sqlx::SqlitePool::connect(&format!("sqlite:{}", store.path()))
        .await
        .unwrap();
    let eight_days_ago = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        - 8 * 24 * 60 * 60 * 1_000;
    sqlx::query("UPDATE seats SET tombstoned_at = ?2 WHERE id = ?1")
        .bind(RETIRED)
        .bind(eight_days_ago)
        .execute(&pool)
        .await
        .unwrap();
    (services, store, pool)
}

/// The `(state, outcome)` of [`RETIRED`]'s queued body.
async fn retired_job(pool: &sqlx::SqlitePool) -> (String, Option<String>) {
    sqlx::query_as("SELECT state, outcome FROM jobs WHERE kind = 'delivery:' || ?1")
        .bind(RETIRED)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The actual revive handler for [`RETIRED`], as its own task.
fn spawn_revive(services: &Services) -> tokio::task::JoinHandle<Response> {
    let request: types::ReviveRequest =
        serde_json::from_value(serde_json::json!({"id":RETIRED,"session":"fleet","fresh":true}))
            .unwrap();
    let state = super::test_state(services.clone());
    tokio::spawn(super::revive::revive_seat(State(state), Ok(Json(request))))
}

fn reviving(services: &Services) -> bool {
    services
        .spawn_waits
        .revives()
        .contains(&SeatId::from(RETIRED))
}

/// F276 (B332-01): a revive whose request is cancelled after its pane is
/// launched and before its row is written still spares the seat's queued
/// work. The launch outlives the request (R309-01) and writes the row, so
/// the intent lives with the launch, not the request.
#[tokio::test]
async fn a_cancelled_revive_spares_its_seats_queue_until_its_launch_writes_the_row() {
    let (mut services, _store, pool) = long_retired_with_queued_work().await;
    let (reached_tx, reached) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    services.registry = Arc::new(HeldReviveRow {
        inner: services.registry.clone(),
        reached: tokio::sync::Mutex::new(Some(reached_tx)),
        release: tokio::sync::Mutex::new(Some(release_rx)),
    });
    let revive = spawn_revive(&services);
    tokio::time::timeout(Duration::from_secs(10), reached)
        .await
        .expect("the revive reaches its row write")
        .expect("reached");
    // The request goes away: a client gone, or a stop's drain cut.
    revive.abort();
    let _ = revive.await;
    assert!(
        reviving(&services),
        "the launch still writing the row keeps the seat being revived"
    );
    assert!(crate::park_notice::sweep(&services).await);
    assert_eq!(retired_job(&pool).await, ("pending".to_string(), None));
    release.send(()).expect("release the row write");
    for _ in 0..500 {
        if !reviving(&services) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!reviving(&services), "the intent ends with the launch");
    let revived = services
        .registry
        .get(&RETIRED.into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(revived.tombstoned_at, None, "the launch wrote the live row");
    assert!(crate::park_notice::sweep(&services).await);
    assert_eq!(retired_job(&pool).await, ("pending".to_string(), None));
}

/// F276: a revive still waiting for the spawn lock spares its seat. Cancelled
/// there, it never launched, so nothing will lift the tombstone: the intent
/// ends with the request, and the next sweep retires the work.
#[tokio::test]
async fn a_revive_waiting_for_the_spawn_lock_spares_its_seat_until_it_is_cancelled() {
    let (services, _store, pool) = long_retired_with_queued_work().await;
    let other_launch = services.spawn_waits.hold().await;
    let revive = spawn_revive(&services);
    for _ in 0..500 {
        if reviving(&services) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(reviving(&services), "waiting for the lock already counts");
    assert!(crate::park_notice::sweep(&services).await);
    assert_eq!(retired_job(&pool).await, ("pending".to_string(), None));
    revive.abort();
    let _ = revive.await;
    drop(other_launch);
    assert!(!reviving(&services));
    assert!(crate::park_notice::sweep(&services).await);
    assert_eq!(
        retired_job(&pool).await,
        (
            "failed".to_string(),
            Some("undelivered:recipient-retired".to_string())
        )
    );
}

/// R309-01 with F211: the launch task outlives its request only to write the
/// row. Once the request is gone it stops waiting, so its watch is left
/// unsettled and a later bind hands the seat to the parent.
#[tokio::test]
async fn a_request_gone_while_waiting_leaves_its_seat_to_the_parent() {
    let registry = Arc::new(FakeRegistry::new().with_seat(SeatDescriptor::new(
        "pij-parent",
        Harness::Omp,
        "/abs/tree",
    )));
    let spine = Arc::new(FakeSpine::new());
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine.clone(),
    )
    .await;
    services.tmux = Arc::new(FakeTmux::new());
    let state = super::test_state(services);
    let waiting = {
        let state = state.clone();
        tokio::spawn(async move {
            super::launch_seat(
                &state,
                keyed_spawn(KEY, Some(30)),
                ExistingSeatPolicy { allow_absent: true },
                "pij spawn",
            )
            .await
        })
    };
    let mut row = None;
    for _ in 0..200 {
        row = registry.list_launched(KEY).await.unwrap().pop();
        if row.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let row = row.expect("the launch wrote its row");
    waiting.abort();
    let _ = waiting.await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    state
        .services
        .spawn_waits
        .bound(KEY, &row.id, row.pane.as_deref());
    let mut reported = Vec::new();
    for _ in 0..200 {
        reported = spine
            .tail(Some(&row.id), Seq(0))
            .await
            .expect("seat events")
            .into_iter()
            .filter(|event| event.kind == crate::spawn_waits::REPORTED)
            .collect();
        if !reported.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(reported.len(), 1, "the parent is told once");
}

/// F264: a `--no-wait` caller gone while its launch's row was held. Its
/// answer is ready the moment the row is written, but nobody can receive
/// it, so the launch is not settled as answered: the bind that follows hands
/// the seat to the parent, once. Repeated, since which ready branch a select
/// polls first is otherwise chosen at random.
#[tokio::test]
async fn a_no_wait_caller_gone_before_its_row_leaves_its_seat_to_the_parent() {
    for round in 0..16 {
        let (state, registry, _tmux, reached, release) = held_row_daemon().await;
        let first = spawn_launch(&state);
        reached.await.expect("the launch reached its row write");
        first.abort();
        let _ = first.await;
        release.send(()).expect("release the row write");
        let mut row = None;
        for _ in 0..200 {
            row = registry.list_launched(KEY).await.unwrap().pop();
            if row.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let row = row.expect("the launch wrote its row");
        tokio::time::sleep(Duration::from_millis(50)).await;
        state
            .services
            .spawn_waits
            .bound(KEY, &row.id, row.pane.as_deref());
        let mut kinds = Vec::new();
        for _ in 0..200 {
            kinds = state
                .services
                .spine
                .tail(Some(&row.id), Seq(0))
                .await
                .expect("seat events")
                .into_iter()
                .map(|event| event.kind)
                .filter(|kind| {
                    kind == crate::spawn_waits::REPORTED || kind == crate::spawn_waits::ANSWERED
                })
                .collect();
            if !kinds.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            kinds,
            [crate::spawn_waits::REPORTED],
            "round {round}: told once, never answered"
        );
    }
}

/// F211: the spine record of a launch, as `/v1/spawn` writes it.
async fn record_spine(spine: &FakeSpine, seat: &str, kind: &str, spawn_id: &str) {
    spine
        .append(Event {
            seq: None,
            v: wire::EVENT_VERSION,
            at: 1,
            kind: kind.to_string(),
            seat: Some(seat.into()),
            payload: serde_json::json!({"spawn_id": spawn_id, "pane": "%74"}).to_string(),
        })
        .await
        .expect("spine record");
}

/// F211: the spawn records for `seat`, once the detached report has run.
async fn reports_for(spine: &FakeSpine, seat: &SeatId) -> Vec<serde_json::Value> {
    let mut found = Vec::new();
    for _ in 0..50 {
        found = spine
            .tail(Some(seat), Seq(0))
            .await
            .expect("seat events")
            .into_iter()
            .filter(|event| event.kind == crate::spawn_waits::REPORTED)
            .map(|event| serde_json::from_str(&event.payload).expect("payload"))
            .collect();
        if !found.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    found
}

/// F211, pij-sure-eagle: the daemon restarted while a spawn waited, so the
/// spawn's answer was lost and its pre-bind row outlived it. The next daemon
/// finds the unsettled launch on the spine at boot; when the seat registers,
/// the parent is told.
#[tokio::test]
async fn a_seat_spawned_before_a_restart_is_reported_to_its_parent_when_it_binds() {
    let mut orphan = SeatDescriptor::new("pij-before-restart", Harness::Omp, "/abs/tree");
    orphan.pane = Some("%74".to_string());
    orphan.parent = Some("pij-parent".into());
    orphan.spawn_id = Some("s-before-restart".to_string());
    let registry = Arc::new(
        FakeRegistry::new()
            .with_seat(SeatDescriptor::new("pij-parent", Harness::Omp, "/abs/tree"))
            .with_seat(orphan.clone()),
    );
    let spine = Arc::new(FakeSpine::new());
    record_spine(
        &spine,
        "pij-before-restart",
        crate::spawn_waits::LAUNCHED,
        "s-before-restart",
    )
    .await;
    let identity = ProcIdentity {
        pid: 13_374,
        proc_start: 20260902013374,
    };
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine.clone(),
    )
    .await;
    services.tmux = Arc::new(FakeTmux::new());
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    crate::spawn_waits::recover(
        &services.spawn_waits,
        services.registry.as_ref(),
        services.spine.as_ref(),
    )
    .await;
    assert!(
        reports_for(&spine, &orphan.id).await.is_empty(),
        "not bound yet"
    );
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let registered = reqwest::Client::new()
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&Registration {
            supersedes: None,
            id: "runtime-candidate".to_string(),
            harness: "omp".to_string(),
            folder: "/abs/tree".to_string(),
            extension_build: None,
            extension_path: None,
            pane: orphan.pane.clone(),
            pid: Some(identity.pid),
            proc_start: Some(identity.proc_start),
            spawn_id: orphan.spawn_id.clone(),
            model: None,
            actual_model: None,
            actual_model_observed: false,
            provider: None,
            effort: None,
            parent: None,
            role: None,
            relay: false,
            native_precedence: None,
        })
        .send()
        .await
        .expect("registration");
    assert_eq!(registered.status(), 200);
    let reported = reports_for(&spine, &orphan.id).await;
    assert_eq!(reported.len(), 1, "{reported:?}");
    let payload = &reported[0];
    assert_eq!(payload["reason"], crate::spawn_waits::RESTARTED);
    assert_eq!(payload["parent"], "pij-parent");
    assert_eq!(
        payload["close"],
        "pij close pij-before-restart; tmux kill-pane -t %74"
    );
    assert!(!payload["notice"].is_null(), "{payload}");
    server.abort();
}

/// R253-002: the seat bound while its spawn still waited, then the daemon
/// restarted before the answer. Its row has a process, and the spine shows
/// the launch with no answer, so the boot tells the parent, once. A bound
/// row whose launch was answered, and a historical row with no launch
/// record, are left alone.
#[tokio::test]
async fn a_seat_bound_before_a_restart_cut_its_answer_is_reported_at_boot() {
    let bound = |id: &str, spawn_id: &str| {
        let mut seat = SeatDescriptor::new(id, Harness::Omp, "/abs/tree");
        seat.pane = Some("%74".to_string());
        seat.parent = Some("pij-parent".into());
        seat.spawn_id = Some(spawn_id.to_string());
        seat.proc = Some(ProcIdentity {
            pid: 13_375,
            proc_start: 20260902013375,
        });
        seat
    };
    let registry = Arc::new(
        FakeRegistry::new()
            .with_seat(SeatDescriptor::new("pij-parent", Harness::Omp, "/abs/tree"))
            .with_seat(bound("pij-cut-answer", "s-cut"))
            .with_seat(bound("pij-answered", "s-answered"))
            .with_seat(bound("pij-historical", "s-historical")),
    );
    let spine = Arc::new(FakeSpine::new());
    record_spine(
        &spine,
        "pij-cut-answer",
        crate::spawn_waits::LAUNCHED,
        "s-cut",
    )
    .await;
    record_spine(
        &spine,
        "pij-answered",
        crate::spawn_waits::LAUNCHED,
        "s-answered",
    )
    .await;
    record_spine(
        &spine,
        "pij-answered",
        crate::spawn_waits::ANSWERED,
        "s-answered",
    )
    .await;
    let services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine.clone(),
    )
    .await;

    crate::spawn_waits::recover(
        &services.spawn_waits,
        services.registry.as_ref(),
        services.spine.as_ref(),
    )
    .await;
    let reported = reports_for(&spine, &SeatId::from("pij-cut-answer")).await;
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert_eq!(reported[0]["reason"], crate::spawn_waits::RESTARTED);
    assert!(!reported[0]["notice"].is_null(), "{reported:?}");
    for settled in ["pij-answered", "pij-historical"] {
        assert!(
            reports_for(&spine, &SeatId::from(settled)).await.is_empty(),
            "{settled} was settled"
        );
    }

    // A second boot finds the report on the spine and stays quiet.
    let again = test_services(
        registry,
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine.clone(),
    )
    .await;
    crate::spawn_waits::recover(
        &again.spawn_waits,
        again.registry.as_ref(),
        again.spine.as_ref(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        reports_for(&spine, &SeatId::from("pij-cut-answer"))
            .await
            .len(),
        1,
        "reported once"
    );
}

#[tokio::test]
async fn spawn_wait_returns_bound_process_and_publishes_event() {
    let registry = Arc::new(FakeRegistry::new());
    let tmux = Arc::new(FakeTmux::new());
    let spine = Arc::new(FakeSpine::new());
    let identity = ProcIdentity {
        pid: 13_242,
        proc_start: 20260902013242,
    };
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine.clone(),
    )
    .await;
    services.tmux = tmux;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&SpawnRequest {
            id: Some("pij-binds-after-spawn".into()),
            harness: Harness::Omp,
            allow_retired: false,
            executable: None,
            model: Some("github-copilot/gpt-5.6-sol".to_string()),
            effort: None,
            cwd: "/abs/tree".to_string(),
            session: Some("fleet".to_string()),
            caller_pane: None,
            name: None,
            parent: Some("pij-parent".into()),
            accept_inbound: false,
            wait_seconds: Some(1),
            no_wait: false,
            resume: None,
            role: None,
            caller: None,
            no_cache_proxy: false,
            trust_folder: false,
            spawn_id: None,
            alt: None,
            as_role: None,
        })
        .send();
    let register = async {
        let spawned = loop {
            if let Some(spawned) = registry
                .get(&SeatId::from("pij-binds-after-spawn"))
                .await
                .expect("read pre-bind row")
            {
                break spawned;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let registered = client
            .post(format!("http://{addr}/v1/register"))
            .bearer_auth("key")
            .json(&Registration {
                supersedes: None,
                id: "runtime-candidate".to_string(),
                harness: "omp".to_string(),
                folder: "/abs/tree".to_string(),
                extension_build: None,
                extension_path: None,
                pane: spawned.pane,
                pid: Some(identity.pid),
                proc_start: Some(identity.proc_start),
                spawn_id: spawned.spawn_id,
                model: Some("github-copilot/gpt-5.6-sol".to_string()),
                actual_model: Some("github-copilot/gpt-5.6-sol".to_string()),
                actual_model_observed: true,
                provider: None,
                effort: None,
                parent: None,
                role: None,
                relay: false,
                native_precedence: None,
            })
            .send()
            .await
            .expect("registration response");
        assert_eq!(registered.status(), reqwest::StatusCode::OK);
    };

    let (response, ()) = tokio::join!(response, register);
    let response = response.expect("spawn response");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let envelope: Envelope<SpawnResponse> = response.json().await.expect("spawn outcome");
    let outcome = envelope.data.expect("spawn outcome data");
    assert!(outcome.dispatched);
    assert!(outcome.bound);
    assert_eq!(outcome.pid, Some(identity.pid));
    assert_eq!(outcome.seat.id.as_str(), "pij-binds-after-spawn");
    assert_eq!(
        outcome.seat.parent.as_ref().map(SeatId::as_str),
        Some("pij-parent")
    );
    let events = spine
        .tail(
            Some(&SeatId::from("pij-binds-after-spawn")),
            pij_core::model::Seq(0),
        )
        .await
        .expect("bind event");
    // `spawn.answered` (F211) follows it, so look for the kind, not the last.
    assert!(
        events.iter().any(|event| event.kind == "spawn.bound"),
        "{events:?}"
    );

    server.abort();
}

#[tokio::test]
async fn spawn_reports_model_mismatch_without_killing_registered_seat() {
    let registry = Arc::new(FakeRegistry::new());
    let tmux = Arc::new(FakeTmux::new().with_standing_capture(
        "Warning: Model requested/model not found\nfooter: pij-model-mismatch · no-model",
    ));
    let spine = Arc::new(FakeSpine::new());
    let identity = ProcIdentity {
        pid: 13_243,
        proc_start: 20260902013243,
    };
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine.clone(),
    )
    .await;
    services.tmux = tmux.clone();
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&SpawnRequest {
            id: Some("pij-model-mismatch".into()),
            harness: Harness::Omp,
            allow_retired: false,
            executable: None,
            model: Some("requested/model".to_string()),
            effort: None,
            cwd: "/abs/tree".to_string(),
            session: Some("fleet".to_string()),
            caller_pane: None,
            name: None,
            parent: None,
            accept_inbound: false,
            wait_seconds: Some(1),
            no_wait: false,
            resume: None,
            role: None,
            caller: None,
            no_cache_proxy: false,
            trust_folder: false,
            spawn_id: None,
            alt: None,
            as_role: None,
        })
        .send();
    let register = async {
        let spawned = loop {
            if let Some(spawned) = registry
                .get(&SeatId::from("pij-model-mismatch"))
                .await
                .expect("read pre-bind row")
            {
                break spawned;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let registered = client
            .post(format!("http://{addr}/v1/register"))
            .bearer_auth("key")
            .json(&Registration {
                supersedes: None,
                id: "pij-model-mismatch".to_string(),
                harness: "omp".to_string(),
                folder: "/abs/tree".to_string(),
                extension_build: None,
                extension_path: None,
                pane: spawned.pane,
                pid: Some(identity.pid),
                proc_start: Some(identity.proc_start),
                spawn_id: spawned.spawn_id,
                model: Some("requested/model".to_string()),
                actual_model: None,
                actual_model_observed: true,
                provider: None,
                effort: None,
                parent: None,
                role: None,
                relay: false,
                native_precedence: None,
            })
            .send()
            .await
            .expect("registration response");
        assert_eq!(registered.status(), reqwest::StatusCode::OK);
    };

    let (response, ()) = tokio::join!(response, register);
    let response = response.expect("spawn response");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
    let body = response.text().await.expect("model mismatch envelope");
    assert!(body.contains("model-mismatch"), "{body}");
    assert!(body.contains("requested/model"), "{body}");
    assert!(body.contains("actual no-model"), "{body}");
    assert!(
        body.contains("footer: pij-model-mismatch · no-model"),
        "{body}"
    );
    let bound = registry
        .get(&SeatId::from("pij-model-mismatch"))
        .await
        .expect("bound row read")
        .expect("bound row retained");
    assert_eq!(
        bound.proc,
        Some(identity),
        "mismatch reports but does not kill the seat"
    );
    assert!(
        tmux.list_panes()
            .await
            .expect("pane list")
            .iter()
            .any(|pane| { pane.id == bound.pane.as_deref().expect("bound pane") })
    );
    let events = spine
        .tail(
            Some(&SeatId::from("pij-model-mismatch")),
            pij_core::model::Seq(0),
        )
        .await
        .expect("mismatch event");
    assert!(
        events.iter().any(|event| event.kind == "spawn.failed"),
        "{events:?}"
    );

    server.abort();
}

#[tokio::test]
async fn reregistration_prefers_exact_id_over_spawn_match_without_fresh_allocation() {
    let identity = ProcIdentity {
        pid: 43,
        proc_start: 20260831090001,
    };
    let mut unrelated = SeatDescriptor::new("pij-a-prebind", Harness::Copilot, "/abs/tree");
    unrelated.pane = Some("%44".to_string());
    unrelated.spawn_id = Some("spawn-shared".to_string());
    let mut existing = SeatDescriptor::new("pij-z-existing", Harness::Copilot, "/abs/tree");
    existing.pane = Some("%44".to_string());
    existing.proc = Some(identity);
    existing.spawn_id = Some("spawn-shared".to_string());
    let registry = Arc::new(FakeRegistry::new().with_seat(unrelated).with_seat(existing));
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&Registration {
            supersedes: None,
            id: "pij-z-existing".to_string(),
            harness: "copilot".to_string(),
            folder: "/abs/tree".to_string(),
            extension_build: None,
            extension_path: None,
            pane: Some("%44".to_string()),
            pid: Some(identity.pid),
            proc_start: Some(identity.proc_start),
            spawn_id: Some("spawn-shared".to_string()),
            model: None,
            actual_model: None,
            actual_model_observed: false,
            provider: None,
            effort: None,
            parent: None,
            role: None,
            relay: false,
            native_precedence: None,
        })
        .send()
        .await
        .expect("repeat registration");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let accepted: Envelope<SeatDescriptor> = response.json().await.expect("descriptor envelope");
    let accepted = accepted.data.expect("descriptor");
    assert_eq!(accepted.id.as_str(), "pij-z-existing");
    assert!(
        !accepted.native_extension_delivery,
        "ordinary registration is not attestation"
    );

    let seats = registry
        .list(SeatFilter::default())
        .await
        .expect("roster after repeat registration");
    let unrelated = seats
        .iter()
        .find(|seat| seat.id.as_str() == "pij-a-prebind")
        .expect("unrelated pre-bind row");
    assert_eq!(unrelated.proc, None, "repeat registration cannot adopt it");
    assert!(!unrelated.native_extension_delivery);

    server.abort();
}

/// Ordinary registration must not copy an old incarnation's native attestation.
#[tokio::test]
async fn registration_does_not_inherit_native_capability_from_another_incarnation() {
    let identity = ProcIdentity {
        pid: 47,
        proc_start: 20260831090005,
    };
    let mut stamped = SeatDescriptor::new("pij-ported", Harness::Copilot, "/abs/tree");
    stamped.pane = Some("%47".to_string());
    stamped.spawn_id = Some("spawn-old".to_string());
    stamped.proc = Some(ProcIdentity {
        pid: 46,
        proc_start: 46,
    });
    stamped.harness_session = Some("native-old".into());
    stamped.native_extension_delivery = true;
    let registry = Arc::new(FakeRegistry::new().with_seat(stamped.clone()));
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&Registration {
            supersedes: None,
            // Exact id match, so the spawn_id fallback never runs.
            id: "pij-ported".to_string(),
            harness: "copilot".to_string(),
            folder: "/abs/tree".to_string(),
            extension_build: None,
            extension_path: None,
            pane: Some("%47".to_string()),
            pid: Some(identity.pid),
            proc_start: Some(identity.proc_start),
            // A different incarnation must not inherit native ownership.
            spawn_id: Some("spawn-new".to_string()),
            model: None,
            actual_model: None,
            actual_model_observed: false,
            provider: None,
            effort: None,
            parent: None,
            role: None,
            relay: false,
            native_precedence: None,
        })
        .send()
        .await
        .expect("registration with a mismatched spawn id");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let refused: Envelope<SeatDescriptor> = response.json().await.expect("refusal envelope");
    assert!(!refused.ok);
    assert_eq!(registry.get(&stamped.id).await.unwrap(), Some(stamped));

    server.abort();
}

/// THE FOURTH ARM. spawn_id + pane alone is not enough: the matched row must also
/// be UNBOUND. Without `proc.is_none()` a registration could adopt a row whose
/// process is ALREADY ALIVE — one live seat quietly taking over another's identity
/// on a reused pane, which is worse than the two-row defect this unit fixes
/// because it looks correct from both ends separately.
///
/// Mutate the `seat.proc.is_none()` clause out of the fallback in `http/mod.rs`
/// and this test must fail.
#[tokio::test]
async fn registration_cannot_adopt_a_spawn_match_that_is_already_bound() {
    let squatter = ProcIdentity {
        pid: 45,
        proc_start: 20260831090003,
    };
    let incumbent = ProcIdentity {
        pid: 46,
        proc_start: 20260831090004,
    };
    let mut live = SeatDescriptor::new("pij-already-bound", Harness::Copilot, "/abs/tree");
    live.pane = Some("%46".to_string());
    live.spawn_id = Some("spawn-bound".to_string());
    live.native_extension_delivery = true;
    live.harness_session = Some("native-incumbent".into());
    // The row is BOUND: its process is alive and it is nobody's pre-bind row.
    live.proc = Some(incumbent);
    let registry = Arc::new(FakeRegistry::new().with_seat(live));
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(squatter).with_proc(incumbent));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&Registration {
            supersedes: None,
            id: "pij-runtime-squatter".to_string(),
            harness: "copilot".to_string(),
            folder: "/abs/tree".to_string(),
            extension_build: None,
            extension_path: None,
            pane: Some("%46".to_string()),
            pid: Some(squatter.pid),
            proc_start: Some(squatter.proc_start),
            spawn_id: Some("spawn-bound".to_string()),
            model: None,
            actual_model: None,
            actual_model_observed: false,
            provider: None,
            effort: None,
            parent: None,
            role: None,
            relay: false,
            native_precedence: None,
        })
        .send()
        .await
        .expect("registration against a bound row");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let accepted: Envelope<SeatDescriptor> = response.json().await.expect("descriptor envelope");
    let accepted = accepted.data.expect("descriptor");
    assert_eq!(
        accepted.id.as_str(),
        "pij-runtime-squatter",
        "a bound row must never be adopted — the registration gets its own row"
    );
    assert!(
        !accepted.native_extension_delivery,
        "no capability inherited from another seat"
    );

    let seats = registry.list(SeatFilter::default()).await.expect("roster");
    let incumbent_row = seats
        .iter()
        .find(|seat| seat.id.as_str() == "pij-already-bound")
        .expect("the incumbent row must survive untouched");
    assert_eq!(
        incumbent_row.proc,
        Some(incumbent),
        "the live seat must still own its own process"
    );
    assert!(incumbent_row.native_extension_delivery);

    server.abort();
}

#[tokio::test]
async fn registration_cannot_adopt_a_spawn_match_from_another_pane() {
    let identity = ProcIdentity {
        pid: 44,
        proc_start: 20260831090002,
    };
    let mut unrelated =
        SeatDescriptor::new("pij-prebind-other-pane", Harness::Copilot, "/abs/tree");
    unrelated.pane = Some("%44".to_string());
    unrelated.spawn_id = Some("spawn-shared".to_string());
    let registry = Arc::new(FakeRegistry::new().with_seat(unrelated));
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(identity));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/register"))
        .bearer_auth("key")
        .json(&Registration {
            supersedes: None,
            id: "pij-runtime-other-pane".to_string(),
            harness: "copilot".to_string(),
            folder: "/abs/tree".to_string(),
            extension_build: None,
            extension_path: None,
            pane: Some("%45".to_string()),
            pid: Some(identity.pid),
            proc_start: Some(identity.proc_start),
            spawn_id: Some("spawn-shared".to_string()),
            model: None,
            actual_model: None,
            actual_model_observed: false,
            provider: None,
            effort: None,
            parent: None,
            role: None,
            relay: false,
            native_precedence: None,
        })
        .send()
        .await
        .expect("registration from another pane");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let accepted: Envelope<SeatDescriptor> = response.json().await.expect("descriptor envelope");
    let accepted = accepted.data.expect("descriptor");
    assert_eq!(accepted.id.as_str(), "pij-runtime-other-pane");
    assert!(
        !accepted.native_extension_delivery,
        "another pane does not confer attestation"
    );

    let unrelated = registry
        .list(SeatFilter::default())
        .await
        .expect("roster after unrelated registration")
        .into_iter()
        .find(|seat| seat.id.as_str() == "pij-prebind-other-pane")
        .expect("unrelated pre-bind row remains");
    assert_eq!(unrelated.proc, None);
    assert!(!unrelated.native_extension_delivery);

    server.abort();
}

#[tokio::test]
async fn ordinary_registration_preserves_native_attestation_and_claude_consent() {
    let copilot_proc = ProcIdentity {
        pid: 43,
        proc_start: 20260831103043,
    };
    let claude_proc = ProcIdentity {
        pid: 44,
        proc_start: 20260831103044,
    };
    let registry = Arc::new(FakeRegistry::new());
    let mut copilot = SeatDescriptor::new("pij-copilot", Harness::Copilot, "/abs/tree");
    copilot.pane = Some("%43".to_string());
    copilot.proc = Some(copilot_proc);
    copilot.spawn_id = Some("spawn-copilot".to_string());
    copilot.native_extension_delivery = true;
    copilot.harness_session = Some("native-copilot".into());
    registry.put(copilot).await.unwrap();
    let mut claude = SeatDescriptor::new("pij-claude", Harness::Claude, "/abs/tree");
    claude.pane = Some("%44".to_string());
    claude.proc = Some(claude_proc);
    claude.spawn_id = Some("spawn-claude".to_string());
    claude.cross_session_inbound_accept = Some(true);
    registry.put(claude).await.unwrap();

    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.liveness = Arc::new(
        FakeLiveness::new()
            .with_proc(copilot_proc)
            .with_proc(claude_proc),
    );
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();

    for (id, harness, pane, identity, spawn_id) in [
        (
            "pij-copilot",
            "copilot",
            "%43",
            copilot_proc,
            "spawn-copilot",
        ),
        ("pij-claude", "claude", "%44", claude_proc, "spawn-claude"),
    ] {
        let response = client
            .post(format!("http://{addr}/v1/register"))
            .bearer_auth("key")
            .json(&Registration {
                supersedes: None,
                id: id.to_string(),
                harness: harness.to_string(),
                folder: "/abs/tree".to_string(),
                extension_build: None,
                extension_path: None,
                pane: Some(pane.to_string()),
                pid: Some(identity.pid),
                proc_start: Some(identity.proc_start),
                spawn_id: Some(spawn_id.to_string()),
                model: None,
                actual_model: None,
                actual_model_observed: false,
                provider: None,
                effort: None,
                parent: None,
                role: None,
                relay: false,
                native_precedence: None,
            })
            .send()
            .await
            .expect("repeat registration");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    assert!(
        registry
            .get(&"pij-copilot".into())
            .await
            .unwrap()
            .unwrap()
            .native_extension_delivery
    );
    assert_eq!(
        registry
            .get(&"pij-claude".into())
            .await
            .unwrap()
            .unwrap()
            .cross_session_inbound_accept,
        Some(true)
    );

    server.abort();
}

#[tokio::test]
async fn registration_refuses_uncorroborated_or_half_process_identity() {
    let registry = Arc::new(FakeRegistry::new());
    let services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let base = Registration {
        supersedes: None,
        id: "pij-claim".to_string(),
        harness: "omp".to_string(),
        folder: "/abs/tree".to_string(),
        extension_build: None,
        extension_path: None,
        pane: None,
        pid: Some(7),
        proc_start: Some(11),
        spawn_id: None,
        model: None,
        actual_model: None,
        actual_model_observed: false,
        provider: None,
        effort: None,
        parent: None,
        role: None,
        relay: false,
        native_precedence: None,
    };
    for (label, claim, expected) in [
        ("uncorroborated", base.clone(), "daemon observed process 7"),
        (
            "half identity",
            Registration {
                proc_start: None,
                ..base
            },
            "pid and proc_start must travel together",
        ),
    ] {
        let response = client
            .post(format!("http://{addr}/v1/register"))
            .bearer_auth("key")
            .json(&claim)
            .send()
            .await
            .expect("registration refusal");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{label}"
        );
        assert!(
            response.text().await.expect("body").contains(expected),
            "{label}"
        );
    }
    assert!(
        registry.calls().is_empty(),
        "invalid evidence reaches no registry statement"
    );

    server.abort();
}

/// Nit 3 of the #73 recheck: `_pij` belongs to the daemon's tmux control
/// client. A seat spawned there would share a session pij creates and destroys
/// for itself, so the spawn is refused by name, whether `_pij` was asked for or
/// resolved from the caller's pane, before anything launches.
#[tokio::test]
async fn spawn_into_the_control_session_is_refused_by_name() {
    let registry = Arc::new(FakeRegistry::new());
    let tmux = Arc::new(FakeTmux::new().with_pane(Pane {
        id: "%in-pij".to_string(),
        session: "_pij".to_string(),
        window: "someones-job".to_string(),
        title: String::new(),
        cursor_x: None,
        cursor_y: None,
    }));
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.tmux = tmux.clone();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    for (session, pane) in [(Some("_pij"), None), (None, Some("%in-pij"))] {
        let response = client
            .post(format!("http://{addr}/v1/spawn"))
            .bearer_auth("key")
            .json(&SpawnRequest {
                id: Some("pij-in-control".into()),
                harness: Harness::Claude,
                allow_retired: false,
                executable: Some("/bin/claude".to_string()),
                model: None,
                effort: None,
                cwd: "/abs/tree".to_string(),
                session: session.map(str::to_string),
                caller_pane: pane.map(str::to_string),
                name: None,
                parent: Some("pij-parent".into()),
                accept_inbound: false,
                wait_seconds: None,
                no_wait: true,
                resume: None,
                role: None,
                caller: None,
                no_cache_proxy: false,
                trust_folder: false,
                spawn_id: None,
                alt: None,
                as_role: None,
            })
            .send()
            .await
            .expect("spawn request");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.expect("refusal envelope");
        assert_eq!(body["details"]["code"], "E-RS-CONTROL-SESSION", "{body}");
        assert_eq!(body["error"], "refused", "{body}");
        assert_eq!(
            body["meta"],
            "`_pij` is the tmux session of pij's own control client, not a place for \
             seats — pass --session <your tmux session>",
            "{body}"
        );
    }
    assert!(
        tmux.calls()
            .iter()
            .all(|call| !call.starts_with("new_window")),
        "refused before launch: {:?}",
        tmux.calls()
    );
    assert!(
        registry
            .list(SeatFilter::default())
            .await
            .expect("roster")
            .is_empty()
    );
    server.abort();
}

#[tokio::test]
async fn spawn_stamps_only_the_argv_that_reached_the_observed_launch() {
    let registry = Arc::new(FakeRegistry::new());
    let tmux = Arc::new(FakeTmux::new().with_pane(Pane {
        id: "%caller".to_string(),
        session: "fleet".to_string(),
        window: "orchestrator".to_string(),
        title: String::new(),
        cursor_x: None,
        cursor_y: None,
    }));
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.tmux = tmux.clone();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();

    let request =
        |id: &str, accept_inbound: bool, session: Option<&str>, pane: Option<&str>| SpawnRequest {
            id: Some(id.into()),
            harness: Harness::Claude,
            allow_retired: false,
            executable: Some("/path with spaces/claude".to_string()),
            model: Some("provider/model".to_string()),
            effort: Some("high".to_string()),
            cwd: "/abs/tree".to_string(),
            session: session.map(str::to_string),
            caller_pane: pane.map(str::to_string),
            name: None,
            parent: Some("pij-parent".into()),
            accept_inbound,
            wait_seconds: None,
            no_wait: true,
            resume: None,
            role: None,
            caller: None,
            no_cache_proxy: false,
            trust_folder: false,
            spawn_id: None,
            alt: None,
            as_role: None,
        };

    for (id, accept, session, pane) in [
        ("pij-closed", false, None, Some("%caller")),
        ("pij-open", true, Some("fleet"), None),
    ] {
        let response = client
            .post(format!("http://{addr}/v1/spawn"))
            .bearer_auth("key")
            .json(&request(id, accept, session, pane))
            .send()
            .await
            .expect("spawn request");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let envelope: Envelope<SeatDescriptor> = response.json().await.expect("spawn envelope");
        let descriptor = envelope.data.expect("descriptor");
        assert_eq!(descriptor.id.as_str(), id);
        assert_eq!(descriptor.proc, None, "spawn writes a pre-bind row");
        assert_eq!(descriptor.cross_session_inbound_accept, Some(accept));
        let spawn_id = descriptor.spawn_id.expect("launcher stamps spawn id");
        assert_eq!(spawn_id.len(), 34);
        assert!(spawn_id.strip_prefix("s-").is_some_and(|hex| {
            hex.chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        }));
        assert_eq!(descriptor.model.as_deref(), Some("provider/model"));
        assert_eq!(descriptor.provider, None, "provider was not resolved");
        assert_eq!(descriptor.effort.as_deref(), Some("high"));
    }

    let calls = tmux.calls();
    assert_eq!(calls[0], "list_panes");
    assert!(calls[1].contains("new_window:fleet:pij-closed:"));
    assert!(calls[1].contains("__spawn-child"));
    assert!(calls[1].contains("\"env\""));
    assert!(calls[1].contains("PIJ_SESSION_ID=pij-closed"));
    assert!(calls[1].contains("/path with spaces/claude"));
    assert!(!calls[1].contains("crossSessionInbound"));
    assert!(calls[2].contains("new_window:fleet:pij-open:"));
    assert!(calls[2].contains("__spawn-child"));
    assert!(calls[2].contains("\"env\""));
    assert!(calls[2].contains("PIJ_SESSION_ID=pij-open"));
    assert!(calls[2].contains("/path with spaces/claude"));
    assert!(calls[2].contains(r#"{\"crossSessionInbound\":\"accept\"}"#));

    let collision = client
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&request("pij-open", true, Some("fleet"), None))
        .send()
        .await
        .expect("collision request");
    assert_eq!(collision.status(), reqwest::StatusCode::BAD_REQUEST);
    let collision_body = collision.text().await.expect("collision body");
    assert!(collision_body.contains("already exists and is not tombstoned"));
    assert!(collision_body.contains("choose another --id or tombstone it before respawning"));
    assert!(!collision_body.contains("reviv"));
    assert_eq!(tmux.calls().len(), 3, "collision launches no extra process");

    let unresolved = client
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&request("pij-unresolved", false, None, Some("%missing")))
        .send()
        .await
        .expect("unresolved request");
    assert_eq!(unresolved.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(
        unresolved
            .text()
            .await
            .expect("unresolved body")
            .contains("pass --session")
    );
    assert_eq!(tmux.calls().last().expect("last call"), "list_panes");

    server.abort();
}

/// Plan 116's "Claude seats accept inbound by default" is a CLI default
/// (`prepare_spawn_request`), not a daemon one. `accept_inbound` on the wire
/// is a plain `bool`, which cannot distinguish "the caller said no" from "the
/// caller never considered it" — so this handler applies no default of its
/// own and never could without a tri-state field (a follow-up, not built
/// here). A direct `/v1/spawn` caller — another client, or a routing shim
/// that does not go through the CLI — gets pre-116 behaviour: no consent
/// unless the request says so. This test pins that boundary so it stays a
/// named, scoped fact instead of a silently-assumed one.
#[tokio::test]
async fn direct_http_spawn_carries_no_claude_default_the_cli_owns_it() {
    let registry = Arc::new(FakeRegistry::new());
    let tmux = Arc::new(FakeTmux::new().with_pane(Pane {
        id: "%caller".to_string(),
        session: "fleet".to_string(),
        window: "orchestrator".to_string(),
        title: String::new(),
        cursor_x: None,
        cursor_y: None,
    }));
    let mut services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.tmux = tmux.clone();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{addr}/v1/spawn"))
        .bearer_auth("key")
        .json(&SpawnRequest {
            id: Some("pij-plan116-direct".into()),
            harness: Harness::Claude,
            allow_retired: false,
            executable: None,
            model: None,
            effort: None,
            cwd: "/abs/tree".to_string(),
            session: Some("fleet".to_string()),
            caller_pane: None,
            name: None,
            parent: None,
            accept_inbound: false,
            wait_seconds: None,
            no_wait: true,
            resume: None,
            role: None,
            caller: None,
            no_cache_proxy: false,
            trust_folder: false,
            spawn_id: None,
            alt: None,
            as_role: None,
        })
        .send()
        .await
        .expect("spawn request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let envelope: Envelope<SeatDescriptor> = response.json().await.expect("spawn envelope");
    let descriptor = envelope.data.expect("descriptor");
    assert_eq!(
        descriptor.cross_session_inbound_accept,
        Some(false),
        "a direct /v1/spawn caller sending accept_inbound:false gets no consent — \
         the plan 116 default lives only in the CLI, and the daemon must never \
         invent one behind a bool it cannot tell 'unset' from"
    );

    server.abort();
}

#[tokio::test]
async fn send_enqueues_exactly_once_and_refuses_remote_without_federation() {
    let queue = Arc::new(CountingQueue::default());
    // The recipient must EXIST now. The route used to enqueue without consulting
    // the registry at all, so this test passed against a roster that had never
    // heard of `pij-b` — which is precisely the gap that let a private payload
    // shape survive: nothing on this path ever asked the delivery service
    // anything. An unregistered recipient is a 404 here, and that is the route
    // working.
    let registry = Arc::new(FakeRegistry::new());
    // Registered but UNBOUND (no process identity), so routing queues it. This
    // test's subject is the enqueue — one row, the caller's dedupe key, and a
    // payload the inbox can decode — so the recipient is arranged to reach that
    // path honestly rather than by a transport that refuses.
    let recipient = SeatDescriptor::new("pij-b", Harness::Omp, "/abs/tree");
    registry.put(recipient).await.expect("register recipient");
    let services = test_services(registry, queue.clone(), Arc::new(FakeSpine::new())).await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let request = SendRequest {
        fyi: false,
        force: false,
        reason: None,
        from: "pij-a".into(),
        from_machine: None,
        to: Destination::local("pij-b"),
        body: "hello".to_string(),
        msg_id: "m-1".to_string(),
        in_reply_to: Some("m-0".to_string()),
    };

    let response = client
        .post(format!("http://{addr}/v1/send"))
        .bearer_auth("key")
        .json(&request)
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let receipt: Envelope<Receipt> = response.json().await.expect("receipt envelope");
    assert!(matches!(
        receipt.data.expect("receipt").outcome,
        pij_core::model::DeliveryOutcome::Queued {
            reason: Some(reason),
            next_retry_at: Some(0),
            ..
        } if reason == "pre-bind"
    ));

    let jobs = queue.jobs();
    assert_eq!(jobs.len(), 1, "the request path performs one enqueue");
    assert_eq!(
        jobs[0].kind,
        pij_core::delivery::delivery_kind(&"pij-b".into())
    );
    assert_eq!(jobs[0].dedupe_key, "m-1");
    // Decoded as `Msg` — the SAME type `DeliveryService::inbox` decodes this
    // queue as. The old assertion decoded the route's own private shape, so both
    // halves of the round trip passed while the round trip itself could never
    // work. Assert the consumer's type, never the producer's.
    let queued: Msg = serde_json::from_str(&jobs[0].payload).expect("queued body");
    assert_eq!(queued.msg_id, request.msg_id);
    assert_eq!(queued.from, request.from);
    assert_eq!(queued.from_machine, None);
    assert_eq!(queued.to, request.to.seat);
    assert_eq!(queued.body, request.body);
    // A NON-None value, because every other construction in the workspace passes
    // None: a regression that dropped the field at the Msg boundary — the exact
    // defect F3 fixed — would otherwise pass the whole suite.
    assert_eq!(
        queued.in_reply_to.as_deref(),
        Some("m-0"),
        "the answered msg_id must survive into the durable payload"
    );

    let remote = SendRequest {
        to: Destination {
            seat: "pij-b".into(),
            machine: Some("laptop".to_string()),
        },
        msg_id: "m-2".to_string(),
        ..request
    };
    let response = client
        .post(format!("http://{addr}/v1/send"))
        .bearer_auth("key")
        .json(&remote)
        .send()
        .await
        .expect("remote send");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(
        response
            .text()
            .await
            .expect("body")
            .contains("require a pairing in peers.toml")
    );
    assert_eq!(
        queue.jobs().len(),
        1,
        "a refused remote send enqueues nothing"
    );

    server.abort();
}

#[tokio::test]
async fn inbox_claims_without_evidence_then_ack_records_machine_graded_reader_read() {
    let registry = Arc::new(FakeRegistry::new());
    registry
        .put(SeatDescriptor::new("pij-reader", Harness::Omp, "/abs/tree"))
        .await
        .expect("register pull recipient");
    let queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
    let spine = Arc::new(FakeSpine::new());
    let services = test_services(registry, queue.clone(), spine.clone()).await;
    services
        .delivery
        .accept(Msg {
            from: "pij-sender".into(),
            from_machine: None,
            to: "pij-reader".into(),
            body: "one durable body".to_string(),
            msg_id: "m-inbox-1".to_string(),
            in_reply_to: None,
            command: None,
        })
        .await
        .expect("queue message");
    let (addr, server) = spawn(router_with_config(
        services,
        config("local-key", &[("laptop", "peer-key")]),
    ))
    .await;
    let client = reqwest::Client::new();
    let peek = client
        .get(format!("http://{addr}/v1/inbox"))
        .bearer_auth("local-key")
        .query(&[("seat", "pij-reader"), ("wait", "false"), ("peek", "true")])
        .send()
        .await
        .expect("peek inbox");
    assert_eq!(peek.status(), reqwest::StatusCode::OK);
    let peeked: Envelope<Vec<crate::delivery::InboxClaim>> =
        peek.json().await.expect("peek envelope");
    let peeked = peeked.data.expect("peeked page");
    assert_eq!(peeked.len(), 1);
    assert_eq!(peeked[0].message.body, "one durable body");
    assert!(queue.acked().is_empty(), "peek must not acknowledge");
    assert!(
        spine
            .tail(Some(&SeatId::from("pij-reader")), Seq(0))
            .await
            .expect("audit after peek")
            .iter()
            .all(|event| event.kind != INBOX_ACK_EVENT_KIND),
        "peek emits no read attestation"
    );

    let response = client
        .get(format!("http://{addr}/v1/inbox"))
        .bearer_auth("local-key")
        .query(&[("seat", "pij-reader"), ("wait", "false")])
        .send()
        .await
        .expect("claim inbox");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let page: Envelope<Vec<crate::delivery::InboxClaim>> =
        response.json().await.expect("inbox page envelope");
    let claims = page.data.expect("claimed page");
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].message.body, "one durable body");
    assert!(queue.acked().is_empty(), "GET records no ReaderRead");
    assert!(
        spine
            .tail(Some(&SeatId::from("pij-reader")), Seq(0))
            .await
            .expect("audit before ack")
            .iter()
            .all(|event| event.kind != INBOX_ACK_EVENT_KIND),
        "GET emits no read attestation"
    );

    let acknowledgement = InboxAckRequest {
        delivery_outcome: None, // Deliberately forged: bearer auth is machine-grade and cannot name the
        // seat. Attribution must come from the queue authority's claimed job.
        seat: "pij-forged-reader".into(),
        job_id: claims[0].job_id,
        native: Default::default(),
        control_outcome: None,
    };
    let ack = client
        .post(format!("http://{addr}/v1/inbox/ack"))
        .bearer_auth("local-key")
        .json(&acknowledgement)
        .send()
        .await
        .expect("ack inbox");
    assert_eq!(ack.status(), reqwest::StatusCode::OK);
    assert_eq!(queue.acked(), [(claims[0].job_id, Outcome::Done)]);
    let read_events: Vec<_> = spine
        .tail(Some(&SeatId::from("pij-reader")), Seq(0))
        .await
        .expect("read audit")
        .into_iter()
        .filter(|event| event.kind == INBOX_ACK_EVENT_KIND)
        .collect();
    assert_eq!(read_events.len(), 1);
    let audit: serde_json::Value =
        serde_json::from_str(&read_events[0].payload).expect("read audit payload");
    assert_eq!(audit["job_id"], claims[0].job_id.0);
    assert_eq!(audit["authenticated_machine"], "local");
    assert_eq!(audit["evidence_grade"], "machine");
    assert_eq!(audit["outcome"], "reader-read");
    assert!(
        spine
            .tail(Some(&SeatId::from("pij-forged-reader")), Seq(0))
            .await
            .expect("forged seat audit")
            .iter()
            .all(|event| event.kind != INBOX_ACK_EVENT_KIND),
        "request body cannot forge reader attribution"
    );

    let invalid = client
        .post(format!("http://{addr}/v1/inbox/ack"))
        .bearer_auth("local-key")
        .json(&InboxAckRequest {
            delivery_outcome: None,
            seat: "pij-forged-reader".into(),
            job_id: pij_core::model::JobId(999_999),
            native: Default::default(),
            control_outcome: None,
        })
        .send()
        .await
        .expect("invalid ack request");
    assert_eq!(invalid.status(), reqwest::StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        spine
            .tail(Some(&SeatId::from("pij-reader")), Seq(0))
            .await
            .expect("audit after failed ack")
            .iter()
            .filter(|event| event.kind == INBOX_ACK_EVENT_KIND)
            .count(),
        1,
        "failed ledger acknowledgement must not mint attestation evidence"
    );

    let empty = client
        .get(format!("http://{addr}/v1/inbox"))
        .bearer_auth("local-key")
        .query(&[("seat", "pij-reader"), ("wait", "false")])
        .send()
        .await
        .expect("second read");
    let empty: Envelope<Vec<crate::delivery::InboxClaim>> =
        empty.json().await.expect("empty inbox envelope");
    assert!(empty.data.expect("empty page").is_empty());

    server.abort();
}

#[tokio::test]
async fn seats_performs_one_unfiltered_registry_list() {
    let mut seat = SeatDescriptor::new("pij-b", pij_core::model::Harness::Omp, "/abs/tree");
    seat.harness_session = Some("omp-native-seat".to_string());
    let registry = Arc::new(FakeRegistry::new().with_seat(seat));
    let services = test_services(
        registry.clone(),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .get(format!("http://{addr}/v1/seats"))
        .bearer_auth("key")
        .send()
        .await
        .expect("seats");
    let body: Envelope<serde_json::Value> = response.json().await.expect("seats envelope");
    let roster = body.data.expect("data");
    assert_eq!(roster["seats"].as_array().expect("seat rows").len(), 1);
    assert_eq!(roster["seats"][0]["machine"], "workstation");
    assert_eq!(roster["seats"][0]["session"], "omp-native-seat");
    assert_eq!(roster["seats"][0]["generation"], "rs");
    assert_eq!(roster["unavailable"], serde_json::json!([]));
    assert_eq!(registry.calls(), ["list"]);

    server.abort();
}

#[tokio::test]
async fn events_are_live_by_default_and_frame_unknown_kinds_with_a_cursor() {
    let spine = Arc::new(FakeSpine::new());
    let services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine,
    )
    .await;
    let bus = services.event_bus.clone();
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let mut response = reqwest::Client::new()
        .get(format!("http://{addr}/v1/events"))
        .bearer_auth("key")
        .send()
        .await
        .expect("events");

    let hello = response.chunk().await.expect("hello chunk").expect("hello");
    assert!(matches!(
        wire::decode_event_line(1, std::str::from_utf8(&hello).expect("utf8").trim())
            .expect("hello"),
        WireEvent::Hello { .. }
    ));

    bus.publish(Event {
        seq: None,
        v: wire::EVENT_VERSION,
        at: 7,
        kind: "future.kind".to_string(),
        seat: Some("pij-b".into()),
        payload: "{\"new\":true}".to_string(),
    })
    .await
    .expect("publish");

    let frame = tokio::time::timeout(Duration::from_secs(1), response.chunk())
        .await
        .expect("unknown kind must be forwarded, not filtered")
        .expect("frame chunk")
        .expect("frame");
    let frame: StreamFrame = serde_json::from_slice(&frame).expect("event frame");
    let (machine, cursor, event) = expect_event(frame.clone());
    assert_eq!(machine, "workstation");
    assert_eq!(cursor, 1);
    assert_eq!(event.kind, "future.kind");
    let encoded = serde_json::to_value(&frame).expect("serialize frame");
    assert!(
        encoded["event"].get("seq").is_none(),
        "cursor stays out of event body"
    );

    server.abort();
}

/// F284 (outage): every subscription of a PAIRED daemon replays each peer's
/// status first, as a `peer_state` frame. The OMP extension, as shipped,
/// decodes only event frames: it threw on that first frame, dropped the
/// stream and reconnected for ever, so no message reached an OMP seat while
/// the daemon was paired. A reader gets `peer_state` only when it asks.
#[tokio::test]
async fn a_paired_daemon_sends_peer_state_frames_only_to_a_reader_that_asks() {
    let services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let bus = services.event_bus.clone();
    let federation = Arc::new(
        FederationService::new(
            "workstation".to_string(),
            [PeerDefinition {
                alias: "laptop".to_string(),
                url: "http://127.0.0.1:1".to_string(),
                key: "pair-key".to_string(),
            }],
            Arc::clone(&services.queue),
            Arc::clone(&services.event_bus),
            federation_policy(),
        )
        .expect("federation"),
    );
    let (addr, server) = spawn(router_with_federation(
        services,
        config("key", &[]),
        federation,
    ))
    .await;
    // Reads whole lines off one response, at most 5 s for each.
    async fn next_line(response: &mut reqwest::Response, pending: &mut Vec<u8>) -> String {
        loop {
            if let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                return String::from_utf8(line).expect("utf8").trim().to_string();
            }
            let chunk = tokio::time::timeout(Duration::from_secs(5), response.chunk())
                .await
                .expect("the stream stalled")
                .expect("chunk")
                .expect("the stream ended");
            pending.extend_from_slice(&chunk);
        }
    }
    let attach = |query: &'static str| {
        reqwest::Client::new()
            .get(format!("http://{addr}/v1/events{query}"))
            .bearer_auth("key")
            .send()
    };

    let mut plain = attach("").await.expect("events");
    let mut asked = attach("?peer_state=true").await.expect("events");
    let (mut plain_pending, mut asked_pending) = (Vec::new(), Vec::new());
    assert!(
        next_line(&mut plain, &mut plain_pending)
            .await
            .contains("\"hello\":true")
    );
    assert!(
        next_line(&mut asked, &mut asked_pending)
            .await
            .contains("\"hello\":true")
    );
    bus.publish(Event {
        seq: None,
        v: wire::EVENT_VERSION,
        at: 7,
        kind: "message.pushed".to_string(),
        seat: Some("pij-b".into()),
        payload: "{}".to_string(),
    })
    .await
    .expect("publish");

    let first: StreamFrame =
        serde_json::from_str(&next_line(&mut plain, &mut plain_pending).await).expect("frame");
    assert_eq!(
        expect_event(first).2.kind,
        "message.pushed",
        "a reader that did not ask sees the message, and no peer_state before it"
    );
    let first: StreamFrame =
        serde_json::from_str(&next_line(&mut asked, &mut asked_pending).await).expect("frame");
    assert!(
        matches!(&first, StreamFrame::PeerState { machine, .. } if machine == "laptop"),
        "a reader that asked gets the peer's state: {first:?}"
    );
    server.abort();
}

/// F284: the peer_state line in the shared wire fixture is the daemon's own
/// serialization, so the extension's test reads the bytes this daemon sends.
#[test]
fn the_wire_fixtures_peer_state_line_is_what_the_daemon_writes() {
    let fixture = pij_testkit::fixtures::read("wire/events-v1-peer-state.ndjson");
    let line = fixture
        .lines()
        .nth(1)
        .expect("a peer_state line after Hello");
    let frame = StreamFrame::PeerState {
        machine: "laptop".to_string(),
        state: PeerStreamState::Connected,
        retry_in_ms: None,
        dropped: None,
        reason: None,
    };
    assert_eq!(serde_json::to_string(&frame).expect("encode"), line);
}

/// Plan 187: a replay longer than one page reaches the wire as every frame
/// once, in cursor order, after the hello, and then the stream stays live.
#[tokio::test]
async fn a_multi_page_replay_streams_every_frame_once_then_stays_live() {
    let backlog = 2 * crate::events::REPLAY_PAGE_ROWS as u64 + 3;
    let spine = Arc::new(FakeSpine::new());
    let services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine,
    )
    .await;
    let bus = services.event_bus.clone();
    let event = |at: u64| Event {
        seq: None,
        v: wire::EVENT_VERSION,
        at,
        kind: "message".to_string(),
        seat: None,
        payload: "{}".to_string(),
    };
    for at in 1..=backlog {
        bus.publish(event(at)).await.expect("publish replay");
    }
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let mut response = reqwest::Client::new()
        .get(format!("http://{addr}/v1/events"))
        .query(&[("since", r#"{"workstation":0}"#)])
        .bearer_auth("key")
        .send()
        .await
        .expect("events");

    let mut pending = Vec::new();
    let mut lines = Vec::new();
    while lines.len() < backlog as usize + 1 {
        let chunk = tokio::time::timeout(Duration::from_secs(5), response.chunk())
            .await
            .expect("replay stalled")
            .expect("chunk")
            .expect("stream ended");
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            lines.push(line);
        }
    }
    assert!(matches!(
        wire::decode_event_line(1, std::str::from_utf8(&lines[0]).expect("utf8").trim())
            .expect("hello"),
        WireEvent::Hello { .. }
    ));
    let cursors: Vec<u64> = lines[1..]
        .iter()
        .map(|line| expect_event(serde_json::from_slice(line).expect("frame")).1)
        .collect();
    assert_eq!(cursors, (1..=backlog).collect::<Vec<_>>());

    bus.publish(event(backlog + 1)).await.expect("publish live");
    let live = tokio::time::timeout(Duration::from_secs(1), response.chunk())
        .await
        .expect("live stalled")
        .expect("live chunk")
        .expect("live");
    let live: StreamFrame = serde_json::from_slice(&live).expect("live frame");
    assert_eq!(expect_event(live).1, backlog + 1);

    server.abort();
}

/// A spine whose `fail_on`-th page read fails.
struct FailingPageSpine {
    inner: FakeSpine,
    page_reads: AtomicUsize,
    fail_on: usize,
}

#[async_trait]
impl Spine for FailingPageSpine {
    async fn append(&self, event: Event) -> Result<Seq> {
        self.inner.append(event).await
    }
    async fn tail(&self, seat: Option<&SeatId>, since: Seq) -> Result<Vec<Event>> {
        self.inner.tail(seat, since).await
    }
    async fn tail_page(&self, since: Seq, limit: usize) -> Result<Vec<Event>> {
        if self.page_reads.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_on {
            return Err(PijError::Adapter {
                adapter: "test/failing-page".into(),
                message: "injected: database is locked".into(),
            });
        }
        self.inner.tail_page(since, limit).await
    }
    async fn newest(&self) -> Result<Seq> {
        self.inner.newest().await
    }

    async fn latest(
        &self,
        seat: &pij_core::model::SeatId,
    ) -> pij_core::error::Result<Option<pij_core::model::Event>> {
        self.inner.latest(seat).await
    }

    async fn seat_page(
        &self,
        seat: &pij_core::model::SeatId,
        since: pij_core::model::Seq,
        limit: usize,
    ) -> pij_core::error::Result<Vec<pij_core::model::Event>> {
        self.inner.seat_page(seat, since, limit).await
    }
    async fn latest_matching(&self, seat: &SeatId, kinds: &[&str]) -> Result<Option<Event>> {
        self.inner.latest_matching(seat, kinds).await
    }
    async fn all_matching(&self, seat: &SeatId, kinds: &[&str]) -> Result<Vec<Event>> {
        self.inner.all_matching(seat, kinds).await
    }
    async fn all_matching_after(
        &self,
        seat: &SeatId,
        kinds: &[&str],
        after: Seq,
    ) -> Result<Vec<Event>> {
        self.inner.all_matching_after(seat, kinds, after).await
    }
    async fn latest_matching_message(
        &self,
        seat: &SeatId,
        kind: &str,
        msg_id: &str,
    ) -> Result<Option<Event>> {
        self.inner.latest_matching_message(seat, kind, msg_id).await
    }
    async fn matching_since(
        &self,
        seat: &SeatId,
        window: &pij_core::ports::SpineWindow,
    ) -> Result<Vec<Event>> {
        self.inner.matching_since(seat, window).await
    }
}

/// Review S1: a replay page that fails after the first ends the WHOLE body,
/// as an error, even with a federated remote leg that never ends. Before, the
/// local leg ended alone and `merge` waited on the remote one: a 200 left open
/// and silent, which a client that does not recycle reads as healthy.
#[tokio::test]
async fn a_failed_replay_page_ends_the_body_even_with_a_remote_leg() {
    let page = crate::events::REPLAY_PAGE_ROWS as u64;
    let spine = Arc::new(FailingPageSpine {
        inner: FakeSpine::new(),
        page_reads: AtomicUsize::new(0),
        fail_on: 2,
    });
    let bus = crate::events::EventBus::new(spine, 1_024).expect("bus");
    let event = |at: u64| Event {
        seq: None,
        v: wire::EVENT_VERSION,
        at,
        kind: "message".to_string(),
        seat: None,
        payload: "{}".to_string(),
    };
    for at in 1..=page + 5 {
        bus.publish(event(at)).await.expect("publish");
    }
    let local = bus
        .subscribe(Some(Seq(0)), EventFilter::all())
        .await
        .expect("the first page reads")
        .map(|event| StreamFrame::Event {
            machine: "workstation".to_string(),
            cursor: event.seq.expect("seq").0,
            event,
        });
    let mut body = event_body(local, Some(tokio_stream::pending::<StreamFrame>()));
    for _ in 0..page {
        body.next().await.expect("page one").expect("a frame");
    }
    bus.publish(event(page + 6)).await.expect("publish live");

    let after = tokio::time::timeout(Duration::from_millis(500), body.next())
        .await
        .expect("the body must end, not hang open and silent");
    let error = after
        .expect("an error item, not a clean end that reads as complete")
        .expect_err("no frame after the failed page");
    assert!(
        error.to_string().contains("reconnect"),
        "the error tells the client what to do: {error}"
    );
    assert!(body.next().await.is_none(), "and then the body is finished");
}

#[tokio::test]
async fn explicit_since_replays_then_stays_live() {
    let spine = Arc::new(FakeSpine::new());
    let services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        spine,
    )
    .await;
    let bus = services.event_bus.clone();
    bus.publish(Event {
        seq: None,
        v: wire::EVENT_VERSION,
        at: 1,
        kind: "message".to_string(),
        seat: None,
        payload: "{}".to_string(),
    })
    .await
    .expect("publish replay");
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let mut response = reqwest::Client::new()
        .get(format!("http://{addr}/v1/events"))
        .query(&[("since", r#"{"workstation":0}"#)])
        .bearer_auth("key")
        .send()
        .await
        .expect("events");
    let _hello = response.chunk().await.expect("hello chunk").expect("hello");
    let replay = response
        .chunk()
        .await
        .expect("replay chunk")
        .expect("replay");
    let replay: StreamFrame = serde_json::from_slice(&replay).expect("replay frame");
    assert_eq!(expect_event(replay).1, 1);

    bus.publish(Event {
        seq: None,
        v: wire::EVENT_VERSION,
        at: 2,
        kind: "future.live".to_string(),
        seat: None,
        payload: "{}".to_string(),
    })
    .await
    .expect("publish live");
    let live = response.chunk().await.expect("live chunk").expect("live");
    let live: StreamFrame = serde_json::from_slice(&live).expect("live frame");
    assert_eq!(expect_event(live).1, 2);

    server.abort();
}

#[tokio::test]
async fn peer_forwarding_makes_one_authenticated_request() {
    #[derive(Clone)]
    struct PeerState {
        calls: Arc<AtomicUsize>,
    }

    async fn peer(
        State(state): State<PeerState>,
        headers: HeaderMap,
        Json(body): Json<serde_json::Value>,
    ) -> Json<Envelope<serde_json::Value>> {
        assert_eq!(
            headers[axum::http::header::AUTHORIZATION],
            "Bearer peer-key"
        );
        state.calls.fetch_add(1, Ordering::SeqCst);
        Json(Envelope::ok("peer test", body))
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let (addr, server) = spawn(
        Router::new()
            .route("/v1/test", post(peer))
            .with_state(PeerState {
                calls: calls.clone(),
            }),
    )
    .await;
    let endpoint = PeerEndpoint {
        base_url: format!("http://{addr}/"),
        bearer_key: "peer-key".to_string(),
    };
    let request = serde_json::json!({"value": 7});
    let response: Envelope<serde_json::Value> =
        post_to_peer(&reqwest::Client::new(), &endpoint, "/v1/test", &request)
            .await
            .expect("forward");
    assert_eq!(response.data.expect("data"), request);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    server.abort();
}

/// u-extension, wave 3 — pi keeps ONE process across `/new` and `/fork` while the
/// extension deliberately assigns a NEW seat id, so the successor is
/// indistinguishable from finding #19's alias and the first `/new` from a healthy
/// seat would have been refused forever.
///
/// Both halves are proven here, because the fix must not weaken #19: a claim that
/// supersedes ITSELF is admitted and dissolves its predecessor with a readable
/// reason, and a claim that names someone ELSE's seat is still refused.
#[tokio::test]
async fn a_native_session_boundary_supersedes_its_own_seat_but_never_another() {
    let registry = Arc::new(FakeRegistry::new());
    let pid = std::process::id();
    let proc_start = 4_242;

    let mut first = SeatDescriptor::new("pij-first", Harness::Omp, "/abs/tree");
    first.proc = Some(ProcIdentity { pid, proc_start });
    registry.put(first).await.expect("first seat");
    let mut stranger = SeatDescriptor::new("pij-stranger", Harness::Omp, "/abs/tree");
    stranger.proc = Some(ProcIdentity {
        pid,
        proc_start: proc_start + 1,
    });
    registry.put(stranger).await.expect("stranger seat");

    let mut services = test_services(
        registry.clone(),
        Arc::new(CountingQueue::default()),
        Arc::new(FakeSpine::new()),
    )
    .await;
    // The daemon CORROBORATES the claim, so the fake process table must know the
    // identity this test claims — otherwise the refusal under test is the
    // liveness check, not the supersession rule.
    services.liveness = Arc::new(FakeLiveness::new().with_proc(ProcIdentity { pid, proc_start }));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/v1/register");

    let claim = serde_json::json!({
        "id": "pij-second",
        "harness": "omp",
        "folder": "/abs/tree",
        "pid": pid,
        "proc_start": proc_start,
        "supersedes": "pij-first",
    });
    let response = client
        .post(&url)
        .bearer_auth("key")
        .json(&claim)
        .send()
        .await
        .expect("supersede");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "a seat must be able to succeed itself across /new"
    );

    let seats = registry
        .list(SeatFilter::default())
        .await
        .expect("roster after supersession");
    let previous = seats
        .iter()
        .find(|seat| seat.id.as_str() == "pij-first")
        .expect("the predecessor is TOMBSTONED, never deleted");
    assert!(previous.tombstoned_at.is_some());
    assert!(
        previous
            .tombstone_reason
            .as_deref()
            .expect("a reason")
            .contains("pij-second"),
        "the post-mortem must name the successor"
    );
    assert!(seats.iter().any(|seat| seat.id.as_str() == "pij-second"));

    // The process switches again. `pij-first`'s retired row still records it,
    // and is not a parent (a second `/resume` in one Codex was refused so).
    let register = |id: &str, supersedes: Option<&str>| {
        client
            .post(&url)
            .bearer_auth("key")
            .json(&serde_json::json!({
                "id": id,
                "harness": "omp",
                "folder": "/abs/tree",
                "pid": pid,
                "proc_start": proc_start,
                "supersedes": supersedes,
            }))
            .send()
    };
    let response = register("pij-third", Some("pij-second"))
        .await
        .expect("second switch");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let response = register("pij-alias", None).await.expect("alias");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(
        response
            .text()
            .await
            .expect("body")
            .contains("a subagent of pij-third"),
        "a claim that supersedes nothing is still the live seat's subagent"
    );

    // A predecessor that does not EXIST is refused by name. Review round 2 found
    // this arm returning `None` — a silent downgrade to a plain registration,
    // which the PM's round-1 commit message claimed to have fixed and had not.
    // The claim was in the receipt; the change was not in the code.
    let ghost = serde_json::json!({
        "id": "pij-ghost-successor",
        "harness": "omp",
        "folder": "/abs/tree",
        "pid": pid,
        "proc_start": proc_start,
        "supersedes": "pij-never-registered",
    });
    let response = client
        .post(&url)
        .bearer_auth("key")
        .json(&ghost)
        .send()
        .await
        .expect("ghost predecessor");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::BAD_REQUEST,
        "an unknown predecessor must be REFUSED, never silently ignored"
    );
    assert!(
        response
            .text()
            .await
            .expect("body")
            .contains("is not in the roster")
    );
    assert!(
        !registry
            .list(SeatFilter::default())
            .await
            .expect("roster")
            .iter()
            .any(|seat| seat.id.as_str() == "pij-ghost-successor"),
        "a refused registration must not write a seat"
    );

    // ...and #19 still holds: naming another seat that does not share this
    // process is refused, which is the case the guard exists for.
    let impostor = serde_json::json!({
        "id": "pij-third",
        "harness": "omp",
        "folder": "/abs/tree",
        "pid": pid,
        "proc_start": proc_start,
        "supersedes": "pij-stranger",
    });
    let response = client
        .post(&url)
        .bearer_auth("key")
        .json(&impostor)
        .send()
        .await
        .expect("impostor");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(
        response
            .text()
            .await
            .expect("body")
            .contains("may only supersede itself")
    );

    server.abort();
}

#[tokio::test]
async fn two_daemons_forward_remote_send_into_destination_queue_and_spine() {
    let b_registry = Arc::new(FakeRegistry::new());
    let mut b_recipient = SeatDescriptor::new("bob", Harness::Omp, "/b");
    b_recipient.proc = Some(ProcIdentity {
        pid: 42,
        proc_start: 20260830000000,
    });
    b_registry
        .put(b_recipient)
        .await
        .expect("register bound destination");
    let b_queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
    let b_spine = Arc::new(FakeSpine::new());
    let b_services = test_services(b_registry, b_queue.clone(), b_spine.clone()).await;
    let (b_addr, b_server) = spawn(router_with_config(
        b_services,
        HttpConfig {
            auth: AuthRing::new(
                "b-local".to_string(),
                [("desktop".to_string(), "pair-key".to_string())],
            )
            .expect("ring"),
            machine_alias: "laptop".to_string(),
        },
    ))
    .await;

    let a_queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
    let a_spine = Arc::new(FakeSpine::new());
    let a_services = test_services(Arc::new(FakeRegistry::new()), a_queue, a_spine.clone()).await;
    let federation = Arc::new(
        FederationService::new(
            "desktop".to_string(),
            [PeerDefinition {
                alias: "laptop".to_string(),
                url: format!("http://{b_addr}"),
                key: "pair-key".to_string(),
            }],
            Arc::clone(&a_services.queue),
            Arc::clone(&a_services.event_bus),
            federation_policy(),
        )
        .expect("federation"),
    );
    let (a_addr, a_server) = spawn(router_with_federation(
        a_services,
        config("a-local", &[]),
        federation.clone(),
    ))
    .await;

    let request = SendRequest {
        fyi: false,
        force: false,
        reason: None,
        from: "bob".into(),
        to: Destination {
            seat: "bob".into(),
            machine: Some("laptop".to_string()),
        },
        body: "across machines".to_string(),
        msg_id: "remote-m-1".to_string(),
        from_machine: None,
        in_reply_to: None,
    };
    let response = reqwest::Client::new()
        .post(format!("http://{a_addr}/v1/send"))
        .bearer_auth("a-local")
        .json(&request)
        .send()
        .await
        .expect("remote admission");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let admitted: Envelope<Receipt> = response.json().await.expect("queued receipt");
    assert_eq!(
        admitted.data.expect("receipt").outcome,
        pij_core::model::DeliveryOutcome::Queued {
            reason: Some("forwarding to laptop (pending)".to_string()),
            next_retry_at: None,
            draft_sha: None,
        },
        "no worker runs until process_one, so the origin answers from its own durable queue"
    );
    let origin_events_before = a_spine
        .tail(None, pij_core::model::Seq(0))
        .await
        .expect("origin admission event");
    assert_eq!(origin_events_before.len(), 1);
    assert!(
        origin_events_before[0]
            .payload
            .contains("\"outcome\":\"queued\"")
    );

    assert_eq!(
        federation.process_one().await.expect("forward"),
        WorkerStep::Forwarded
    );
    let origin_events = a_spine
        .tail(None, pij_core::model::Seq(0))
        .await
        .expect("origin receipt events");
    assert_eq!(origin_events.len(), 2);
    assert!(
        origin_events[1].payload.contains("\"outcome\":\"queued\""),
        "the peer's queued receipt is relayed unchanged"
    );
    assert!(!origin_events[1].payload.contains("injected-to-transport"));

    let kinds = [pij_core::delivery::delivery_kind(&"bob".into())];
    let (_, queued) = b_queue
        .claim(&kinds, "assertion")
        .await
        .expect("destination queue")
        .expect("message landed");
    let message: pij_core::model::Msg =
        serde_json::from_str(&queued.payload).expect("destination payload");
    assert_eq!(message.body, "across machines");
    assert_eq!(message.from_machine.as_deref(), Some("desktop"));

    let events = b_spine
        .tail(None, pij_core::model::Seq(0))
        .await
        .expect("destination spine");
    assert!(events.iter().any(|event| event.kind == "message.pushed"));
    assert!(events.iter().any(|event| event.kind == "delivery.outcome"));
    let pushed = events
        .iter()
        .find(|event| event.kind == "message.pushed")
        .expect("pushed event");
    assert!(pushed.payload.contains("\"from_machine\":\"desktop\""));

    a_server.abort();
    b_server.abort();
}

#[tokio::test]
async fn wrong_peer_key_is_permanent_and_never_hot_loops() {
    let b_services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (b_addr, b_server) = spawn(router_with_config(
        b_services,
        HttpConfig {
            auth: AuthRing::new(
                "b-local".to_string(),
                [("desktop".to_string(), "correct-key".to_string())],
            )
            .expect("ring"),
            machine_alias: "laptop".to_string(),
        },
    ))
    .await;

    let a_queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
    let a_bus =
        Arc::new(crate::events::EventBus::new(Arc::new(FakeSpine::new()), 16).expect("event bus"));
    let federation = FederationService::new(
        "desktop".to_string(),
        [PeerDefinition {
            alias: "laptop".to_string(),
            url: format!("http://{b_addr}"),
            key: "wrong-key".to_string(),
        }],
        a_queue.clone(),
        a_bus,
        federation_policy(),
    )
    .expect("federation");
    federation
        .enqueue_remote(&SendRequest {
            fyi: false,
            force: false,
            reason: None,
            from: "alice".into(),
            to: Destination {
                seat: "bob".into(),
                machine: Some("laptop".to_string()),
            },
            body: "hello".to_string(),
            msg_id: "auth-m-1".to_string(),
            from_machine: None,
            in_reply_to: None,
        })
        .await
        .expect("enqueue");
    assert_eq!(
        federation.process_one().await.expect("worker"),
        WorkerStep::Refused
    );
    assert!(a_queue.retried().is_empty(), "auth is not retryable");
    let acked = a_queue.acked();
    let [(_, Outcome::Failed { reason })] = acked.as_slice() else {
        panic!("one terminal refusal expected");
    };
    assert!(reason.contains("missing or wrong bearer token"));

    b_server.abort();
}

#[tokio::test]
async fn peer_key_removal_takes_effect_when_router_restarts() {
    let client = reqwest::Client::new();
    let first_services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (first_addr, first_server) = spawn(router_with_config(
        first_services,
        config("local", &[("laptop", "revoked-key")]),
    ))
    .await;
    assert_eq!(
        client
            .get(format!("http://{first_addr}/v1/seats?scope=local"))
            .bearer_auth("revoked-key")
            .send()
            .await
            .expect("accepted before restart")
            .status(),
        reqwest::StatusCode::OK
    );
    first_server.abort();

    let restarted_services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (restarted_addr, restarted_server) =
        spawn(router_with_config(restarted_services, config("local", &[]))).await;
    assert_eq!(
        client
            .get(format!("http://{restarted_addr}/v1/seats?scope=local"))
            .bearer_auth("revoked-key")
            .send()
            .await
            .expect("refused after restart")
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    restarted_server.abort();
}

/// Review round 2 — the memorable allocator has BEHAVIOURAL coverage at the
/// surface it changed, not only a clap-parse test.
///
/// The candidate order is deterministic per seed, so occupancy is the only reason
/// to advance: pre-register the first candidate and the allocator must return the
/// second. A mutation that returns the first candidate unconditionally fails here.
#[tokio::test]
async fn the_memorable_allocator_advances_past_an_occupied_name() {
    let registry = Arc::new(FakeRegistry::new());
    let seed = "s-review-round-2";
    let mut candidates = pij_core::names::memorable_pij_id_candidates(seed);
    let first = candidates.next().expect("a first candidate");
    let second = candidates.next().expect("a second candidate");
    assert_ne!(first, second);

    assert_eq!(
        super::allocate_memorable_id(registry.as_ref(), seed)
            .await
            .expect("allocation"),
        Some(first.clone()),
        "an empty roster yields the first candidate"
    );

    registry
        .put(SeatDescriptor::new(
            first.clone(),
            Harness::Omp,
            "/abs/tree",
        ))
        .await
        .expect("occupy the first candidate");

    assert_eq!(
        super::allocate_memorable_id(registry.as_ref(), seed)
            .await
            .expect("allocation"),
        Some(second),
        "an occupied name must ADVANCE, not collide and not refuse"
    );

    // ...and the shape a human reads is the memorable one, not hex.
    assert!(
        first.as_str().starts_with("pij-"),
        "allocated ids keep the product's name shape: {first}"
    );
}

async fn spawn_at(addr: SocketAddr, router: Router) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind fixed address");
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve fixed address");
    })
}

fn peer_definition(alias: &str, addr: SocketAddr) -> PeerDefinition {
    PeerDefinition {
        alias: alias.to_string(),
        url: format!("http://{addr}"),
        key: "pair-key".to_string(),
    }
}

#[tokio::test]
async fn roster_loop_survives_one_peer_error_and_processes_the_next_poll() {
    let reservation = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("reserve peer address");
    let b_addr = reservation.local_addr().expect("peer address");
    drop(reservation);

    let a_registry = Arc::new(FakeRegistry::new());
    a_registry
        .put(SeatDescriptor::new("alice", Harness::Omp, "/desktop"))
        .await
        .expect("local alice");
    let a_services = test_services(
        a_registry,
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let federation = Arc::new(
        FederationService::new(
            "desktop".to_string(),
            [peer_definition("laptop", b_addr)],
            Arc::clone(&a_services.queue),
            Arc::clone(&a_services.event_bus),
            federation_policy(),
        )
        .expect("federation"),
    );
    let worker = Arc::clone(&federation).start();
    let (a_addr, a_server) = spawn(router_with_federation(
        a_services,
        HttpConfig {
            auth: AuthRing::new(
                "a-local".to_string(),
                [("laptop".to_string(), "pair-key".to_string())],
            )
            .expect("ring"),
            machine_alias: "desktop".to_string(),
        },
        federation,
    ))
    .await;

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let response = reqwest::Client::new()
                .get(format!("http://{a_addr}/v1/seats"))
                .bearer_auth("a-local")
                .send()
                .await
                .expect("degraded roster response");
            let roster: Envelope<FederatedRoster> = response.json().await.expect("roster");
            let roster = roster.data.expect("roster data");
            if roster
                .unavailable
                .iter()
                .any(|peer| peer.machine == "laptop" && peer.reason.contains("failed"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first failed poll becomes typed degraded state");

    let b_registry = Arc::new(FakeRegistry::new());
    b_registry
        .put(SeatDescriptor::new("alice", Harness::Claude, "/laptop"))
        .await
        .expect("remote alice");
    let b_services = test_services(
        b_registry,
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let b_server = spawn_at(
        b_addr,
        router_with_config(
            b_services,
            HttpConfig {
                auth: AuthRing::new(
                    "b-local".to_string(),
                    [("desktop".to_string(), "pair-key".to_string())],
                )
                .expect("ring"),
                machine_alias: "laptop".to_string(),
            },
        ),
    )
    .await;

    let roster = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let response = reqwest::Client::new()
                .get(format!("http://{a_addr}/v1/seats"))
                .bearer_auth("a-local")
                .send()
                .await
                .expect("federated roster response");
            let roster: Envelope<FederatedRoster> = response.json().await.expect("roster");
            let roster = roster.data.expect("roster data");
            if roster.unavailable.is_empty() && roster.seats.len() == 2 {
                break roster;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the NEXT poll must succeed after one transient error");
    assert_eq!(
        roster
            .seats
            .iter()
            .map(|seat| (seat.id.as_str(), seat.machine.as_deref()))
            .collect::<Vec<_>>(),
        [("alice", Some("desktop")), ("alice", Some("laptop")),]
    );

    let source_only = reqwest::Client::new()
        .get(format!("http://{a_addr}/v1/seats?scope=local"))
        .bearer_auth("pair-key")
        .send()
        .await
        .expect("source-only roster");
    let source_only: Envelope<FederatedRoster> = source_only
        .json()
        .await
        .expect("source-only roster envelope");
    let source_only = source_only.data.expect("source-only data");
    assert_eq!(
        source_only.seats.len(),
        1,
        "source reads never reflect peer views"
    );
    assert_eq!(source_only.seats[0].machine.as_deref(), Some("desktop"));

    b_server.abort();
    let _ = b_server.await;
    let stale = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let response = reqwest::Client::new()
                .get(format!("http://{a_addr}/v1/seats"))
                .bearer_auth("a-local")
                .send()
                .await
                .expect("stale roster response");
            let roster: Envelope<FederatedRoster> = response.json().await.expect("roster");
            let roster = roster.data.expect("roster data");
            if !roster.unavailable.is_empty() {
                break roster;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("peer drop becomes typed unavailable state");
    assert_eq!(
        stale.seats.len(),
        2,
        "last successful remote roster is retained"
    );
    assert_eq!(stale.unavailable[0].machine, "laptop");

    worker.shutdown().await.expect("worker shutdown");
    a_server.abort();
}

#[tokio::test]
async fn event_loop_survives_one_stream_error_and_processes_the_next_frame() {
    #[derive(Clone)]
    struct FlakyPeer {
        calls: Arc<AtomicUsize>,
        queries: Arc<Mutex<Vec<Option<String>>>>,
    }

    #[derive(Deserialize)]
    struct FlakyQuery {
        since: Option<String>,
    }

    async fn finite_stream(
        State(state): State<FlakyPeer>,
        Query(query): Query<FlakyQuery>,
        headers: HeaderMap,
    ) -> Response {
        assert_eq!(
            headers[axum::http::header::AUTHORIZATION],
            "Bearer pair-key"
        );
        let call = state.calls.fetch_add(1, Ordering::SeqCst);
        state.queries.lock().expect("query mutex").push(query.since);
        let cursor = u64::try_from(call).unwrap_or(u64::MAX).saturating_add(1);
        let frame = StreamFrame::Event {
            machine: "laptop".to_string(),
            cursor,
            event: Event {
                seq: None,
                v: wire::EVENT_VERSION,
                at: cursor,
                kind: format!("future.{cursor}"),
                seat: None,
                payload: cursor.to_string(),
            },
        };
        let body = format!(
            "{}{}\n",
            wire::encode_hello("flaky-peer").expect("hello"),
            serde_json::to_string(&frame).expect("frame")
        );
        (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
            body,
        )
            .into_response()
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let queries = Arc::new(Mutex::new(Vec::new()));
    let (b_addr, b_server) = spawn(
        Router::new()
            .route("/v1/events", get(finite_stream))
            .with_state(FlakyPeer {
                calls: Arc::clone(&calls),
                queries: Arc::clone(&queries),
            }),
    )
    .await;

    let a_services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let federation = Arc::new(
        FederationService::new(
            "desktop".to_string(),
            [peer_definition("laptop", b_addr)],
            Arc::clone(&a_services.queue),
            Arc::clone(&a_services.event_bus),
            federation_policy(),
        )
        .expect("federation"),
    );
    let (a_addr, a_server) = spawn(router_with_federation(
        a_services.clone(),
        HttpConfig {
            auth: AuthRing::new(
                "a-local".to_string(),
                [("laptop".to_string(), "pair-key".to_string())],
            )
            .expect("ring"),
            machine_alias: "desktop".to_string(),
        },
        Arc::clone(&federation),
    ))
    .await;
    let endpoint = PeerEndpoint {
        base_url: format!("http://{a_addr}"),
        bearer_key: "a-local".to_string(),
    };
    // Attach BEFORE starting the worker so the bounded live view cannot race
    // past either witness frame. It reads peer state, so it asks (F284).
    let mut stream = stream_from_peer(
        &reqwest::Client::new(),
        &endpoint,
        "/v1/events",
        &[("peer_state", "true".to_string())],
    )
    .await
    .expect("open federated view");
    let worker = Arc::clone(&federation).start();

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if matches!(
                stream.next_frame().await.expect("first frame"),
                Some(StreamFrame::Event {
                    machine,
                    cursor: 1,
                    event,
                }) if machine == "laptop" && event.kind == "future.1"
            ) {
                break;
            }
        }
    })
    .await
    .expect("A follows B's first event");

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if matches!(
                stream.next_frame().await.expect("down frame"),
                Some(StreamFrame::PeerState {
                    machine,
                    state: PeerStreamState::Unavailable,
                    retry_in_ms: Some(_),
                    ..
                }) if machine == "laptop"
            ) {
                break;
            }
        }
    })
    .await
    .expect("the finite first stream's drop is visible in band");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                stream.next_frame().await.expect("reconnect frame"),
                Some(StreamFrame::Event {
                    machine,
                    cursor: 2,
                    event,
                }) if machine == "laptop" && event.kind == "future.2"
            ) {
                break;
            }
        }
    })
    .await
    .expect("NEXT frame is processed after the transient stream failure");

    {
        let queries = queries.lock().expect("query mutex");
        assert_eq!(queries.first(), Some(&None), "first attach is live-only");
        let resumed: BTreeMap<String, u64> = serde_json::from_str(
            queries
                .get(1)
                .and_then(Option::as_deref)
                .expect("reconnect carries a cursor map"),
        )
        .expect("cursor map");
        assert_eq!(resumed, BTreeMap::from([("laptop".to_string(), 1)]));
    }
    assert!(calls.load(Ordering::SeqCst) >= 2);
    assert_eq!(
        a_services
            .spine
            .tail(None, pij_core::model::Seq(0))
            .await
            .expect("local spine")
            .len(),
        0,
        "remote events are a view and are never appended to the local spine"
    );

    let source_query = [
        ("scope", "local".to_string()),
        ("since", r#"{"laptop":0}"#.to_string()),
    ];
    let mut source_only = stream_from_peer(
        &reqwest::Client::new(),
        &endpoint,
        "/v1/events",
        &source_query,
    )
    .await
    .expect("source-only stream");
    a_services
        .event_bus
        .publish(Event {
            seq: None,
            v: wire::EVENT_VERSION,
            at: 3,
            kind: "future.local".to_string(),
            seat: None,
            payload: "local".to_string(),
        })
        .await
        .expect("local event");
    assert!(matches!(
        source_only.next_frame().await.expect("source frame"),
        Some(StreamFrame::Event {
            machine,
            cursor: 1,
            event,
        }) if machine == "desktop" && event.kind == "future.local"
    ));

    worker.shutdown().await.expect("worker shutdown");
    a_server.abort();
    b_server.abort();
}

/// Review F11 — the RESUME-LIVE RECOVERY, driven through the shipped worker.
///
/// The refusal only matters because of what the worker does next. Without this
/// the refusal is a named retry-forever: the worker would ask again with the same
/// impossible cursor and the peer would refuse again, indefinitely.
///
/// The peer refuses the first attempt with `ErrorKind::CursorReset`, exactly as
/// the shipped `/v1/events` does, then serves a live frame. The worker must
/// publish Reset and come back WITHOUT the stale cursor.
#[tokio::test]
async fn the_event_loop_resumes_live_after_a_peer_refuses_an_impossible_cursor() {
    #[derive(Clone)]
    struct ResettingPeer {
        calls: Arc<AtomicUsize>,
        queries: Arc<Mutex<Vec<Option<String>>>>,
    }

    #[derive(Deserialize)]
    struct ResetQuery {
        since: Option<String>,
    }

    async fn reset_then_serve(
        State(state): State<ResettingPeer>,
        Query(query): Query<ResetQuery>,
    ) -> Response {
        let call = state.calls.fetch_add(1, Ordering::SeqCst);
        state
            .queries
            .lock()
            .expect("query mutex")
            .push(query.since.clone());
        if call == 1 {
            // Second attempt: the peer's history was reset since the first frame,
            // so the cursor the worker now holds is impossible. Refuse BY KIND, as
            // the shipped route does.
            //
            // It must be the SECOND call: the worker only has a cursor to be
            // refused after it has buffered a frame, and a refusal on the very
            // first attempt is indistinguishable from resuming live by accident —
            // which is how the first version of this test passed its own mutation.
            return envelope(
                StatusCode::CONFLICT,
                &Envelope::<()>::refused(
                    "pij events",
                    ErrorKind::CursorReset,
                    "requested cursor 57 is beyond this spine's newest 0",
                ),
            );
        }
        let cursor = if call == 0 { 5 } else { 1 };
        let frame = StreamFrame::Event {
            machine: "laptop".to_string(),
            cursor,
            event: Event {
                seq: None,
                v: wire::EVENT_VERSION,
                at: cursor,
                kind: "after.reset".to_string(),
                seat: None,
                payload: cursor.to_string(),
            },
        };
        let body = format!(
            "{}{}\n",
            wire::encode_hello("reset-peer").expect("hello"),
            serde_json::to_string(&frame).expect("frame")
        );
        (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
            body,
        )
            .into_response()
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let queries = Arc::new(Mutex::new(Vec::new()));
    let (b_addr, b_server) = spawn(
        Router::new()
            .route("/v1/events", get(reset_then_serve))
            .with_state(ResettingPeer {
                calls: Arc::clone(&calls),
                queries: Arc::clone(&queries),
            }),
    )
    .await;

    let a_services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let federation = Arc::new(
        FederationService::new(
            "desktop".to_string(),
            [peer_definition("laptop", b_addr)],
            Arc::clone(&a_services.queue),
            Arc::clone(&a_services.event_bus),
            federation_policy(),
        )
        .expect("federation"),
    );
    let worker = Arc::clone(&federation).start();

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if calls.load(Ordering::SeqCst) >= 3 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the worker must RECONNECT after a refusal, not retry it for ever");

    let asked = queries.lock().expect("query mutex").clone();
    assert!(
        asked.len() >= 3,
        "expected serve, refusal, and a resumed retry, saw {asked:?}"
    );
    assert!(
        asked[1].is_some(),
        "the second attempt must carry the cursor the first frame established, or \
         this test proves nothing about resuming. Saw {:?}",
        asked[1]
    );
    assert!(
        asked[2].is_none(),
        "after a refusal the worker must resume LIVE — asking again with the \
         refused cursor is the retry-forever the refusal exists to end. Saw {:?}",
        asked[2]
    );

    worker.shutdown().await.expect("shutdown");
    b_server.abort();
}

/// Review round 4 — a re-raised refusal carries the peer's OWN numbers.
///
/// The client used to rebuild `CursorBeyondSpine` with fabricated zeroes, so an
/// operator read "requested cursor 0 is beyond this spine's newest 0": the right
/// diagnosis carrying evidence nobody measured. Parsing them back out of the
/// message was the alternative, and this project had just finished removing the
/// last place that branched on wording.
///
/// Mutation witness: drop the `data` field from the refusal, or restore the
/// hardcoded zeroes in the client, and this fails.
#[tokio::test]
async fn a_reraised_cursor_refusal_carries_the_peers_own_numbers() {
    async fn refuse(State(()): State<()>) -> Response {
        let mut refusal = Envelope::<CursorResetDetail>::refused(
            "pij events",
            ErrorKind::CursorReset,
            "requested cursor 57 is beyond this spine's newest 4",
        );
        refusal.data = Some(CursorResetDetail {
            requested: 57,
            newest: 4,
        });
        envelope(StatusCode::CONFLICT, &refusal)
    }

    let (addr, server) = spawn(
        Router::new()
            .route("/v1/events", get(refuse))
            .with_state(()),
    )
    .await;
    let endpoint = PeerEndpoint {
        base_url: format!("http://{addr}"),
        bearer_key: "key".to_string(),
    };

    let attempt = stream_from_peer(&reqwest::Client::new(), &endpoint, "/v1/events", &[]).await;
    let Err(error) = attempt else {
        panic!("the peer refused, so opening the stream must fail");
    };

    match error {
        pij_core::error::PijError::CursorBeyondSpine { requested, newest } => {
            assert_eq!(
                (requested, newest),
                (57, 4),
                "the operator must see the numbers the PEER measured, not zeroes we invented"
            );
        }
        other => panic!("expected a typed cursor refusal, got {other}"),
    }

    server.abort();
}

// ---------------------------------------------------------------------------
// `state <id>` readback (plan 114, u-readback)
// ---------------------------------------------------------------------------
//
// Shape derived from the TS surface, not from the packet:
//   `.pi/extensions/pij/core/cli.ts:3615` — the `case "state"` handler,
//   `:3630-3684` — the `--json` object every caller parses today,
//   `:3713` — the human line, headlined "liveness + working/idle" (`cli.ts:354`).
//
// Deliberately NOT mirrored field-for-field. TS emits `lifecycle`, `bindHealth`,
// `degraded`, `daemonTickStale` and `watchdog`; rs models none of them. Emitting
// them as `null` would answer a question rs never asked — the caller could not
// tell "this seat has no watchdog" from "this store has no such concept", which
// is exactly the collapse that makes a read surface lie. So rs names what it
// cannot honour in `unsupported[]` instead, which is ac-1144's refuse-by-name
// rule applied to a READ.

/// The seat every readback test reads back.
fn readback_seat() -> SeatDescriptor {
    let mut seat = SeatDescriptor::new("pij-b", Harness::Claude, "/abs/tree");
    seat.pane = Some("%7".to_string());
    seat.proc = Some(ProcIdentity {
        pid: 4242,
        proc_start: 99,
    });
    seat.state = pij_core::model::SystemState::Working;
    seat.model = Some("claude-opus-5".to_string());
    seat.parent = Some("pij-parent".into());
    seat.harness_session = Some("claude-native-7".to_string());
    seat
}

/// RED WITNESS for u-readback: a `state <id>` round-trip through rs.
///
/// Impossible before this unit — `/v1/state` is not a route, so the request dies
/// in axum's fallback with a bare 404 and no envelope. That is the whole point of
/// the unit, and it is a chronological red: it fails on the tree as merged, for
/// the reason the plan says it fails (rs cannot read a card back), not because
/// something did not compile.
#[tokio::test]
async fn state_reads_one_seat_back_by_id() {
    let registry = Arc::new(FakeRegistry::new().with_seat(readback_seat()));
    let mut services = test_services(
        registry,
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.liveness = Arc::new(FakeLiveness::new().with_proc(ProcIdentity {
        pid: 4242,
        proc_start: 99,
    }));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    // POST with the shim's own body shape. RULED (PM, S1): the route table's
    // `state` row is POST, because wave 1's generic call path sends `{ argv }`
    // ONLY on the POST branch — a GET row reaches rs as a bare
    // `fetch(url, { headers })` (adapters/generation-router.ts:199-207) and the
    // `<id>`, this verb's only argument, never crosses the seam.
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/state"))
        .bearer_auth("key")
        .json(&serde_json::json!({ "argv": ["state", "pij-b"] }))
        .send()
        .await
        .expect("state request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Envelope<serde_json::Value> = response.json().await.expect("state envelope");
    let card = body.data.expect("state data");

    assert_eq!(card["id"], "pij-b");
    assert_eq!(card["state"], "working");
    assert_eq!(card["cwd"], "/abs/tree");
    assert_eq!(card["harness"], "claude");
    assert_eq!(card["pid"], 4242);
    assert_eq!(card["parent"], "pij-parent");
    assert_eq!(card["boundModel"], "claude-opus-5");
    assert_eq!(card["liveness"], "active");
    assert_eq!(card["session"], "claude-native-7");
    assert_eq!(card["generation"], "rs");

    server.abort();
}

/// THE BINDING RULE, pinned: a genuine refusal must never wear route-absence's
/// clothes.
///
/// Wave 1's shim reads `404/405 with an undecodable body` as "rs does not
/// implement this verb" and falls back to legacy
/// (`.pi/extensions/pij/core/generation-routing.ts:353-363`). So if this route
/// answered an unknown seat with a bare 404, the caller would not be told the
/// seat is absent — it would be silently served from the OTHER store, which is
/// the split-brain the plan exists to prevent, arriving through the error path.
///
/// This test therefore asserts what the SHIM asserts, in the shim's own terms:
/// the status is a 404 AND the body decodes as a pij envelope. Asserting only
/// "status is 404" would pass just as happily with an empty body, which is
/// exactly the failure.
#[tokio::test]
async fn state_refusal_is_not_classifiable_as_route_absence() {
    let services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/state"))
        .bearer_auth("key")
        .json(&serde_json::json!({ "argv": ["state", "pij-absent"] }))
        .send()
        .await
        .expect("state request");
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

    let body = response.text().await.expect("body");
    assert!(
        !body.trim().is_empty(),
        "an empty-bodied 404 is what the shim reads as route-absence"
    );
    let decoded: Envelope<serde_json::Value> =
        serde_json::from_str(&body).expect("refusal must decode as a pij envelope");
    assert!(!decoded.ok);
    assert_eq!(decoded.error, Some(ErrorKind::NotFound));
    assert_eq!(decoded.command, "pij state");
    assert!(decoded.data.is_none());

    server.abort();
}

/// A body naming no seat is refused BY NAME, not answered with a guess.
///
/// The tempting alternative — defaulting to some ambient or first seat — would
/// answer a question nobody asked and look like a success.
#[tokio::test]
async fn state_without_a_seat_refuses_by_name() {
    let services = test_services(
        Arc::new(FakeRegistry::new().with_seat(readback_seat())),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/state"))
        .bearer_auth("key")
        .json(&serde_json::json!({ "argv": ["state", "--json"] }))
        .send()
        .await
        .expect("state request");
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let decoded: Envelope<serde_json::Value> = response.json().await.expect("refusal envelope");
    assert!(!decoded.ok);
    assert_eq!(decoded.error, Some(ErrorKind::Refused));

    server.abort();
}

/// A RECYCLED pid must not read as a live seat — and must not read as `dead`
/// either.
///
/// The pid is alive; it just belongs to a different process now. `active` is the
/// original bug; `dead` is the nearest existing TS word for a claim rs does not
/// make. rs emits a fifth word instead, and this pins that it does.
#[tokio::test]
async fn state_reports_a_recycled_pid_as_neither_active_nor_dead() {
    let mut services = test_services(
        Arc::new(FakeRegistry::new().with_seat(readback_seat())),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    // Same pid, DIFFERENT start time: the OS reused 4242.
    services.liveness = Arc::new(FakeLiveness::new().with_recycled(4242, 12_345));
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/state"))
        .bearer_auth("key")
        .json(&serde_json::json!({ "id": "pij-b" }))
        .send()
        .await
        .expect("state request");
    let body: Envelope<serde_json::Value> = response.json().await.expect("state envelope");
    let card = body.data.expect("state data");
    assert_eq!(card["liveness"], "recycled");
    // The recorded half of the identity is on the card, so a reader can see WHY.
    assert_eq!(card["procStart"], 99);

    server.abort();
}

/// A seat that never had a process is `unbound`, not `dead`.
#[tokio::test]
async fn state_reports_a_seat_with_no_process_as_unbound() {
    let mut seat = readback_seat();
    seat.proc = None;
    let services = test_services(
        Arc::new(FakeRegistry::new().with_seat(seat)),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/state"))
        .bearer_auth("key")
        .json(&serde_json::json!({ "id": "pij-b" }))
        .send()
        .await
        .expect("state request");
    let body: Envelope<serde_json::Value> = response.json().await.expect("state envelope");
    let card = body.data.expect("state data");
    assert_eq!(card["liveness"], "unbound");
    assert!(card["pid"].is_null());

    server.abort();
}

async fn state_card_with_source(
    seat: SeatDescriptor,
    source: Arc<pij_testkit::fakes::FakeSessionStatus>,
) -> serde_json::Value {
    let mut services = test_services(
        Arc::new(FakeRegistry::new().with_seat(seat)),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    services.session_status = source;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/state"))
        .bearer_auth("key")
        .json(&serde_json::json!({ "id": "pij-b" }))
        .send()
        .await
        .expect("state request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body: Envelope<serde_json::Value> = response.json().await.expect("state envelope");
    server.abort();
    body.data.expect("state data")
}

/// Plan 157: the card carries the bound session's facts, and the daemon derives
/// cache state on its own clock. An unknown fact stays unknown on the wire.
#[tokio::test]
async fn state_reads_the_bound_sessions_facts_and_derives_cache_state() {
    use pij_core::session_status::{CacheTtl, Fact, SeatStatus, SessionStatusReply};
    let status = SeatStatus {
        model: Fact::native("claude-opus-5".to_string()),
        context_used_tokens: Fact::derived(142_000),
        // Epoch ms 1 with a 5-minute TTL has long expired at any real clock.
        last_call_at_ms: Fact::native(1),
        cache_ttl: Fact::derived(CacheTtl::FIVE_MINUTES),
        ..SeatStatus::unknown()
    };
    let source = Arc::new(
        pij_testkit::fakes::FakeSessionStatus::new()
            .with_reply("claude-native-7", SessionStatusReply::Status(status)),
    );
    let card = state_card_with_source(readback_seat(), source.clone()).await;

    assert_eq!(source.calls(), ["status:pij-b:claude:claude-native-7"]);
    let block = &card["sessionStatus"];
    assert_eq!(block["outcome"], "known");
    assert_eq!(
        block["status"]["contextUsedTokens"],
        serde_json::json!({"value": 142_000, "basis": "derived"})
    );
    assert_eq!(
        block["status"]["contextWindowTokens"],
        serde_json::json!({"basis": "unknown"})
    );
    assert_eq!(block["cacheState"]["basis"], "derived");
    assert_eq!(block["cacheState"]["value"]["state"], "cold");
    assert!(
        block["cacheState"]["value"]["expiredForMs"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(block["elapsedMs"].is_u64());
    // Busy/idle stays the daemon's own observation.
    assert_eq!(card["state"], "working");
}

/// A failing source fills the block and leaves the rest of the card intact.
#[tokio::test]
async fn state_survives_a_session_status_source_failure() {
    let source = Arc::new(
        pij_testkit::fakes::FakeSessionStatus::new()
            .with_failure("claude-native-7", "transcript unreadable"),
    );
    let card = state_card_with_source(readback_seat(), source).await;

    assert_eq!(card["sessionStatus"]["outcome"], "failed");
    assert!(
        card["sessionStatus"]["error"]
            .as_str()
            .unwrap()
            .contains("transcript unreadable")
    );
    assert_eq!(card["id"], "pij-b");
    assert_eq!(card["state"], "working");
}

/// A seat with no harness session is `unbound`, and the source is never asked.
#[tokio::test]
async fn state_does_not_read_a_session_for_a_seat_with_none_bound() {
    let mut seat = readback_seat();
    seat.harness_session = None;
    let source = Arc::new(pij_testkit::fakes::FakeSessionStatus::new());
    let card = state_card_with_source(seat, source.clone()).await;

    assert_eq!(
        card["sessionStatus"],
        serde_json::json!({"outcome": "unbound"})
    );
    assert!(source.calls().is_empty());
}

/// A field rs cannot answer is NAMED, never nulled.
///
/// The discriminating arm is the second assertion, and it is the whole point: a
/// card carrying `"bindHealth": null` would satisfy any test that merely looked
/// for the key, while telling a caller "we looked and this seat has none" —
/// which rs never looked for and cannot say. Absent-from-the-card AND
/// present-in-`unsupported` is the only shape that separates the two states.
#[tokio::test]
async fn state_names_what_it_cannot_answer_instead_of_nulling_it() {
    let services = test_services(
        Arc::new(FakeRegistry::new().with_seat(readback_seat())),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/state"))
        .bearer_auth("key")
        .json(&serde_json::json!({ "id": "pij-b" }))
        .send()
        .await
        .expect("state request");
    let body: Envelope<serde_json::Value> = response.json().await.expect("state envelope");
    let card = body.data.expect("state data");

    let named: Vec<&str> = card["unsupported"]
        .as_array()
        .expect("unsupported list")
        .iter()
        .map(|entry| entry["field"].as_str().expect("field name"))
        .collect();

    for field in [
        "lifecycle",
        "activity",
        "ageMs",
        "liveness:stale",
        "bindHealth",
        "degraded",
        "watchdog",
        "terminal",
        "failureReason",
    ] {
        assert!(
            named.contains(&field),
            "{field} must be named as unsupported"
        );
        assert!(
            card.get(field).is_none(),
            "{field} must be ABSENT from the card — emitting it as null answers a question rs never asked"
        );
    }

    // Every named gap carries a reason; a bare list of names is not an answer.
    for entry in card["unsupported"].as_array().expect("unsupported list") {
        assert!(
            !entry["why"].as_str().expect("why").trim().is_empty(),
            "an unsupported field with no reason is a gap nobody can act on"
        );
    }

    server.abort();
}

/// The shim forwards `process.argv.slice(2)` verbatim, so the leading token is
/// the verb and flags ride along. The seat is the first token that is neither.
#[test]
fn state_request_takes_the_seat_from_shim_argv_and_prefers_an_explicit_id() {
    let from_argv = StateRequest {
        id: None,
        argv: Some(vec![
            "state".to_string(),
            "--json".to_string(),
            "pij-b".to_string(),
        ]),
    };
    assert_eq!(from_argv.seat(), Some(SeatId::from("pij-b")));

    let explicit = StateRequest {
        id: Some(SeatId::from("pij-native")),
        argv: Some(vec!["state".to_string(), "pij-shim".to_string()]),
    };
    assert_eq!(explicit.seat(), Some(SeatId::from("pij-native")));

    assert_eq!(StateRequest::default().seat(), None);
    assert_eq!(
        StateRequest {
            id: None,
            argv: Some(vec!["state".to_string(), "--json".to_string()]),
        }
        .seat(),
        None
    );
}

/// An additive body field must not 400 the fleet.
///
/// The seam unit in flight adds a `caller` block to every routed body. A handler
/// with `deny_unknown_fields` would turn that additive change into a fleet-wide
/// refusal on a verb that was working — so the tolerance is pinned here rather
/// than left to serde's default staying put.
#[tokio::test]
async fn state_tolerates_a_body_field_it_does_not_know() {
    let services = test_services(
        Arc::new(FakeRegistry::new().with_seat(readback_seat())),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;

    let response = reqwest::Client::new()
        .post(format!("http://{addr}/v1/state"))
        .bearer_auth("key")
        .json(&serde_json::json!({
            "argv": ["state", "pij-b"],
            "caller": { "PIJ_SESSION_ID": "pij-caller", "pid": 11, "procStart": 22 }
        }))
        .send()
        .await
        .expect("state request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);

    server.abort();
}

// --- Plan 157 phase 2: the cold-wake guard -------------------------------

const COLD_SESSION: &str = "claude-cold-session";

fn cold_seat(state: pij_core::model::SystemState) -> SeatDescriptor {
    // Unbound, so a send that passes the guard queues (pre-bind) and never
    // touches a transport.
    let mut seat = SeatDescriptor::new("pij-cold", Harness::Claude, "/abs/tree");
    seat.harness_session = Some(COLD_SESSION.to_string());
    seat.state = state;
    seat
}

/// 720k tokens on Opus 5.5, last called two hours ago.
fn cold_status() -> pij_core::session_status::SessionStatusReply {
    use pij_core::session_status::{Fact, SeatStatus, SessionStatusReply};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    SessionStatusReply::Status(SeatStatus {
        model: Fact::native("claude-opus-5-5".to_string()),
        context_used_tokens: Fact::derived(720_000),
        last_call_at_ms: Fact::native(now - 2 * 60 * 60 * 1_000),
        ..SeatStatus::unknown()
    })
}

async fn cold_daemon(
    state: pij_core::model::SystemState,
    source: pij_testkit::fakes::FakeSessionStatus,
) -> (
    SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<FakeQueue>,
    Arc<FakeSpine>,
) {
    let (addr, server, queue, spine, _) = cold_daemon_with_store(state, source).await;
    (addr, server, queue, spine)
}

/// [`cold_daemon`], plus the governance store its guard reads prime
/// designations from.
async fn cold_daemon_with_store(
    state: pij_core::model::SystemState,
    source: pij_testkit::fakes::FakeSessionStatus,
) -> (
    SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<FakeQueue>,
    Arc<FakeSpine>,
    pij_store::SqliteOrchestration,
) {
    let queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
    let spine = Arc::new(FakeSpine::new());
    let mut services = test_services(
        Arc::new(
            FakeRegistry::new()
                .with_seat(cold_seat(state))
                .with_seat(SeatDescriptor::new("pij-sender", Harness::Omp, "/abs/tree")),
        ),
        queue.clone(),
        spine.clone(),
    )
    .await;
    services.session_status = Arc::new(source);
    let store = services.directory.store().clone();
    let (addr, server) = spawn(router_with_config(
        services,
        config("key", &[("laptop", COLD_PEER_KEY)]),
    ))
    .await;
    (addr, server, queue, spine, store)
}

/// The key the cold daemon's paired `laptop` presents.
const COLD_PEER_KEY: &str = "laptop-pair-key";

async fn post_json(
    addr: SocketAddr,
    path: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    post_json_as(addr, path, body, "key").await
}

async fn post_json_as(
    addr: SocketAddr,
    path: &str,
    body: serde_json::Value,
    key: &str,
) -> (u16, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}{path}"))
        .bearer_auth(key)
        .json(&body)
        .send()
        .await
        .expect("request");
    (
        response.status().as_u16(),
        response.json().await.expect("envelope"),
    )
}

fn cold_send(msg_id: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut body = serde_json::json!({
        "from": "pij-sender", "to": {"seat": "pij-cold"}, "body": "wake up", "msg_id": msg_id,
    });
    for (key, value) in extra.as_object().expect("object") {
        body[key] = value.clone();
    }
    body
}

/// A send to a large seat idle past the cache TTL is refused with its price,
/// and nothing is queued or delivered.
#[tokio::test]
async fn a_send_to_a_cold_seat_is_refused_with_its_price() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, queue, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, reply) =
        post_json(addr, "/v1/send", cold_send("m-cold", serde_json::json!({}))).await;
    assert_eq!(status, 400, "{reply}");
    assert_eq!(reply["ok"], false);
    let message = reply["meta"].as_str().unwrap_or_default();
    assert!(
        message.starts_with(
            "E-RS-COLD-WAKE: ❄ pij-cold is cold (720k, idle 2h, cache 1h table@v1). Options:"
        ) && message.contains("~$6.45")
            && message.contains("--fyi")
            && message.contains("--force --reason"),
        "{reply}"
    );
    assert_eq!(queue.live_len(), 0, "a refusal sends nothing");
    server.abort();
}

/// `--force` needs a reason; a forced cold wake is delivered and audited.
#[tokio::test]
async fn a_forced_cold_wake_needs_a_reason_and_is_audited() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, queue, spine) =
        cold_daemon(pij_core::model::SystemState::Idle, source).await;
    for reason in [serde_json::Value::Null, serde_json::json!("   ")] {
        let (status, reply) = post_json(
            addr,
            "/v1/send",
            cold_send(
                "m-force",
                serde_json::json!({"force": true, "reason": reason}),
            ),
        )
        .await;
        assert_eq!(status, 400, "{reply}");
        assert!(
            reply["meta"]
                .as_str()
                .unwrap_or_default()
                .contains("--reason"),
            "{reply}"
        );
    }
    assert_eq!(queue.live_len(), 0);

    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send(
            "m-force",
            serde_json::json!({"force": true, "reason": "prod is down, need its context"}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "forced");
    assert_eq!(queue.live_len(), 1);
    let audit = spine
        .tail(None, Seq(0))
        .await
        .expect("tail")
        .into_iter()
        .find(|event| event.kind == "send.cold-wake-forced")
        .expect("forced cold wake is audited");
    let payload: serde_json::Value = serde_json::from_str(&audit.payload).unwrap();
    assert_eq!(audit.seat, Some("pij-cold".into()));
    assert_eq!(payload["reason"], "prod is down, need its context");
    assert_eq!(payload["from"], "pij-sender");
    assert_eq!(payload["msg_id"], "m-force");
    assert_eq!(payload["context_tokens"], 720_000);
    // The audited estimate is the wake price the refusal shows (plan 160).
    assert_eq!(
        format!("{:.2}", payload["estimate_usd"].as_f64().unwrap()),
        "6.45"
    );
    server.abort();
}

/// A busy seat is warm by definition; unknown facts allow and say so.
#[tokio::test]
async fn busy_and_unknown_recipients_are_never_refused() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, _, _) = cold_daemon(pij_core::model::SystemState::Working, source).await;
    let (status, reply) =
        post_json(addr, "/v1/send", cold_send("m-busy", serde_json::json!({}))).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "busy");
    server.abort();

    // Unscripted fake source: the harness is unsupported.
    let (addr, server, _, _) = cold_daemon(
        pij_core::model::SystemState::Idle,
        pij_testkit::fakes::FakeSessionStatus::new(),
    )
    .await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-unknown", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["data"]["cold_check"],
        "unknown: claude sessions are not readable"
    );
    server.abort();
}

/// FYIs never wake a seat, so they are never refused; controls are not guarded.
#[tokio::test]
async fn fyis_and_controls_are_never_refused() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, _, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-fyi", serde_json::json!({"fyi": true})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["outcome"]["outcome"], "held");
    let (_, reply) = post_json(
        addr,
        "/v1/send",
        cold_send(
            "m-ctl",
            serde_json::json!({"body": "", "command": "compact"}),
        ),
    )
    .await;
    assert!(
        !reply.to_string().contains("E-RS-COLD-WAKE"),
        "controls are not guarded: {reply}"
    );
    server.abort();
}

/// The shim's positional `pij send` takes the same guard and the same escape.
#[tokio::test]
async fn the_shim_send_is_guarded_and_forceable() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, queue, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let shim = |argv: &[&str]| serde_json::json!({"argv": argv, "caller": {"PIJ_SESSION_ID": "pij-sender"}});
    let (status, reply) = post_json(
        addr,
        "/v1/shim/send",
        shim(&["send", "pij-cold", "wake up"]),
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    assert!(
        reply["meta"]
            .as_str()
            .unwrap_or_default()
            .starts_with("E-RS-COLD-WAKE"),
        "{reply}"
    );
    let (status, reply) = post_json(
        addr,
        "/v1/shim/send",
        shim(&[
            "send",
            "pij-cold",
            "--force",
            "--reason",
            "needed now",
            "wake up",
        ]),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "forced");
    assert_eq!(queue.live_len(), 1);
    server.abort();
}

/// Review D8: a session source that fails, or does not answer within the
/// guard's wait, allows the send and says why. The brake never blocks on it.
#[tokio::test]
async fn a_failing_or_silent_session_source_allows_the_send() {
    let (addr, server, queue, _) = cold_daemon(
        pij_core::model::SystemState::Idle,
        pij_testkit::fakes::FakeSessionStatus::new().with_failure(COLD_SESSION, "fold exploded"),
    )
    .await;
    let (status, reply) =
        post_json(addr, "/v1/send", cold_send("m-err", serde_json::json!({}))).await;
    assert_eq!(status, 200, "{reply}");
    assert!(
        reply["data"]["cold_check"]
            .as_str()
            .is_some_and(|label| label.starts_with("unknown: source failed:")
                && label.contains("fold exploded")),
        "{reply}"
    );
    assert_eq!(queue.live_len(), 1, "the message was sent");
    server.abort();

    let (addr, server, queue, _) = cold_daemon(
        pij_core::model::SystemState::Idle,
        pij_testkit::fakes::FakeSessionStatus::new().with_hang(COLD_SESSION),
    )
    .await;
    let started = std::time::Instant::now();
    let (status, reply) =
        post_json(addr, "/v1/send", cold_send("m-hang", serde_json::json!({}))).await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["data"]["cold_check"],
        "unknown: source failed: no answer within 3s"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(6),
        "bounded wait"
    );
    assert_eq!(queue.live_len(), 1, "the message was sent");
    server.abort();
}

/// Review D1: the shim's own `--fyi` (the surface `pij send --fyi` uses) holds
/// a message for a cold seat instead of refusing it.
#[tokio::test]
async fn a_shim_fyi_to_a_cold_seat_is_held_not_refused() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, _, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, reply) = post_json(
        addr,
        "/v1/shim/send",
        serde_json::json!({"argv": ["send", "pij-cold", "--fyi", "note"], "caller": {"PIJ_SESSION_ID": "pij-sender"}}),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["outcome"]["outcome"], "held", "{reply}");
    server.abort();
}

/// Plan 164 ruling 6 (reverses review D2's documented bypass): a message
/// forwarded by a paired machine meets THIS daemon's cold-wake guard, and the
/// refusal carries its code and cold facts as data the forwarder can relay.
#[tokio::test]
async fn a_forwarded_send_to_a_cold_seat_is_refused_with_decodable_facts() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, queue, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        cold_send("m-fwd", serde_json::json!({})),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    assert!(
        reply["meta"]
            .as_str()
            .unwrap_or_default()
            .starts_with("E-RS-COLD-WAKE: ❄ pij-cold is cold"),
        "{reply}"
    );
    assert_eq!(reply["details"]["code"], "E-RS-COLD-WAKE", "{reply}");
    assert_eq!(
        reply["details"]["cold"]["contextTokens"], 720_000,
        "{reply}"
    );
    assert_eq!(queue.live_len(), 0, "nothing was sent");
    server.abort();
}

/// A forwarded `--force --reason` wakes the cold seat, and the receiver's audit
/// names the machine the sender is on, taken from the key.
#[tokio::test]
async fn a_forwarded_force_is_audited_on_the_receiver_naming_the_machine() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, queue, spine) =
        cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        cold_send(
            "m-fwd-force",
            serde_json::json!({"force": true, "reason": "prod is down"}),
        ),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(queue.live_len(), 1);
    let audit = spine
        .tail(None, Seq(0))
        .await
        .expect("spine")
        .into_iter()
        .find(|event| event.kind == pij_core::cold_wake::COLD_WAKE_FORCED_KIND)
        .expect("forced-wake audit");
    let payload: serde_json::Value = serde_json::from_str(&audit.payload).expect("payload");
    assert_eq!(payload["from_machine"], "laptop");
    assert_eq!(payload["reason"], "prod is down");
    assert_eq!(payload["from"], "pij-sender");
    server.abort();
}

/// Jordan's ruling (2026-12-07): a designated prime is never refused for being
/// cold, whatever project the sender is in and however the send arrives. The
/// wake is still audited and labelled `cold`. Only the designation counts, and
/// once it ends the same seat is refused again.
#[tokio::test]
async fn a_cold_designated_prime_is_never_refused() {
    use pij_core::orchestration::{PrimeDesignation, PrimeState, Project, ProjectUpdate};
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, queue, spine, store) =
        cold_daemon_with_store(pij_core::model::SystemState::Idle, source).await;
    let project = |slug: &str, prime: &str| Project {
        slug: slug.to_string(),
        description: None,
        repo: None,
        plan_path: None,
        prime_id: Some(prime.into()),
        created_by: "pij-sender".into(),
        created_at: 1,
    };
    // The sender is the prime of its own project; the recipient is not, yet.
    assert!(
        store
            .create_project(&project("home", "pij-sender"))
            .await
            .unwrap()
    );
    let refused = |reply: &serde_json::Value| {
        reply["meta"]
            .as_str()
            .is_some_and(|text| text.starts_with("E-RS-COLD-WAKE"))
    };
    let (status, reply) =
        post_json(addr, "/v1/send", cold_send("m-pre", serde_json::json!({}))).await;
    assert!(status == 400 && refused(&reply), "not yet a prime: {reply}");

    // The recipient becomes another project's prime: a normal send, a shim
    // send and a forwarded send all go through without --force.
    assert!(
        store
            .create_project(&project("other", "pij-cold"))
            .await
            .unwrap()
    );
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-prime", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "cold", "{reply}");
    let (status, reply) = post_json(
        addr,
        "/v1/shim/send",
        serde_json::json!({"argv": ["send", "pij-cold", "wake up"], "caller": {"PIJ_SESSION_ID": "pij-sender"}}),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        cold_send("m-prime-fwd", serde_json::json!({})),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(queue.live_len(), 3);
    let audits: Vec<serde_json::Value> = spine
        .tail(None, Seq(0))
        .await
        .expect("spine")
        .into_iter()
        .filter(|event| event.kind == pij_core::cold_wake::COLD_WAKE_FORCED_KIND)
        .map(|event| serde_json::from_str(&event.payload).expect("payload"))
        .collect();
    assert_eq!(audits.len(), 3, "every prime wake is audited: {audits:?}");
    assert!(
        audits
            .iter()
            .all(|audit| audit["reason"] == "recipient is a prime"
                && audit["context_tokens"] == 720_000),
        "{audits:?}"
    );
    assert_eq!(audits[0]["msg_id"], "m-prime");
    assert_eq!(audits[2]["from_machine"], "laptop");

    // The project designation ends: refused again.
    let cleared = ProjectUpdate {
        prime_id: Some(None),
        ..ProjectUpdate::default()
    };
    store.update_project("other", &cleared).await.unwrap();
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-retired", serde_json::json!({})),
    )
    .await;
    assert!(
        status == 400 && refused(&reply),
        "no longer a prime: {reply}"
    );

    // The machine's designation counts while current, and not once retired.
    let designation = PrimeDesignation {
        seat: "pij-cold".into(),
        designated_by: "pij-sender".into(),
        designated_at: 1,
        state: PrimeState::Current,
    };
    store.designate_prime(&designation).await.unwrap();
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-machine", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    store.retire_prime(&"pij-cold".into()).await.unwrap();
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-machine-retired", serde_json::json!({})),
    )
    .await;
    assert!(status == 400 && refused(&reply), "retired: {reply}");
    assert_eq!(queue.live_len(), 4, "refusals sent nothing");
    server.abort();
}

/// A forwarded FYI is held by the receiver exactly as a local one is.
#[tokio::test]
async fn a_forwarded_fyi_is_held_by_the_receiver() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, _, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        cold_send("m-fwd-fyi", serde_json::json!({"fyi": true})),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["outcome"]["outcome"], "held", "{reply}");
    server.abort();
}

/// Review S2 + S3 (plan 164): a forwarded FYI keeps its machine all the way to
/// the rendered block (`sender@alias`, never a bare local-looking name), and it
/// never collides with a local FYI that happens to share its msg_id.
#[tokio::test]
async fn a_forwarded_fyi_keeps_its_machine_and_never_collides_with_a_local_one() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, queue, spine) =
        cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send(
            "m-same",
            serde_json::json!({"fyi": true, "body": "from next door"}),
        ),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        cold_send(
            "m-same",
            serde_json::json!({"fyi": true, "body": "from afar"}),
        ),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    let (fyis, _) = queue
        .claim_fyis(&SeatId::from("pij-cold"), "hook:claude", 10, spine.as_ref())
        .await
        .expect("claim");
    assert_eq!(
        fyis.len(),
        2,
        "both FYIs were held, so both are claimed: {fyis:?}"
    );
    let block = pij_core::fyi::render_block(&fyis, pij_core::fyi::Lead::Also, 10, 0);
    assert!(block.contains("pij-sender@laptop"), "{block}");
    server.abort();
}

/// Review F02 (plan 164): a peer's msg_id lives in that peer's namespace. A
/// local message and a forwarded one sharing an id are two messages, and an
/// exact retry from the same peer is still one.
#[tokio::test]
async fn a_forwarded_message_never_suppresses_a_local_one_with_the_same_id() {
    let source = pij_testkit::fakes::FakeSessionStatus::new();
    let (addr, server, queue, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        cold_send("m-shared", serde_json::json!({"body": "from afar"})),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["data"]["msg_id"], "m-shared",
        "the sender's own id comes back"
    );
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        cold_send("m-shared", serde_json::json!({"body": "from afar"})),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 200, "an exact retry: {reply}");
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-shared", serde_json::json!({"body": "from next door"})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        queue.live_len(),
        2,
        "one forwarded (its retry collapsed) and one local message are queued"
    );
    server.abort();
}

/// Review F02 ruling: origin is never folded into the id. A forwarded message
/// keeps its raw msg_id (origin travels in from_machine, its own field), and a
/// caller-supplied local id may not contain `@`, so no local id can ever be
/// mistaken for, or collide with, a qualified one.
#[tokio::test]
async fn forwarded_ids_stay_raw_and_local_ids_cannot_contain_at() {
    let source = pij_testkit::fakes::FakeSessionStatus::new();
    let (addr, server, queue, spine) =
        cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        cold_send("m-raw", serde_json::json!({"body": "from afar"})),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    let pushed = spine
        .tail(None, Seq(0))
        .await
        .expect("spine")
        .into_iter()
        .find(|event| event.kind == "message.pushed")
        .expect("pushed");
    let pushed: serde_json::Value = serde_json::from_str(&pushed.payload).expect("payload");
    assert_eq!(pushed["msg_id"], "m-raw", "{pushed}");
    assert_eq!(pushed["from_machine"], "laptop", "{pushed}");
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send(
            "m-raw@laptop",
            serde_json::json!({"body": "from next door"}),
        ),
    )
    .await;
    assert_eq!(status, 400, "a local id with `@` is refused: {reply}");
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        cold_send("m-x@y", serde_json::json!({"body": "from afar"})),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 400, "a peer's id with `@` is refused too: {reply}");
    assert_eq!(queue.live_len(), 1);
    server.abort();
}

/// Review F07: two overlapping sends of one message both wait for, and both
/// receive, the receiver's refusal; one is never left holding a dead waiter.
#[tokio::test]
async fn overlapping_duplicate_sends_both_receive_the_peers_refusal() {
    async fn slow_cold_refusal() -> Response {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut refusal = Envelope::<()>::refused(
            "pij send",
            ErrorKind::Refused,
            "E-RS-COLD-WAKE: ❄ pij-cold is cold",
        );
        refusal.details = Some(serde_json::json!({"code": "E-RS-COLD-WAKE"}));
        envelope(StatusCode::BAD_REQUEST, &refusal)
    }
    let (b_addr, b_server) = spawn(Router::new().route("/v1/send", post(slow_cold_refusal))).await;
    let a_services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let federation = Arc::new(
        FederationService::new(
            "desktop".to_string(),
            [peer_definition("laptop", b_addr)],
            Arc::clone(&a_services.queue),
            Arc::clone(&a_services.event_bus),
            FederationPolicy {
                first_attempt_wait: Duration::from_secs(5),
                ..federation_policy()
            },
        )
        .expect("federation"),
    );
    let worker = Arc::clone(&federation).start();
    let (a_addr, a_server) = spawn(router_with_federation(
        a_services,
        config("a-local", &[]),
        federation,
    ))
    .await;
    let body = serde_json::json!({
        "from": "pij-sender", "to": {"seat": "pij-cold", "machine": "laptop"},
        "body": "wake up", "msg_id": "m-overlap",
    });
    let (first, second) = tokio::join!(
        post_json_as(a_addr, "/v1/send", body.clone(), "a-local"),
        post_json_as(a_addr, "/v1/send", body, "a-local"),
    );
    for (status, reply) in [first, second] {
        assert_eq!(status, 400, "{reply}");
        assert_eq!(reply["details"]["code"], "E-RS-COLD-WAKE", "{reply}");
    }
    worker.shutdown().await.expect("worker stops");
    a_server.abort();
    b_server.abort();
}

/// The sending machine comes from the key: a local caller cannot pose as a
/// forward, and a peer cannot claim to be a different machine.
#[tokio::test]
async fn from_machine_is_stamped_from_the_key_never_asserted() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, queue, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-pose", serde_json::json!({"from_machine": "laptop"})),
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    assert!(
        reply["meta"]
            .as_str()
            .unwrap_or_default()
            .contains("cannot assert"),
        "{reply}"
    );
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        cold_send(
            "m-lie",
            serde_json::json!({"from_machine": "desktop", "fyi": true}),
        ),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    assert!(
        reply["meta"]
            .as_str()
            .unwrap_or_default()
            .contains("disagrees"),
        "{reply}"
    );
    let (status, reply) = post_json_as(
        addr,
        "/v1/send",
        serde_json::json!({
            "from": "pij-sender", "to": {"seat": "pij-cold", "machine": "desktop"},
            "body": "relay me", "msg_id": "m-relay", "fyi": true,
        }),
        COLD_PEER_KEY,
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    assert!(
        reply["meta"]
            .as_str()
            .unwrap_or_default()
            .starts_with("E-RS-PEER-SCOPE"),
        "a peer is never relayed onward: {reply}"
    );
    assert_eq!(queue.live_len(), 0);
    server.abort();
}

/// Plan 164 ruling 6, end to end over two daemons: the SENDER's `pij send`
/// answers with the receiver's cold-wake refusal (code, facts, machine), and a
/// forced resend is audited on the receiver naming the sending machine.
#[tokio::test]
async fn a_remote_cold_wake_refusal_reaches_the_sender_inline() {
    let b_queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
    let b_spine = Arc::new(FakeSpine::new());
    let mut b_services = test_services(
        Arc::new(FakeRegistry::new().with_seat(cold_seat(pij_core::model::SystemState::Idle))),
        b_queue.clone(),
        b_spine.clone(),
    )
    .await;
    b_services.session_status = Arc::new(
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status()),
    );
    let mut b_config = config("b-local", &[("desktop", "pair-key")]);
    b_config.machine_alias = "laptop".to_string();
    let (b_addr, b_server) = spawn(router_with_config(b_services, b_config)).await;

    let a_services = test_services(
        Arc::new(FakeRegistry::new()),
        Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
        Arc::new(FakeSpine::new()),
    )
    .await;
    let federation = Arc::new(
        FederationService::new(
            "desktop".to_string(),
            [peer_definition("laptop", b_addr)],
            Arc::clone(&a_services.queue),
            Arc::clone(&a_services.event_bus),
            FederationPolicy {
                first_attempt_wait: Duration::from_secs(10),
                ..federation_policy()
            },
        )
        .expect("federation"),
    );
    let worker = Arc::clone(&federation).start();
    let (a_addr, a_server) = spawn(router_with_federation(
        a_services,
        config("a-local", &[]),
        federation,
    ))
    .await;
    let remote = |msg_id: &str, extra: serde_json::Value| {
        let mut body = cold_send(msg_id, extra);
        body["to"]["machine"] = serde_json::json!("laptop");
        body
    };

    let (status, reply) = post_json_as(
        a_addr,
        "/v1/send",
        remote("m-remote-cold", serde_json::json!({})),
        "a-local",
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    assert!(
        reply["meta"]
            .as_str()
            .unwrap_or_default()
            .starts_with("E-RS-COLD-WAKE: ❄ pij-cold is cold"),
        "{reply}"
    );
    assert_eq!(reply["details"]["code"], "E-RS-COLD-WAKE", "{reply}");
    assert_eq!(reply["details"]["machine"], "laptop", "{reply}");
    assert_eq!(
        reply["details"]["cold"]["contextTokens"], 720_000,
        "{reply}"
    );
    assert_eq!(b_queue.live_len(), 0, "the receiver delivered nothing");

    let (status, reply) = post_json_as(
        a_addr,
        "/v1/send",
        remote(
            "m-remote-force",
            serde_json::json!({"force": true, "reason": "prod is down"}),
        ),
        "a-local",
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "forced", "{reply}");
    assert_eq!(b_queue.live_len(), 1);
    let audit = b_spine
        .tail(None, Seq(0))
        .await
        .expect("spine")
        .into_iter()
        .find(|event| event.kind == pij_core::cold_wake::COLD_WAKE_FORCED_KIND)
        .expect("forced-wake audit on the receiver");
    let payload: serde_json::Value = serde_json::from_str(&audit.payload).expect("payload");
    assert_eq!(payload["from_machine"], "desktop");
    assert_eq!(payload["reason"], "prod is down");

    worker.shutdown().await.expect("worker stops");
    a_server.abort();
    b_server.abort();
}

/// Review ruling (Esc fires no Claude hook): a seat that SAYS working but is
/// large and 60+ min past its last call is checked against its live pane.
async fn stale_working_daemon(
    claude: Arc<dyn pij_core::ports::HarnessPort>,
) -> (
    SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<FakeQueue>,
    Arc<FakeSpine>,
) {
    stale_working_daemon_with(claude, cold_status(), Some(TWO_HOURS_MS)).await
}

/// `working_for_ms`: how long ago the seat's `working` was published (`None`:
/// no `seat.activity` fact at all).
async fn stale_working_daemon_with(
    claude: Arc<dyn pij_core::ports::HarnessPort>,
    reply: pij_core::session_status::SessionStatusReply,
    working_for_ms: Option<u64>,
) -> (
    SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<FakeQueue>,
    Arc<FakeSpine>,
) {
    let queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
    let spine = Arc::new(FakeSpine::new());
    let mut seat = cold_seat(pij_core::model::SystemState::Working);
    seat.pane = Some("%stale".to_string());
    if let Some(working_for_ms) = working_for_ms {
        let mut working = pij_store::registry::activity_event(
            &seat.id,
            pij_core::model::SystemState::Working,
            None,
        )
        .expect("activity event");
        working.at -= working_for_ms;
        spine.append(working).await.expect("seed working");
    }
    let mut services = test_services(
        Arc::new(FakeRegistry::new().with_seat(seat)),
        queue.clone(),
        spine.clone(),
    )
    .await;
    services.session_status =
        Arc::new(pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, reply));
    services.harnesses = Arc::new(
        pij_harnesses::HarnessRegistry::new([
            claude,
            Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Copilot)),
            Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Codex)),
            Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Pi)),
            Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Omp)),
        ])
        .expect("harness registry"),
    );
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    (addr, server, queue, spine)
}

/// A real Claude adapter over a real tmux adapter whose `tmux` prints `frame`.
async fn real_claude_stale_daemon(
    frame: &str,
    working_for_ms: u64,
    tag: &str,
) -> (
    SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<FakeQueue>,
    Arc<FakeSpine>,
    std::path::PathBuf,
) {
    let dir = std::env::temp_dir().join(format!("pij-frame-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(dir.join("frame.txt"), frame).expect("frame");
    let tmux_bin = dir.join("tmux");
    std::fs::write(
        &tmux_bin,
        format!("#!/bin/sh\ncat '{}'\n", dir.join("frame.txt").display()),
    )
    .expect("fake tmux");
    std::fs::set_permissions(
        &tmux_bin,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("chmod");
    let tmux: Arc<dyn pij_core::ports::TmuxPort> = Arc::new(pij_tmux::TmuxAdapter::with_binary(
        tmux_bin.as_os_str(),
        dir.join("taps"),
    ));
    let (addr, server, queue, spine) = stale_working_daemon_with(
        Arc::new(pij_harnesses::ClaudeHarness::new(tmux)),
        cold_status(),
        Some(working_for_ms),
    )
    .await;
    (addr, server, queue, spine, dir)
}

const TWO_HOURS_MS: u64 = 2 * 60 * 60 * 1_000;

/// Re-review 3: only POSITIVE idle evidence may refuse and correct. Each of
/// these panes is a working seat whose facts are cold, and none of them shows
/// an idle Claude, so every one must allow and leave `working` alone.
#[tokio::test]
async fn a_pane_without_positive_idle_evidence_allows_and_keeps_working() {
    let rows: [(&str, &str, u64); 6] = [
        ("empty", "", TWO_HOURS_MS),
        ("blank", "\n\n\n\n", TWO_HOURS_MS),
        (
            "truncated-spinner",
            include_str!("../../../testkit/fixtures/harnesses/claude-2.1.284-tool-run-narrow.txt"),
            TWO_HOURS_MS,
        ),
        (
            "permission-dialog",
            include_str!(
                "../../../testkit/fixtures/harnesses/claude-2.1.284-permission-dialog.txt"
            ),
            TWO_HOURS_MS,
        ),
        (
            "tool-run",
            include_str!("../../../testkit/fixtures/harnesses/claude-2.1.284-tool-run.txt"),
            TWO_HOURS_MS,
        ),
        // Live: mid-stream Claude shows no spinner and looks idle. A seat woken
        // after a long idle is in exactly this frame with cold facts, until its
        // first reply is written. Its `working` is seconds old, so it is fresh.
        (
            "streaming-fresh-wake",
            include_str!("../../../testkit/fixtures/harnesses/claude-2.1.284-streaming.txt"),
            10_000,
        ),
    ];
    let mut wrong = Vec::new();
    for (name, frame, working_for_ms) in rows {
        let (addr, server, queue, _, dir) =
            real_claude_stale_daemon(frame, working_for_ms, name).await;
        let (status, reply) = post_json(
            addr,
            "/v1/send",
            cold_send(&format!("m-{name}"), serde_json::json!({})),
        )
        .await;
        let (_, card) = post_json(addr, "/v1/state", serde_json::json!({"id": "pij-cold"})).await;
        let outcome = (
            status,
            reply["data"]["cold_check"].clone(),
            queue.live_len(),
            card["data"]["state"].clone(),
        );
        if outcome
            != (
                200,
                serde_json::json!("busy"),
                1,
                serde_json::json!("working"),
            )
        {
            wrong.push(format!("{name}: {outcome:?}"));
        }
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert!(
        wrong.is_empty(),
        "refused or corrected without idle evidence: {wrong:#?}"
    );
}

/// The positive case end to end: a live Claude frame just after an Esc
/// interrupt, `working` for two hours, cold facts. Refused and corrected.
#[tokio::test]
async fn a_live_idle_claude_frame_under_a_long_stale_working_is_refused() {
    let (addr, server, queue, _, dir) = real_claude_stale_daemon(
        include_str!("../../../testkit/fixtures/harnesses/claude-2.1.284-after-esc.txt"),
        TWO_HOURS_MS,
        "idle",
    )
    .await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-live-idle", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    assert_eq!(queue.live_len(), 0);
    let (_, card) = post_json(addr, "/v1/state", serde_json::json!({"id": "pij-cold"})).await;
    assert_eq!(card["data"]["state"], "idle");
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Plan 167: a park notice obeys the same complete cold-wake decision as an
/// ordinary send, stale-working correction included. For the reviewer's seat
/// (720k context, two hours idle, `working` for two hours, the real Claude
/// parser over the recorded after-Esc frame), `/v1/send` refuses with
/// E-RS-COLD-WAKE and the notice is held as an FYI, never queued, in either
/// order.
#[tokio::test]
async fn a_stale_working_seat_refuses_a_send_and_holds_its_park_notice_alike() {
    for notice_first in [true, false] {
        let queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
        let spine = Arc::new(FakeSpine::new());
        let mut seat = cold_seat(pij_core::model::SystemState::Working);
        seat.pane = Some("%stale".to_string());
        let mut working = pij_store::registry::activity_event(
            &seat.id,
            pij_core::model::SystemState::Working,
            None,
        )
        .expect("activity event");
        working.at -= TWO_HOURS_MS;
        spine.append(working).await.expect("seed working");
        let mut services = test_services(
            Arc::new(
                FakeRegistry::new()
                    .with_seat(seat.clone())
                    .with_seat(SeatDescriptor::new("pij-sender", Harness::Omp, "/abs/tree")),
            ),
            queue.clone(),
            spine.clone(),
        )
        .await;
        services.session_status = Arc::new(
            pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status()),
        );
        let tmux = Arc::new(
            pij_testkit::fakes::FakeTmux::new().script_capture(include_str!(
                "../../../testkit/fixtures/harnesses/claude-2.1.284-after-esc.txt"
            )),
        );
        services.harnesses = Arc::new(
            pij_harnesses::HarnessRegistry::new([
                Arc::new(pij_harnesses::ClaudeHarness::new(tmux))
                    as Arc<dyn pij_core::ports::HarnessPort>,
                Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Copilot)),
                Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Codex)),
                Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Pi)),
                Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Omp)),
            ])
            .expect("harness registry"),
        );
        // A message the cold seat sent, parked: the notice goes back to it.
        let lost = pij_core::model::Msg {
            from: seat.id.clone(),
            to: "pij-sender".into(),
            body: "lost".into(),
            msg_id: "m-lost".into(),
            from_machine: None,
            in_reply_to: None,
            command: None,
        };
        let job = pij_core::model::Job {
            kind: "delivery:pij-sender".into(),
            serial_key: "pij-sender".into(),
            payload: serde_json::to_string(&lost).unwrap(),
            dedupe_key: lost.msg_id.clone(),
            dedupe_origin: None,
            attempt: 0,
        };
        let evidence = pij_core::ports::ParkingEvidence {
            outcome: pij_core::model::DeliveryFailure::NativeReceiverUnavailable,
            reason: "native-extension-unavailable",
            at: system_time_ms().unwrap(),
        };
        let mut parked = pij_core::delivery::parked_events(JobId(41), &job, &evidence)
            .unwrap()
            .into_iter()
            .find(|event| event.kind == "delivery.parked")
            .unwrap();
        parked.seq = Some(spine.append(parked.clone()).await.unwrap());
        let notifier = services.clone();
        let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
        let send = async || {
            let (status, reply) = post_json(
                addr,
                "/v1/send",
                cold_send("m-parity", serde_json::json!({})),
            )
            .await;
            assert_eq!(status, 400, "{reply}");
            assert!(
                reply["meta"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("E-RS-COLD-WAKE"),
                "{reply}"
            );
        };
        if notice_first {
            crate::park_notice::notify(&notifier, &parked)
                .await
                .unwrap();
            send().await;
        } else {
            send().await;
            crate::park_notice::notify(&notifier, &parked)
                .await
                .unwrap();
        }
        assert_eq!(queue.live_len(), 0, "neither path queued an ordinary wake");
        let audit = spine
            .latest_matching_message(&seat.id, crate::park_notice::NOTICE_KIND, "m-lost")
            .await
            .unwrap()
            .expect("notice audited");
        let audit: serde_json::Value = serde_json::from_str(&audit.payload).unwrap();
        assert_eq!(audit["channel"], "fyi", "notice_first={notice_first}");
        assert_eq!(
            notifier.delivery.pending_fyi_count(&seat.id).await.unwrap(),
            1,
            "held once for the seat's next turn"
        );
        server.abort();
    }
}

#[tokio::test]
async fn a_stale_working_seat_with_an_idle_pane_is_refused_and_corrected() {
    let claude = Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Claude).script_idle(true));
    let (addr, server, queue, spine) = stale_working_daemon(claude.clone()).await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-stale", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 400, "{reply}");
    assert!(
        reply["meta"]
            .as_str()
            .unwrap_or_default()
            .starts_with("E-RS-COLD-WAKE"),
        "{reply}"
    );
    assert_eq!(queue.live_len(), 0);
    assert_eq!(claude.idle_probes(), 1, "exactly one pane probe");
    let (_, card) = post_json(addr, "/v1/state", serde_json::json!({"id": "pij-cold"})).await;
    assert_eq!(
        card["data"]["state"], "idle",
        "the stale state is corrected"
    );
    let correction = spine
        .tail(None, Seq(0))
        .await
        .expect("tail")
        .into_iter()
        .rev()
        .find(|event| event.kind == "seat.activity")
        .expect("the correction is on the spine");
    let payload: serde_json::Value = serde_json::from_str(&correction.payload).unwrap();
    assert_eq!(
        payload,
        serde_json::json!({"state": "idle", "reason": "stale working (esc)"})
    );
    server.abort();
}

#[tokio::test]
async fn a_stale_working_seat_with_a_busy_pane_is_allowed() {
    let (addr, server, queue, _) = stale_working_daemon(Arc::new(
        pij_testkit::fakes::FakeHarness::new(Harness::Claude).script_idle(false),
    ))
    .await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-busy-pane", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "busy");
    assert_eq!(queue.live_len(), 1);
    let (_, card) = post_json(addr, "/v1/state", serde_json::json!({"id": "pij-cold"})).await;
    assert_eq!(card["data"]["state"], "working");
    server.abort();
}

#[tokio::test]
async fn a_failed_pane_capture_trusts_working() {
    let (addr, server, queue, _) = stale_working_daemon(Arc::new(
        pij_testkit::fakes::FakeHarness::new(Harness::Claude).script_idle_error(),
    ))
    .await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-capture-fail", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "busy");
    assert_eq!(queue.live_len(), 1);
    server.abort();
}

/// A wedged tmux (a real child that does not answer) cannot hold the send: the
/// probe is abandoned at its bound and `working` is trusted.
/// Multi-threaded, as the daemon runs; the fake-harness tests cover current-thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wedged_pane_capture_is_abandoned_at_its_bound() {
    let dir = std::env::temp_dir().join(format!("pij-wedged-tmux-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let tmux_bin = dir.join("tmux");
    std::fs::write(&tmux_bin, "#!/bin/sh\nsleep 4\n").expect("fake tmux");
    std::fs::set_permissions(
        &tmux_bin,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("chmod");
    let tmux: Arc<dyn pij_core::ports::TmuxPort> = Arc::new(pij_tmux::TmuxAdapter::with_binary(
        tmux_bin.as_os_str(),
        dir.join("taps"),
    ));
    let (addr, server, queue, _) =
        stale_working_daemon(Arc::new(pij_harnesses::ClaudeHarness::new(tmux))).await;
    let started = std::time::Instant::now();
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-wedged", serde_json::json!({})),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "busy");
    assert_eq!(queue.live_len(), 1);
    assert!(
        elapsed < std::time::Duration::from_millis(2_500),
        "the probe bound held: {elapsed:?}"
    );
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The pane is consulted only in the rare case: a working seat whose facts
/// are NOT cold is trusted as busy without a probe, even if its pane is idle.
#[tokio::test]
async fn a_working_seat_that_is_not_cold_by_its_facts_is_not_probed() {
    use pij_core::session_status::{Fact, SeatStatus, SessionStatusReply};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let recent = SessionStatusReply::Status(SeatStatus {
        context_used_tokens: Fact::derived(720_000),
        last_call_at_ms: Fact::native(now - 5 * 60 * 1_000),
        ..SeatStatus::unknown()
    });
    let claude = Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Claude).script_idle(true));
    let (addr, server, _, _) =
        stale_working_daemon_with(claude.clone(), recent, Some(TWO_HOURS_MS)).await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-recent", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "busy");
    let (_, card) = post_json(addr, "/v1/state", serde_json::json!({"id": "pij-cold"})).await;
    assert_eq!(
        card["data"]["state"], "working",
        "not corrected outside the rare case"
    );
    assert_eq!(
        claude.idle_probes(),
        0,
        "no pane probe outside the rare case"
    );
    server.abort();
}

/// A `working` younger than the idle threshold is a live turn, whatever its
/// pane shows (mid-stream Claude looks idle). It is trusted without a probe.
#[tokio::test]
async fn a_recent_working_is_trusted_without_a_pane_probe() {
    let claude = Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Claude).script_idle(true));
    let (addr, server, queue, _) =
        stale_working_daemon_with(claude.clone(), cold_status(), Some(30_000)).await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-fresh-wake", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "busy");
    assert_eq!(queue.live_len(), 1);
    assert_eq!(claude.idle_probes(), 0, "no pane probe for a fresh turn");
    let (_, card) = post_json(addr, "/v1/state", serde_json::json!({"id": "pij-cold"})).await;
    assert_eq!(card["data"]["state"], "working");
    server.abort();
}

/// The age that counts is that of the latest activity fact, and only if it
/// says `working`. An old `idle` fact is no evidence of a stale `working`.
#[tokio::test]
async fn an_old_activity_fact_that_is_not_working_is_no_evidence() {
    let claude = Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Claude).script_idle(true));
    let (addr, server, queue, spine) =
        stale_working_daemon_with(claude.clone(), cold_status(), Some(3 * 60 * 60 * 1_000)).await;
    let mut idle = pij_store::registry::activity_event(
        &cold_seat(pij_core::model::SystemState::Working).id,
        pij_core::model::SystemState::Idle,
        None,
    )
    .expect("activity event");
    idle.at -= TWO_HOURS_MS;
    spine.append(idle).await.expect("seed idle");
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-old-idle-fact", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(queue.live_len(), 1);
    assert_eq!(claude.idle_probes(), 0);
    server.abort();
}

/// No `seat.activity` fact, or a spine that cannot answer, is no evidence that
/// the `working` is stale: allow, without a pane probe.
#[tokio::test]
async fn a_missing_or_unreadable_activity_fact_allows_without_a_probe() {
    for unreadable in [false, true] {
        let claude =
            Arc::new(pij_testkit::fakes::FakeHarness::new(Harness::Claude).script_idle(true));
        let (addr, server, queue, spine) = if unreadable {
            stale_working_daemon_with(claude.clone(), cold_status(), Some(TWO_HOURS_MS)).await
        } else {
            stale_working_daemon_with(claude.clone(), cold_status(), None).await
        };
        if unreadable {
            spine.script_latest_matching_error("spine read failed");
        }
        let (status, reply) = post_json(
            addr,
            "/v1/send",
            cold_send("m-no-fact", serde_json::json!({})),
        )
        .await;
        assert_eq!(status, 200, "unreadable={unreadable}: {reply}");
        assert_eq!(
            reply["data"]["cold_check"], "busy",
            "unreadable={unreadable}"
        );
        assert_eq!(queue.live_len(), 1, "unreadable={unreadable}");
        assert_eq!(claude.idle_probes(), 0, "unreadable={unreadable}");
        server.abort();
    }
}

/// A host with no `tmux` binary makes the pane probe fail, and a failed probe
/// is unknown: the send is allowed and `working` stands.
#[tokio::test]
async fn a_missing_tmux_binary_is_unknown_and_allows() {
    let dir = std::env::temp_dir().join(format!("pij-no-tmux-{}", std::process::id()));
    let tmux: Arc<dyn pij_core::ports::TmuxPort> = Arc::new(pij_tmux::TmuxAdapter::with_binary(
        dir.join("no-such-tmux").as_os_str(),
        dir.join("taps"),
    ));
    let (addr, server, queue, _) =
        stale_working_daemon(Arc::new(pij_harnesses::ClaudeHarness::new(tmux))).await;
    let (status, reply) = post_json(
        addr,
        "/v1/send",
        cold_send("m-no-tmux", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["data"]["cold_check"], "busy");
    assert_eq!(queue.live_len(), 1);
    let (_, card) = post_json(addr, "/v1/state", serde_json::json!({"id": "pij-cold"})).await;
    assert_eq!(card["data"]["state"], "working");
    server.abort();
}

// ---------------------------------------------------------------------------
// Plan 159 review: the warm flush needs POSITIVE evidence of a warm cache.
// ---------------------------------------------------------------------------

/// Facts for `pij-cold`: last call `ago_ms` ago, with an optional cache TTL.
fn flush_facts(
    ago_ms: u64,
    ttl: Option<pij_core::session_status::CacheTtl>,
) -> pij_testkit::fakes::FakeSessionStatus {
    use pij_core::session_status::{Fact, SeatStatus, SessionStatusReply};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    pij_testkit::fakes::FakeSessionStatus::new().with_reply(
        COLD_SESSION,
        SessionStatusReply::Status(SeatStatus {
            model: Fact::native("claude-opus-5-5".to_string()),
            context_used_tokens: Fact::derived(720_000),
            last_call_at_ms: Fact::native(now - ago_ms),
            cache_ttl: ttl.map_or(Fact::Unknown, Fact::derived),
            ..SeatStatus::unknown()
        }),
    )
}

/// Hold five FYIs for `pij-cold` over `/v1/send`; how many deliveries queued.
async fn five_fyis(addr: SocketAddr, queue: &FakeQueue) -> usize {
    for n in 1..=5 {
        let (status, reply) = post_json(
            addr,
            "/v1/send",
            cold_send(&format!("f-{n}"), serde_json::json!({"fyi": true})),
        )
        .await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["data"]["outcome"]["outcome"], "held", "{reply}");
    }
    queue.live_len()
}

const FIVE_MIN_MS: u64 = 5 * 60 * 1_000;

#[tokio::test]
async fn five_fyis_flush_only_on_a_last_call_inside_the_cache_lifetime() {
    use pij_core::model::SystemState::Idle;
    use pij_core::session_status::CacheTtl;
    let rows = [
        (
            "1h cache, called 5 min ago",
            flush_facts(FIVE_MIN_MS, Some(CacheTtl::ONE_HOUR)),
            1,
        ),
        (
            "5m cache, called 1 min ago",
            flush_facts(60_000, Some(CacheTtl::FIVE_MINUTES)),
            1,
        ),
        // Review finding 4: past its real (5-minute) lifetime, inside 60 min.
        (
            "5m cache, called 30 min ago",
            flush_facts(6 * FIVE_MIN_MS, Some(CacheTtl::FIVE_MINUTES)),
            0,
        ),
        (
            "1h cache, called 2 h ago",
            flush_facts(24 * FIVE_MIN_MS, Some(CacheTtl::ONE_HOUR)),
            0,
        ),
        // F214: GPT's recorded 30 minutes is evidence; 20 minutes in is warm.
        (
            "30m cache, called 20 min ago",
            flush_facts(4 * FIVE_MIN_MS, CacheTtl::from_seconds(1_800)),
            1,
        ),
        // The table's TTL is no evidence for a flush, which is an action.
        ("unknown cache lifetime", flush_facts(60_000, None), 0),
    ];
    for (name, source, flushed) in rows {
        let (addr, server, queue, _) = cold_daemon(Idle, source).await;
        assert_eq!(five_fyis(addr, &queue).await, flushed, "{name}");
        for payload in queue.live_payloads() {
            let payload: serde_json::Value = serde_json::from_str(&payload).expect("payload");
            let body = payload["body"].as_str().expect("body");
            assert!(
                body.starts_with("5 FYIs were queued for you:\n1. [from pij-sender, "),
                "{name}: the flush is one message whose body is the block: {body}"
            );
            assert_eq!(payload["from"], pij_core::BG_ACTOR, "{name}");
        }
        server.abort();
    }
}

/// Review finding 1 (the reviewer's probe): `working` alone is no evidence of
/// warmth. A stale `working` (Esc, API error, dead process) on a seat whose
/// facts say cold must not be flushed, and neither must `working` with no facts.
#[tokio::test]
async fn a_working_state_alone_never_flushes() {
    use pij_core::model::SystemState::Working;
    use pij_core::session_status::CacheTtl;
    let rows = [
        (
            "stale working, cold 2 h",
            flush_facts(24 * FIVE_MIN_MS, Some(CacheTtl::ONE_HOUR)),
        ),
        (
            "working, no facts",
            pij_testkit::fakes::FakeSessionStatus::new(),
        ),
    ];
    for (name, source) in rows {
        let (addr, server, queue, _) = cold_daemon(Working, source).await;
        assert_eq!(five_fyis(addr, &queue).await, 0, "{name}");
        server.abort();
    }
}

/// Review W5: session facts that do not arrive in time are unknown, not warm.
#[tokio::test]
async fn facts_that_never_arrive_never_flush() {
    let source = pij_testkit::fakes::FakeSessionStatus::new().with_hang(COLD_SESSION);
    let (addr, server, queue, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    assert_eq!(five_fyis(addr, &queue).await, 0);
    server.abort();
}

/// Review W9: the shim's `--fyi` (what `pij send --fyi` uses) warns on a
/// question and flushes a warm pile, like `/v1/send`.
#[tokio::test]
async fn the_shim_fyi_path_warns_and_flushes() {
    let source = flush_facts(
        FIVE_MIN_MS,
        Some(pij_core::session_status::CacheTtl::ONE_HOUR),
    );
    let (addr, server, queue, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    for n in 1..=5 {
        let body = if n == 1 {
            "can you check X?".to_string()
        } else {
            format!("note {n}")
        };
        let (status, reply) = post_json(
            addr,
            "/v1/shim/send",
            serde_json::json!({"argv": ["send", "pij-cold", "--fyi", body], "caller": {"PIJ_SESSION_ID": "pij-sender"}}),
        )
        .await;
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["data"]["outcome"]["outcome"], "held", "{reply}");
        assert_eq!(
            reply["data"].get("warning").and_then(|w| w.as_str()),
            (n == 1).then_some(pij_core::fyi::QUESTION_WARNING),
            "{reply}"
        );
    }
    assert_eq!(
        queue.live_len(),
        1,
        "the fifth shim FYI flushes the warm pile"
    );
    server.abort();
}

/// Review finding 2: a turn boundary never flushes, even for a warm seat with a
/// full pile. The turn that is starting carries the pile for free.
#[tokio::test]
async fn a_turn_boundary_never_flushes_even_when_warm() {
    let source = flush_facts(
        FIVE_MIN_MS,
        Some(pij_core::session_status::CacheTtl::ONE_HOUR),
    );
    let (addr, server, queue, spine) =
        cold_daemon(pij_core::model::SystemState::Idle, source).await;
    for n in 1..=5 {
        let fyi = pij_core::fyi::HeldFyi {
            id: format!("f-{n}"),
            recipient: SeatId::from("pij-cold"),
            sender: SeatId::from("pij-sender"),
            from_machine: None,
            body: format!("note {n}"),
            held_at_ms: n,
        };
        queue.hold_fyi(&fyi, spine.as_ref()).await.expect("hold");
    }
    for state in ["working", "idle"] {
        let (status, reply) = post_json(
            addr,
            "/v1/activity",
            serde_json::json!({"seat": "pij-cold", "native_session": COLD_SESSION, "state": state}),
        )
        .await;
        assert_eq!(status, 200, "{reply}");
    }
    assert_eq!(queue.live_len(), 0, "no flush on a turn boundary");
    server.abort();
}

/// Plan 217 AC6: a size posted with a turn boundary fills the card's unknown
/// size, for the session it came from.
#[tokio::test]
async fn a_size_posted_at_a_turn_boundary_reaches_the_state_card() {
    use pij_core::session_status::{SeatStatus, SessionStatusReply};
    let queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
    let spine = Arc::new(FakeSpine::new());
    let mut services = test_services(
        Arc::new(FakeRegistry::new().with_seat(cold_seat(pij_core::model::SystemState::Idle))),
        queue,
        spine,
    )
    .await;
    services.session_status = Arc::new(crate::reported_context::WithReportedContext::new(
        Arc::new(pij_testkit::fakes::FakeSessionStatus::new().with_reply(
            COLD_SESSION,
            SessionStatusReply::Status(SeatStatus::unknown()),
        )),
        Arc::clone(&services.reported_context),
    ));
    let victim = cold_seat(pij_core::model::SystemState::Idle);
    let (grant, _) = services
        .reported_context
        .grant(&victim.id, victim.proc)
        .expect("grant");
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let card = || post_json(addr, "/v1/state", serde_json::json!({"id": "pij-cold"}));
    assert_eq!(
        card().await.1["data"]["contextUsed"],
        serde_json::Value::Null
    );
    let report = |tokens: u64, token: Option<String>| {
        let mut body = serde_json::json!({
            "seat": "pij-cold",
            "native_session": COLD_SESSION,
            "state": "working",
            "context_tokens": tokens,
            "context_window_tokens": 952_000,
        });
        if let Some(token) = token {
            body["context_token"] = token.into();
        }
        post_json(addr, "/v1/activity", body)
    };
    for forged in [None, Some("0".repeat(64))] {
        let (status, reply) = report(0, forged).await;
        assert_eq!(status, 400, "{reply}");
        let card = card().await.1;
        assert_eq!(card["data"]["contextUsed"], serde_json::Value::Null);
        assert_eq!(
            card["data"]["state"], "idle",
            "a refused report changes no activity"
        );
    }
    let (status, reply) = report(640_000, Some(grant)).await;
    assert_eq!(status, 200, "{reply}");
    let card = card().await.1;
    assert_eq!(card["data"]["contextUsed"], 640_000);
    assert_eq!(card["data"]["state"], "working");
    server.abort();
}

/// Plan 217 (pm-001 ruling): a Copilot seat whose size is reported meets the
/// cold-wake guard exactly as a Claude seat with the same facts does; with
/// no size known it is never refused.
#[tokio::test]
async fn a_reported_copilot_size_meets_the_cold_guard_like_any_harness() {
    use pij_core::session_status::{CacheTtl, Fact, SessionStatusReply};
    // One recorded TTL for both, so the table's per-harness rows play no part.
    let mut claude_facts = match cold_status() {
        SessionStatusReply::Status(status) => status,
        other => panic!("{other:?}"),
    };
    claude_facts.cache_ttl = Fact::native(CacheTtl::ONE_HOUR);
    // The Copilot transcript knows the model and last call, never the size.
    let mut copilot_facts = claude_facts.clone();
    copilot_facts.context_used_tokens = Fact::Unknown;
    let daemon = |harness: Harness, reply: SessionStatusReply| async move {
        let mut seat = cold_seat(pij_core::model::SystemState::Idle);
        seat.harness = harness;
        let mut services = test_services(
            Arc::new(
                FakeRegistry::new()
                    .with_seat(seat)
                    .with_seat(SeatDescriptor::new("pij-sender", Harness::Omp, "/abs/tree")),
            ),
            Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy")),
            Arc::new(FakeSpine::new()),
        )
        .await;
        let reports = Arc::clone(&services.reported_context);
        services.session_status = Arc::new(crate::reported_context::WithReportedContext::new(
            Arc::new(pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, reply)),
            Arc::clone(&reports),
        ));
        let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
        (addr, server, reports)
    };
    let (claude, claude_server, _) =
        daemon(Harness::Claude, SessionStatusReply::Status(claude_facts)).await;
    let (copilot, copilot_server, reports) =
        daemon(Harness::Copilot, SessionStatusReply::Status(copilot_facts)).await;

    let (status, reply) = post_json(
        copilot,
        "/v1/send",
        cold_send("m-unknown", serde_json::json!({})),
    )
    .await;
    assert_eq!(status, 200, "an unknown size is never refused: {reply}");

    reports.record(
        &"pij-cold".into(),
        Some(COLD_SESSION.to_string()),
        720_000,
        None,
    );
    let (copilot_status, copilot_reply) = post_json(
        copilot,
        "/v1/send",
        cold_send("m-cold", serde_json::json!({})),
    )
    .await;
    let (claude_status, claude_reply) = post_json(
        claude,
        "/v1/send",
        cold_send("m-cold", serde_json::json!({})),
    )
    .await;
    assert_eq!(claude_status, 400, "{claude_reply}");
    assert_eq!(copilot_status, claude_status, "{copilot_reply}");
    assert_eq!(copilot_reply["meta"], claude_reply["meta"]);
    assert!(
        copilot_reply["meta"]
            .as_str()
            .unwrap_or_default()
            .starts_with("E-RS-COLD-WAKE: ❄ pij-cold is cold (720k, idle 2h, cache 1h native)"),
        "{copilot_reply}"
    );
    claude_server.abort();
    copilot_server.abort();
}

// ---------------------------------------------------------------------------
// Plan 160: seat size and coldness on `pij state` and `pij list`.
// ---------------------------------------------------------------------------

async fn get_seats(addr: SocketAddr, query: &str) -> serde_json::Value {
    reqwest::Client::new()
        .get(format!("http://{addr}/v1/seats{query}"))
        .bearer_auth("key")
        .send()
        .await
        .expect("request")
        .json()
        .await
        .expect("envelope")
}

fn row<'a>(reply: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    reply["data"]["seats"]
        .as_array()
        .expect("seats")
        .iter()
        .find(|seat| seat["id"] == id)
        .expect("seat row")
}

/// A cold large seat's card says how big and how cold it is, that the guard
/// would refuse a normal send, and what waking it would cost.
#[tokio::test]
async fn the_state_card_shows_size_coldness_and_the_guard() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, _, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let (status, card) = post_json(addr, "/v1/state", serde_json::json!({"id": "pij-cold"})).await;
    assert_eq!(status, 200, "{card}");
    let data = &card["data"];
    assert_eq!(data["contextUsed"], 720_000);
    let idle = data["idleMs"].as_u64().expect("idleMs");
    assert!(
        (2 * 60 * 60 * 1_000..2 * 60 * 60 * 1_000 + 60_000).contains(&idle),
        "{idle}"
    );
    assert_eq!(data["coldWake"]["wouldRefuse"], true);
    assert_eq!(
        format!("{:.2}", data["coldWake"]["estimateUsd"].as_f64().unwrap()),
        "6.45"
    );
    let lines: Vec<&str> = data["sizeLines"]
        .as_array()
        .expect("sizeLines")
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect();
    // F214: the transcript recorded no TTL, so the table's Claude row (1 h)
    // fills it, and the line names that basis.
    assert_eq!(
        lines[0],
        "context 720k / ? · last call 2h ago · cache 1h table@v1 (cold 1h) · ? compactions"
    );
    assert_eq!(
        lines[1],
        "❄ cold-wake guard: a normal send is refused; waking it costs ~$6.45 (--fyi only if it has nothing to do; wakes no one)"
    );
    server.abort();
}

/// `pij list` asks for sizes: each local seat gets its session facts, the
/// derived fields and the rendered columns. Without the ask the roster is
/// unchanged.
#[tokio::test]
async fn the_roster_carries_sizes_only_when_asked() {
    let source =
        pij_testkit::fakes::FakeSessionStatus::new().with_reply(COLD_SESSION, cold_status());
    let (addr, server, _, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;

    let plain = get_seats(addr, "").await;
    assert!(
        row(&plain, "pij-cold").get("sizeColumns").is_none(),
        "{plain}"
    );
    assert!(
        row(&plain, "pij-cold").get("sessionStatus").is_none(),
        "{plain}"
    );

    let sized = get_seats(addr, "?sizes=true").await;
    let cold = row(&sized, "pij-cold");
    assert_eq!(
        cold["sizeColumns"],
        serde_json::json!(["720k", "2h", "cold 1h", "❄"]),
        "{cold}"
    );
    assert_eq!(cold["contextUsed"], 720_000);
    assert_eq!(cold["coldWake"]["wouldRefuse"], true);
    assert_eq!(cold["sessionStatus"]["outcome"], "known");
    // An unbound seat is unknown, never refused.
    let sender = row(&sized, "pij-sender");
    assert_eq!(
        sender["sizeColumns"],
        serde_json::json!(["?", "?", "?", ""]),
        "{sender}"
    );
    assert_eq!(sender["coldWake"]["wouldRefuse"], false);
    server.abort();
}

/// A seat whose facts never arrive costs the list a bounded wait, then `?`.
#[tokio::test]
async fn a_slow_seat_makes_the_list_wait_a_bounded_time_and_show_unknown() {
    let source = pij_testkit::fakes::FakeSessionStatus::new().with_hang(COLD_SESSION);
    let (addr, server, _, _) = cold_daemon(pij_core::model::SystemState::Idle, source).await;
    let started = std::time::Instant::now();
    let sized = get_seats(addr, "?sizes=true").await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(800),
        "{elapsed:?}"
    );
    let cold = row(&sized, "pij-cold");
    assert_eq!(
        cold["sizeColumns"],
        serde_json::json!(["?", "?", "?", ""]),
        "{cold}"
    );
    assert_eq!(cold["sessionStatus"]["outcome"], "failed");
    server.abort();
}

/// Review P7c: the seats are read in PARALLEL. Twenty wedged seats cost the
/// list about one bound (200 ms), not twenty (4 s serialised).
#[tokio::test]
async fn many_slow_seats_cost_the_list_one_bound_not_one_each() {
    let mut source = pij_testkit::fakes::FakeSessionStatus::new();
    let mut registry = FakeRegistry::new();
    for n in 0..20 {
        let session = format!("hang-{n}");
        source = source.with_hang(&session);
        let mut seat = SeatDescriptor::new(format!("pij-slow-{n}"), Harness::Claude, "/abs/tree");
        seat.harness_session = Some(session);
        registry = registry.with_seat(seat);
    }
    let queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
    let mut services = test_services(Arc::new(registry), queue, Arc::new(FakeSpine::new())).await;
    services.session_status = Arc::new(source);
    let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
    let started = std::time::Instant::now();
    let sized = get_seats(addr, "?sizes=true").await;
    let elapsed = started.elapsed();
    assert_eq!(sized["data"]["seats"].as_array().expect("seats").len(), 20);
    assert!(
        elapsed < std::time::Duration::from_millis(1_500),
        "{elapsed:?}"
    );
    server.abort();
}
