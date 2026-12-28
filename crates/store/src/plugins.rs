//! Project-owned schedules and held facts. Never enqueue a delivery here.
use pij_core::error::Result;
use pij_core::model::SeatId;
use sqlx::Row;

use crate::background::SqliteBackground;
use crate::migrate::{begin_write, owned_write, require_current_schema};
use crate::orchestration::{SqliteOrchestration, adapter_error};

/// A bounded event accumulator, prepared outside the SQLite write lock.
pub struct PluginBatch {
    /// Project slug.
    pub project: String,
    /// Config key.
    pub name: String,
    /// Previously unread FYI, if any. A concurrent claim forces a fresh merge.
    pub previous: Option<String>,
    /// Stable id for this unread slot.
    pub id: String,
    /// Short message to append to any current snapshot.
    pub digest: String,
    /// Full bounded tail and cumulative count as JSON.
    pub events: String,
    /// Time of publication.
    pub now: i64,
    /// A watch's open batch, settled with the hold. Direct fires have none.
    pub source: Option<(String, i64)>,
}

impl SqliteBackground {
    /// Resolve approvals and main checkout from the same database as the job.
    pub fn plugin_store(&self) -> SqliteOrchestration {
        SqliteOrchestration::new(self.pool.clone())
    }

    /// One active watcher per project/plugin, including across service restarts.
    pub async fn plugin_watch(&self, owner: &str) -> Result<Option<String>> {
        require_current_schema(&self.pool).await?;
        sqlx::query_scalar("SELECT job_id FROM background_jobs WHERE owner=? AND job_id GLOB 'watch-*' AND state IN ('queued','running')")
            .bind(owner).fetch_optional(&self.pool).await.map_err(adapter_error)
    }

    /// The unread slot and its event accumulator, not historical deliveries.
    pub async fn plugin_tail(
        &self,
        project: &str,
        name: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        require_current_schema(&self.pool).await?;
        sqlx::query_as("SELECT id,plugin_events FROM fyis WHERE plugin_project=? AND plugin_name=? AND state='pending'")
            .bind(project).bind(name).fetch_optional(&self.pool).await.map_err(adapter_error)
    }

    /// The background service serialises events. A typed claim or scheduled
    /// hold can still race the file write: return false to rebuild in that case.
    pub async fn hold_plugin_batch(&self, b: PluginBatch) -> Result<bool> {
        require_current_schema(&self.pool).await?;
        let pool = self.pool.clone();
        owned_write(async move {
            let mut tx=begin_write(&pool).await?;
            let current:Option<String>=sqlx::query_scalar("SELECT id FROM fyis WHERE plugin_project=? AND plugin_name=? AND state='pending'")
                .bind(&b.project).bind(&b.name).fetch_optional(&mut *tx).await.map_err(adapter_error)?;
            if current!=b.previous {
                tx.rollback().await.map_err(adapter_error)?;
                return Ok(false)
            }
            if let Some((job,batch))=&b.source{
                let changed=sqlx::query("UPDATE bg_events SET state='held' WHERE job_id=? AND batch_no=? AND state='pending'")
                    .bind(job).bind(batch).execute(&mut *tx).await.map_err(adapter_error)?.rows_affected();
                if changed==0 {
                    tx.rollback().await.map_err(adapter_error)?;
                    return Ok(true)
                }
                sqlx::query("UPDATE background_jobs SET last_wake_at=?,open_dropped=0 WHERE job_id=? AND batches=?")
                    .bind(b.now).bind(job).bind(batch).execute(&mut *tx).await.map_err(adapter_error)?;
            }
            sqlx::query("INSERT INTO fyi_plugins(project,name,since_ms,result) VALUES(?,?,?,?)
                         ON CONFLICT(project,name) DO UPDATE SET result=excluded.result")
                .bind(&b.project).bind(&b.name).bind(b.now).bind(&b.digest)
                .execute(&mut *tx).await.map_err(adapter_error)?;
            sqlx::query("INSERT INTO fyis(id,recipient,sender,body,held_at_ms,state,plugin_project,plugin_name,plugin_events,plugin_digest)
                SELECT ?1,coalesce(prime_id,''),'pij-fyi-plugins',?2,?3,'pending',slug,?4,?5,?2 FROM projects WHERE slug=?6
                ON CONFLICT(plugin_project,plugin_name) WHERE state='pending' AND plugin_name IS NOT NULL
                DO UPDATE SET body=coalesce(plugin_snapshot||char(10),'')||excluded.plugin_digest,
                    plugin_digest=excluded.plugin_digest,plugin_events=excluded.plugin_events,held_at_ms=excluded.held_at_ms")
                .bind(&b.id).bind(&b.digest).bind(b.now).bind(&b.name).bind(&b.events).bind(&b.project)
                .execute(&mut *tx).await.map_err(adapter_error)?;
            tx.commit().await.map_err(adapter_error)?;
            Ok(true)
        }).await
    }
}

/// Durable schedule, shared by successive primes.
#[derive(Debug, Default, Clone)]
pub struct Status {
    /// Completed turns since the previous scheduled run.
    pub turns: i64,
    /// Start of the current time window.
    pub since_ms: i64,
    /// Machine-local fingerprint of the approved command.
    pub approval: Option<String>,
    /// Last scheduled report.
    pub result: Option<String>,
    /// Whether this project's one pending report is still waiting.
    pub unread: bool,
    /// Last message claimed by the current prime, never a queued report.
    pub delivered: Option<String>,
    /// Claim time in epoch milliseconds.
    pub delivered_ms: Option<i64>,
}

impl SqliteOrchestration {
    /// A machine designation or legacy role alone never selects a project.
    pub async fn plugin_projects(&self, seat: &SeatId) -> Result<Vec<(String, String, bool)>> {
        require_current_schema(&self.pool).await?;
        sqlx::query_as(
            "SELECT slug,repo,EXISTS(SELECT 1 FROM fyi_plugins
                WHERE project=slug AND name=':config' AND (warning IS NOT NULL OR unread))
            FROM projects JOIN seats ON prime_id=seats.id
            WHERE prime_id=? AND repo IS NOT NULL AND tombstoned_at IS NULL AND state!='dead'",
        )
        .bind(seat.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(adapter_error)
    }

    /// The first completed turn starts the time window. CLI reads never start it.
    pub async fn plugin_status(
        &self,
        project: &str,
        name: &str,
        turn: Option<i64>,
    ) -> Result<Status> {
        require_current_schema(&self.pool).await?;
        let row = if let Some(now) = turn {
            sqlx::query(
                "INSERT INTO fyi_plugins(project,name,turns,since_ms) VALUES(?,?,1,?)
                ON CONFLICT(project,name) DO UPDATE SET turns=turns+1 RETURNING *",
            )
            .bind(project)
            .bind(name)
            .bind(now)
            .fetch_optional(&self.pool)
            .await
        } else {
            sqlx::query("SELECT * FROM fyi_plugins WHERE project=? AND name=?")
                .bind(project)
                .bind(name)
                .fetch_optional(&self.pool)
                .await
        }
        .map_err(adapter_error)?;
        let Some(row) = row else {
            return Ok(Status::default());
        };
        Ok(Status {
            turns: row.get("turns"),
            since_ms: row.get("since_ms"),
            approval: row.get("approval"),
            result: row.get("result"),
            unread: row.get("unread"),
            delivered: row.get("delivered"),
            delivered_ms: row.get("delivered_ms"),
        })
    }

    /// Bind approval to a single project and plugin.
    pub async fn approve_plugin(
        &self,
        project: &str,
        name: &str,
        digest: &str,
        now: i64,
    ) -> Result<()> {
        require_current_schema(&self.pool).await?;
        sqlx::query(
            "INSERT INTO fyi_plugins(project,name,approval,since_ms) VALUES(?,?,?,?)
            ON CONFLICT(project,name) DO UPDATE SET approval=excluded.approval,warning=NULL",
        )
        .bind(project)
        .bind(name)
        .bind(digest)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(adapter_error)?;
        Ok(())
    }

    /// Publish and record the result in the same transaction. Preserve turns
    /// completed while the command ran, and resolve the recipient at commit.
    pub async fn plugin_result(
        &self,
        project: &str,
        name: &str,
        now: i64,
        consumed: i64,
        body: &str,
        warning: bool,
    ) -> Result<()> {
        require_current_schema(&self.pool).await?;
        let (pool, project, name, body) = (
            self.pool.clone(),
            project.to_owned(),
            name.to_owned(),
            body.to_owned(),
        );
        owned_write(async move {
            let mut tx=begin_write(&pool).await?;
            let previous:Option<String>=sqlx::query_scalar("SELECT warning FROM fyi_plugins WHERE project=? AND name=?")
                .bind(&project).bind(&name).fetch_optional(&mut *tx).await.map_err(adapter_error)?.flatten();
            sqlx::query("INSERT INTO fyi_plugins(project,name,since_ms,result,warning) VALUES(?,?,?,?,?)
                ON CONFLICT(project,name) DO UPDATE SET turns=max(0,turns-?),since_ms=excluded.since_ms,
                result=excluded.result,warning=excluded.warning")
                .bind(&project).bind(&name).bind(now).bind(&body).bind(warning.then_some(&body))
                .bind(consumed).execute(&mut *tx).await.map_err(adapter_error)?;
            if body.is_empty(){
                // Silence retracts only the scheduled snapshot. The event
                // digest shares this slot and remains unread until claimed.
                let state:Option<String>=sqlx::query_scalar(
                    "UPDATE fyis SET plugin_snapshot=NULL, body=coalesce(plugin_digest,''),
                     state=CASE WHEN plugin_digest IS NULL THEN 'dropped' ELSE 'pending' END,
                     settled_at_ms=CASE WHEN plugin_digest IS NULL THEN ?3 END,
                     settled_via=CASE WHEN plugin_digest IS NULL THEN 'plugin-silent' END
                     WHERE plugin_project=?1 AND plugin_name=?2 AND state='pending'
                     RETURNING state")
                    .bind(&project).bind(&name).bind(now)
                    .fetch_optional(&mut *tx).await.map_err(adapter_error)?;
                if state.as_deref()==Some("dropped") {
                    sqlx::query("UPDATE fyi_plugins SET unread=0 WHERE project=? AND name=?")
                        .bind(&project).bind(&name).execute(&mut *tx).await.map_err(adapter_error)?;
                }
                return tx.commit().await.map_err(adapter_error);
            }
            if !warning || previous.as_ref()!=Some(&body) {
                sqlx::query("INSERT INTO fyis(id,recipient,sender,body,held_at_ms,state,plugin_project,plugin_name,plugin_snapshot)
                    SELECT 'plugin-'||hex(randomblob(16)),prime_id,'pij-fyi-plugins',?1,?2,'pending',slug,?3,?1
                    FROM projects JOIN seats ON seats.id=prime_id WHERE slug=?4 AND tombstoned_at IS NULL AND state!='dead'
                    ON CONFLICT(plugin_project,plugin_name) WHERE state='pending' AND plugin_name IS NOT NULL
                    DO UPDATE SET body=excluded.body||coalesce(char(10)||plugin_digest,''),
                    plugin_snapshot=excluded.body,held_at_ms=excluded.held_at_ms,recipient=excluded.recipient")
                    .bind(&body).bind(now).bind(&name).bind(&project).execute(&mut *tx).await.map_err(adapter_error)?;
            }
            tx.commit().await.map_err(adapter_error)
        }).await
    }
}
