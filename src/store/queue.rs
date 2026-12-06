use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use crate::contracts::{TaskSpec, sha256};

use super::tasks::now_ms;
use super::{Store, TaskStatus, worker_key};

pub(crate) struct Candidate {
    pub id: String,
    pub worker: String,
    pub queued: bool,
}

impl Store {
    pub fn submit(&mut self, project: &str, worker: &str, spec: &TaskSpec) -> Result<TaskStatus> {
        let json = serde_json::to_string(spec)?;
        let hash = sha256(json.as_bytes());
        let worker = worker_key(project, worker);
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("INSERT OR IGNORE INTO workers(id) VALUES (?1)", [&worker])?;
        let id = Uuid::new_v4().to_string();
        let repo = spec
            .repo
            .to_str()
            .context("repository path must be UTF-8")?;
        tx.execute("INSERT INTO tasks (task_id,project_id,worker_id,idempotency_key,spec_hash,spec_json,repo,base_commit,
            status,phase,submitted_at_ms,updated_at_ms) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'queued','queued',?9,?9)
            ON CONFLICT(project_id,idempotency_key) DO NOTHING",
            params![id,project,worker,spec.idempotency_key,hash,json,repo,spec.base_commit,now_ms()])?;
        let (id, existing_worker, existing_hash): (String,String,String) = tx.query_row(
            "SELECT task_id,worker_id,spec_hash FROM tasks WHERE project_id=?1 AND idempotency_key=?2",
            params![project,spec.idempotency_key], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        ensure!(
            existing_worker == worker && existing_hash == hash,
            "idempotency key already belongs to task {id} with a different spec"
        );
        tx.commit()?;
        self.status(&id)
    }

    pub fn candidates(&self) -> Result<Vec<Candidate>> {
        let mut query = self.db.prepare(
            "SELECT t.task_id,t.worker_id,t.phase='queued' FROM tasks t WHERE t.finished_at_ms IS NULL
             AND (t.phase <> 'queued' OR (NOT COALESCE((SELECT paused FROM worker_interventions WHERE worker_id=t.worker_id ORDER BY id DESC LIMIT 1),0)
             AND NOT EXISTS (
                 SELECT 1 FROM tasks other WHERE other.worker_id=t.worker_id AND other.finished_at_ms IS NULL
                 AND (other.phase <> 'queued' OR other.rowid<t.rowid)
             ))) ORDER BY t.phase='queued', t.rowid")?;
        Ok(query
            .query_map([], |row| {
                Ok(Candidate {
                    id: row.get(0)?,
                    worker: row.get(1)?,
                    queued: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn claim_queued(&self, id: &str, limit: usize) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE tasks SET phase='preparing',status='assigned',attention=NULL,reason=NULL,updated_at_ms=?2
            WHERE task_id=?1 AND phase='queued' AND NOT EXISTS (SELECT 1 FROM task_cancellations WHERE task_id=?1)
            AND NOT COALESCE((SELECT paused FROM worker_interventions WHERE worker_id=tasks.worker_id ORDER BY id DESC LIMIT 1),0)
            AND (SELECT count(*) FROM tasks WHERE finished_at_ms IS NULL AND phase<>'queued') < ?3
            AND NOT EXISTS (SELECT 1 FROM tasks other WHERE other.worker_id=tasks.worker_id
             AND other.finished_at_ms IS NULL AND other.phase <> 'queued')",
            params![id,now_ms(),limit])? == 1)
    }

    pub fn stored_spec(&self, id: &str) -> Result<TaskSpec> {
        let json: String =
            self.db
                .query_row("SELECT spec_json FROM tasks WHERE task_id=?1", [id], |r| {
                    r.get(0)
                })?;
        Ok(serde_json::from_str(&json)?)
    }

    pub fn backend_home(&self, namespace: &str) -> Result<Option<std::path::PathBuf>> {
        let exists: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='runtime_backend')",
            [],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        Ok(self
            .db
            .query_row(
                "SELECT codex_home FROM runtime_backend WHERE namespace=?1",
                [namespace],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(Into::into))
    }

    pub fn capacity_counts(&self) -> Result<serde_json::Value> {
        Ok(self.db.query_row(
            "SELECT count(*) FILTER(WHERE phase='queued'),
            count(*) FILTER(WHERE phase='running' AND attention IS NULL),
            count(*) FILTER(WHERE finished_at_ms IS NULL AND phase<>'queued'),
            count(*) FILTER(WHERE finished_at_ms IS NULL AND phase<>'queued' AND
              (phase='settling' OR attention IS NOT NULL)) FROM tasks",
            [],
            |r| {
                Ok(
                    serde_json::json!({"queued":r.get::<_,i64>(0)?,"running":r.get::<_,i64>(1)?,
                "occupied":r.get::<_,i64>(2)?,"held_or_settling":r.get::<_,i64>(3)?}),
                )
            },
        )?)
    }

    pub fn verify_backend(&mut self, namespace: &str, home: &str) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let old: Option<String> = tx
            .query_row(
                "SELECT codex_home FROM runtime_backend WHERE namespace=?1",
                [namespace],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(old) = old {
            ensure!(
                old == home,
                "App Server history home changed for namespace {namespace}"
            );
        } else {
            tx.execute(
                "INSERT INTO runtime_backend VALUES (?1,?2)",
                params![namespace, home],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}
