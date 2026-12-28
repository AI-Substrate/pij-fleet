//! Project-owned schedules and held facts. Never enqueue a delivery here.
use pij_core::error::Result;
use pij_core::model::SeatId;
use sqlx::Row;

use crate::migrate::{begin_write, owned_write, require_current_schema};
use crate::orchestration::{SqliteOrchestration, adapter_error};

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
    pub async fn plugin_projects(&self, seat: &SeatId) -> Result<Vec<(String, String)>> {
        require_current_schema(&self.pool).await?;
        sqlx::query_as(
            "SELECT slug,repo FROM projects JOIN seats ON prime_id=seats.id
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
                return tx.commit().await.map_err(adapter_error);
            }
            if !warning || previous.as_ref()!=Some(&body) {
                sqlx::query("INSERT INTO fyis(id,recipient,sender,body,held_at_ms,state,plugin_project,plugin_name)
                    SELECT 'plugin-'||hex(randomblob(16)),prime_id,'pij-fyi-plugins',?,?,'pending',slug,?
                    FROM projects JOIN seats ON seats.id=prime_id WHERE slug=? AND tombstoned_at IS NULL AND state!='dead'
                    ON CONFLICT(plugin_project,plugin_name) WHERE state='pending' AND plugin_name IS NOT NULL
                    DO UPDATE SET body=excluded.body,held_at_ms=excluded.held_at_ms,recipient=excluded.recipient")
                    .bind(&body).bind(now).bind(&name).bind(&project).execute(&mut *tx).await.map_err(adapter_error)?;
            }
            tx.commit().await.map_err(adapter_error)
        }).await
    }
}
