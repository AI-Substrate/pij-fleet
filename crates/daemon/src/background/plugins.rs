//! Project-owned event sources share bg's token, durable batches, lifecycle
//! and process-identity checks. Only the destination differs.
use super::*;
use crate::http::plugins::{Watch, watch_approved};
use pij_core::background::BackgroundEvent;
use pij_core::render;
use pij_store::plugins::PluginBatch;
use serde::{Deserialize, Serialize};

const MAX_EVENTS: usize = 128;
const MAX_BYTES: usize = 512 * 1024;

struct Staged(PathBuf);
impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Tail {
    total: u64,
    events: Vec<BackgroundEvent>,
}

impl Tail {
    fn merge(&mut self, batch: &EventBatch) -> Result<Vec<u8>> {
        self.total = self
            .total
            .saturating_add(batch.events.len() as u64)
            .saturating_add(batch.dropped);
        let mut bytes = 64; // JSON envelope and the total
        let mut keep = Vec::new();
        for event in self
            .events
            .iter()
            .chain(&batch.events)
            .rev()
            .take(MAX_EVENTS)
        {
            bytes += serde_json::to_vec(event)
                .map_err(|e| fault(e.to_string()))?
                .len()
                + 1;
            if bytes > MAX_BYTES {
                break;
            }
            keep.push(event.clone());
        }
        keep.reverse();
        self.events = keep;
        serde_json::to_vec(self).map_err(|e| fault(e.to_string()))
    }

    fn digest(&self, name: &str, path: &Path) -> String {
        let skip = self
            .events
            .len()
            .saturating_sub(DEFAULT_INLINE_MAX as usize);
        let latest = self.events[skip..]
            .iter()
            .map(|e| render::fenced(&e.text, 80))
            .collect::<Vec<_>>()
            .join(", ");
        let noun = if self.total == 1 { "event" } else { "events" };
        format!(
            "{name}: {} {noun} ({} dropped from file); latest: {latest}; details: {}",
            self.total,
            self.total - self.events.len() as u64,
            render::caller_text(&path.to_string_lossy())
        )
    }
}

fn key(job: &BackgroundJob) -> Result<(&str, &str)> {
    job.owner
        .as_str()
        .rsplit_once(':')
        .ok_or_else(|| fault("invalid plugin watch owner"))
}

#[tokio::test]
async fn an_idle_prime_gets_one_bounded_fyi_after_thousands_of_events_and_elapsed_periods() {
    use pij_core::config::{AdapterChoice, Adapters, Config};
    use pij_testkit::{FreshStore, fresh_dir};
    let root = fresh_dir("plugin-burst");
    let db = FreshStore::new();
    let config = Config {
        adapters: Adapters {
            registry: AdapterChoice::Real,
            queue: AdapterChoice::Real,
            spine: AdapterChoice::Real,
            ..Default::default()
        },
        store_path: db.path(),
        ..Default::default()
    };
    let services = crate::build_services(&config, &root.join("signals"))
        .await
        .unwrap();
    let seat = SeatDescriptor::new(
        "pij-reader",
        pij_core::model::Harness::Omp,
        root.to_string_lossy(),
    );
    services.registry.put(seat.clone()).await.unwrap();
    let store = services.watchdogs();
    store
        .create_project(&pij_core::orchestration::Project {
            slug: "demo".into(),
            repo: Some(root.display().to_string()),
            description: None,
            plan_path: None,
            prime_id: Some(seat.id.clone()),
            created_at: 1,
            created_by: seat.id.clone(),
        })
        .await
        .unwrap();
    for i in 0..20 {
        let events = (0..250)
            .map(|j| {
                let seq = i * 250 + j;
                BackgroundEvent {
                    seq,
                    ts: seq,
                    text: format!("event-{seq}"),
                    data: None,
                }
            })
            .collect();
        let batch = EventBatch {
            batch_no: i,
            events,
            dropped: 0,
        };
        services
            .background
            .merge_events("demo", "changes", None, &batch)
            .await
            .unwrap();
        store
            .plugin_result(
                "demo",
                "changes",
                1_800_000 * i as i64,
                0,
                &format!("snapshot-{i}"),
                false,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        services.queue.flushable_fyi_count(&seat.id).await.unwrap(),
        0
    );
    let (fyis, _) = services
        .delivery
        .claim_fyis(&seat.id, "hook:omp")
        .await
        .unwrap();
    assert_eq!(fyis.len(), 1);
    let text = &fyis[0].body;
    assert!(
        text.len() < 1024
            && text.contains("5000 events (4872 dropped")
            && text.contains("event-4999")
            && text.contains("snapshot-19")
            && !text.contains("snapshot-18"),
        "{text}"
    );
    let path = root.join("bg").join(format!("{}.json", fyis[0].id));
    let tail: Tail = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(tail.events.len(), 128);
    services
        .background
        .fire_plugin("demo", "changes", "next".into())
        .await
        .unwrap();
    let next = store.pending_fyis(&seat.id).await.unwrap();
    assert_eq!(next.len(), 1);
    assert!(next[0].body.contains("1 event") && !next[0].body.contains("event-4999"));
    store
        .plugin_result("demo", "changes", 40_000_000, 0, "obsolete", false)
        .await
        .unwrap();
    store
        .plugin_result("demo", "changes", 41_000_000, 0, "", false)
        .await
        .unwrap();
    let kept = store.pending_fyis(&seat.id).await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].body, next[0].body);
    // A hook claims the exact slot the next batch has just read.
    let bg = &services.background;
    let stale = bg.store.plugin_tail("demo", "changes").await.unwrap();
    let claimed_path = root.join("bg").join(format!("{}.json", kept[0].id));
    let original = std::fs::read(&claimed_path).unwrap();
    let first = root.join("bg").join(format!("{}.json", fyis[0].id));
    assert!(first.exists());
    let foreign = root.join("bg/plugin-11111111111111111111111111111111.json");
    std::fs::write(&foreign, "not recorded").unwrap();
    services
        .delivery
        .claim_fyis(&seat.id, "hook:omp")
        .await
        .unwrap();
    assert!(!first.exists());
    assert!(foreign.exists());
    let batch = EventBatch {
        batch_no: 2,
        dropped: 0,
        events: vec![BackgroundEvent {
            seq: 2,
            ts: 2,
            text: "racing".into(),
            data: None,
        }],
    };
    bg.merge_from_slot("demo", "changes", None, &batch, stale)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&claimed_path).unwrap(), original);
    let fresh = store.pending_fyis(&seat.id).await.unwrap();
    assert_eq!(fresh.len(), 1);
    assert_ne!(fresh[0].id, kept[0].id);
    assert!(
        fresh[0].body.contains("1 event")
            && fresh[0].body.contains("racing")
            && !fresh[0].body.contains("next")
    );
    let current = root.join("bg").join(format!("{}.json", fresh[0].id));
    assert!(current.exists());
    services
        .delivery
        .claim_fyis(&seat.id, "hook:omp")
        .await
        .unwrap();
    assert!(current.exists() && !claimed_path.exists() && foreign.exists());
    std::fs::remove_dir_all(root).unwrap();
}
impl BackgroundService {
    pub(crate) async fn ensure_watch(&self, watch: &Watch) -> Result<()> {
        let owner = format!("{}:{}", watch.project, watch.name);
        if self.store.plugin_watch(&owner).await?.is_some() {
            return Ok(());
        }
        // A job can finish between the turn's status read and this check.
        let status = self
            .store
            .plugin_store()
            .plugin_status(&watch.project, &watch.name, None)
            .await?;
        if status.watch_retry_ms > now_ms()? as i64
            || status.approval.as_ref() != Some(&watch.digest)
        {
            return Ok(());
        }
        let seat = SeatDescriptor::new(
            owner,
            pij_core::model::Harness::Omp,
            watch.repo.to_string_lossy(),
        );
        let options = CreateOptions {
            events: Some(EventsOptions {
                fyi: true,
                min_interval_ms: 0,
                ..Default::default()
            }),
            ..Default::default()
        };
        self.create_inner(&seat, &watch.name, &watch.digest, options, Some(watch))
            .await?;
        Ok(())
    }

    pub(super) async fn check_watch(&self, job: &BackgroundJob, now: u64) -> Result<()> {
        if job.state != BackgroundState::Running || job.kill_requested {
            return Ok(());
        }
        {
            let mut checks = self.watch_checks.lock().unwrap_or_else(|e| e.into_inner());
            if checks.get(&job.job_id).is_some_and(|at| *at > now) {
                return Ok(());
            }
            checks.insert(job.job_id.clone(), now + 5000);
        }
        let (project, name) = key(job)?;
        let state = self.out_dir.parent().unwrap_or(&self.out_dir);
        if !watch_approved(
            &self.store.plugin_store(),
            state,
            project,
            name,
            &job.command,
        )
        .await?
            && self
                .store
                .plugin_store()
                .renamed_project(project)
                .await?
                .is_none()
        {
            self.store.request_kill(&job.job_id).await?;
        }
        Ok(())
    }

    pub(super) async fn pump_watch(&self, job: &BackgroundJob) -> Result<()> {
        if self.store.event_stats(&job.job_id).await?.pending == 0 {
            return Ok(());
        }
        let (project, name) = key(job)?;
        if let Some(batch) = self.store.cut_batch(&job.job_id).await? {
            self.merge_events(project, name, Some(&job.job_id), &batch)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn finish_watch(&self, job: &BackgroundJob) -> Result<()> {
        self.pump_watch(job).await?;
        self.pump_watch(job).await?; // an open batch from a crash, then its unbatched tail
        self.watch_checks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job.job_id);
        Watch::cleanup(job);
        let (project, name) = key(job)?;
        self.store.finish_plugin_watch(project, name, job).await
    }

    pub(crate) async fn fire_plugin(&self, project: &str, name: &str, text: String) -> Result<()> {
        let _batching = self.events.lock().await;
        let event = BackgroundEvent {
            seq: 1,
            ts: now_ms()?,
            text,
            data: None,
        };
        self.merge_events(
            project,
            name,
            None,
            &EventBatch {
                batch_no: 1,
                events: vec![event],
                dropped: 0,
            },
        )
        .await
    }

    async fn merge_events(
        &self,
        project: &str,
        name: &str,
        source: Option<&str>,
        batch: &EventBatch,
    ) -> Result<()> {
        let slot = self.store.plugin_tail(project, name).await?;
        self.merge_from_slot(project, name, source, batch, slot)
            .await
    }

    async fn merge_from_slot(
        &self,
        project: &str,
        name: &str,
        source: Option<&str>,
        batch: &EventBatch,
        mut slot: Option<(String, Option<String>)>,
    ) -> Result<()> {
        loop {
            let previous = slot.as_ref().map(|(id, _)| id.clone());
            let mut tail = match slot.and_then(|(_, data)| data) {
                Some(data) => {
                    serde_json::from_str::<Tail>(&data).map_err(|e| fault(e.to_string()))?
                }
                None => Tail::default(),
            };
            let mut nonce = [0u8; 16];
            getrandom::fill(&mut nonce).map_err(|e| fault(e.to_string()))?;
            let id = previous
                .clone()
                .unwrap_or_else(|| format!("plugin-{}", hex(&nonce)));
            let path = self.out_dir.join(format!("{id}.json"));
            let events = String::from_utf8(tail.merge(batch)?).map_err(|e| fault(e.to_string()))?;
            let digest = tail.digest(name, &path);
            let temp = self.out_dir.join(format!(".events-{}", hex(&nonce)));
            let content = events.clone();
            let staged = blocking(move || {
                std::fs::create_dir_all(temp.parent().expect("event directory"))
                    .map_err(io_error)?;
                let mut file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&temp)
                    .map_err(io_error)?;
                let staged = Staged(temp);
                file.write_all(content.as_bytes()).map_err(io_error)?;
                Ok(staged)
            })
            .await?;
            if self
                .store
                .hold_plugin_batch(
                    PluginBatch {
                        project: project.into(),
                        name: name.into(),
                        previous,
                        id,
                        digest,
                        events,
                        now: now_ms()? as i64,
                        source: source.map(|s| (s.to_owned(), batch.batch_no as i64)),
                    },
                    move || std::fs::rename(&staged.0, &path).map_err(io_error),
                )
                .await?
            {
                return Ok(());
            }
            slot = self.store.plugin_tail(project, name).await?;
        }
    }
}
