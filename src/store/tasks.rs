use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::contracts::{FileEdits, Settlement, TaskSpec};

use super::Store;
use super::artifacts::index_artifact;

const TASK_FIELDS: &str = "task_id, status, attention, reason, thread_id, turn_id, native_status,
    submitted_at_ms, started_at_ms, updated_at_ms, finished_at_ms, phase, spec_hash, repo,
    base_commit, settlement_json";

#[derive(Debug, Serialize)]
pub struct TaskStatus {
    pub task_id: String,
    pub status: String,
    pub attention: Vec<String>,
    pub reason: Option<String>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub native_status: Option<String>,
    pub submitted_at_ms: i64,
    pub started_at_ms: Option<i64>,
    pub updated_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub elapsed_ms: Option<i64>,
}

pub struct RecordedTask {
    pub view: TaskStatus,
    pub phase: String,
    pub spec_hash: String,
    pub repo: Option<PathBuf>,
    pub base_commit: String,
    pub settlement_json: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct RecoveryContext {
    pub namespace: String,
    pub codex_home: PathBuf,
    pub workspace: PathBuf,
    pub before: FileEdits,
}

impl Store {
    pub fn by_submission(&self, key: &str) -> Result<Option<RecordedTask>> {
        Ok(self
            .db
            .query_row(
                &format!("SELECT {TASK_FIELDS} FROM tasks WHERE idempotency_key = ?1"),
                [key],
                recorded_task,
            )
            .optional()?)
    }

    pub fn task(&self, task_id: &str) -> Result<RecordedTask> {
        self.db
            .query_row(
                &format!("SELECT {TASK_FIELDS} FROM tasks WHERE task_id = ?1"),
                [task_id],
                recorded_task,
            )
            .optional()?
            .with_context(|| format!("task {task_id} was not found"))
    }

    pub fn status(&self, task_id: &str) -> Result<TaskStatus> {
        let task = self.task(task_id)?;
        if task.view.finished_at_ms.is_some() || !task.view.attention.is_empty() {
            return Ok(task.view);
        }

        if let Ok(lock) = File::open(self.root.join("runner.lock"))
            && lock.try_lock_shared().is_ok()
        {
            let mut current = self.task(task_id)?;
            if current.view.finished_at_ms.is_none() && current.view.attention.is_empty() {
                let attention = match current.phase.as_str() {
                    "creating_thread" => "thread_creation_unknown",
                    "dispatching" => "delivery_unknown",
                    "running" => "execution_unknown",
                    "settling" => "settlement_pending",
                    _ => "runner_stopped",
                };
                current.view.attention.push(attention.to_owned());
                current.view.reason = Some("The foreground runner exited before settlement".into());
            }
            return Ok(current.view);
        }
        Ok(task.view)
    }

    pub fn create_task(&self, spec: &TaskSpec, spec_json: &str, spec_hash: &str) -> Result<String> {
        let active: Option<String> = self
            .db
            .query_row(
                "SELECT task_id FROM tasks WHERE finished_at_ms IS NULL",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(active) = active {
            anyhow::bail!("task {active} is unsettled; inspect it with task status");
        }
        let id = Uuid::new_v4().to_string();
        self.db.execute(
            "INSERT INTO tasks (task_id, idempotency_key, spec_hash, spec_json, base_commit,
             status, phase, submitted_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, 'assigned', 'preparing', ?6, ?6)",
            params![
                id,
                spec.idempotency_key,
                spec_hash,
                spec_json,
                spec.base_commit,
                now_ms(),
            ],
        )?;
        Ok(id)
    }

    pub fn start_thread_creation(&self, task_id: &str, repo: &Path) -> Result<()> {
        let repo = repo.to_str().context("repository path must be UTF-8")?;
        ensure_one(self.db.execute(
            "UPDATE tasks SET phase = 'creating_thread', repo = ?2, updated_at_ms = ?3
             WHERE task_id = ?1 AND phase = 'preparing'",
            params![task_id, repo, now_ms()],
        )?)
    }

    pub fn bind_thread(&self, task_id: &str, thread_id: &str) -> Result<()> {
        ensure_one(self.db.execute(
            "UPDATE tasks SET phase = 'thread_ready', thread_id = ?2, updated_at_ms = ?3
             WHERE task_id = ?1 AND phase = 'creating_thread'",
            params![task_id, thread_id, now_ms()],
        )?)
    }

    pub fn start_dispatch(&mut self, task_id: &str, recovery: &RecoveryContext) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO task_recovery (task_id, context_json) VALUES (?1, ?2)",
            params![task_id, serde_json::to_string(recovery)?],
        )?;
        ensure_one(tx.execute(
            "UPDATE tasks SET phase = 'dispatching', updated_at_ms = ?2
             WHERE task_id = ?1 AND phase = 'thread_ready'",
            params![task_id, now_ms()],
        )?)?;
        Ok(tx.commit()?)
    }

    pub fn recovery_context(&self, task_id: &str) -> Result<Option<RecoveryContext>> {
        let saved: Option<String> = self
            .db
            .query_row(
                "SELECT context_json FROM task_recovery WHERE task_id = ?1",
                [task_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(saved.map(|json| serde_json::from_str(&json)).transpose()?)
    }

    pub fn mark_recovery_observation(
        &self,
        task_id: &str,
        native_status: &str,
        attention: Option<&str>,
        reason: Option<&str>,
    ) -> Result<()> {
        ensure_one(self.db.execute(
            "UPDATE tasks SET native_status = ?2, attention = ?3, reason = ?4, updated_at_ms = ?5
             WHERE task_id = ?1 AND phase = 'running'
             AND (native_status IS NULL OR native_status = 'inProgress' OR native_status = ?2)",
            params![task_id, native_status, attention, reason, now_ms()],
        )?)
    }

    pub fn bind_turn(&self, task_id: &str, turn_id: &str) -> Result<()> {
        ensure_one(self.db.execute(
            "UPDATE tasks SET phase = 'running', status = 'running', turn_id = ?2,
             started_at_ms = ?3, updated_at_ms = ?3
             WHERE task_id = ?1 AND phase = 'dispatching'",
            params![task_id, turn_id, now_ms()],
        )?)
    }

    pub fn begin_settlement(&self, task_id: &str, result: &Settlement) -> Result<()> {
        ensure_one(self.db.execute(
            "UPDATE tasks SET phase = 'settling', native_status = 'completed',
             settlement_json = ?2, updated_at_ms = ?3
             WHERE task_id = ?1 AND phase = 'running'",
            params![task_id, serde_json::to_string(result)?, now_ms()],
        )?)
    }

    pub fn hold(&self, task_id: &str, attention: &str, reason: &str) -> Result<()> {
        ensure_one(self.db.execute(
            "UPDATE tasks SET attention = ?2, reason = ?3, updated_at_ms = ?4
             WHERE task_id = ?1 AND finished_at_ms IS NULL",
            params![task_id, attention, reason, now_ms()],
        )?)
    }

    pub fn fail(&self, task_id: &str, reason: &str, native_status: Option<&str>) -> Result<()> {
        ensure_one(self.db.execute(
            "UPDATE tasks SET phase = 'finished', status = 'failed', reason = ?2,
             native_status = coalesce(?3, native_status), attention = NULL,
             updated_at_ms = ?4, finished_at_ms = ?4, settlement_json = NULL
             WHERE task_id = ?1 AND finished_at_ms IS NULL",
            params![task_id, reason, native_status, now_ms()],
        )?)
    }

    pub fn complete(&mut self, task_id: &str, patch: &[u8], edits: &FileEdits) -> Result<()> {
        let artifacts = [
            self.stage_artifact(task_id, "change_set", patch)?,
            self.stage_artifact(task_id, "help_text", edits.help_text.as_bytes())?,
            self.stage_artifact(task_id, "prompt_text", edits.prompt_text.as_bytes())?,
        ];
        let transaction = self.db.transaction()?;
        for artifact in &artifacts {
            index_artifact(&transaction, artifact)?;
        }
        ensure_one(transaction.execute(
            "UPDATE tasks SET phase = 'finished', status = 'completed', attention = NULL,
             reason = NULL, updated_at_ms = ?2, finished_at_ms = ?2, settlement_json = NULL
             WHERE task_id = ?1 AND phase = 'settling'",
            params![task_id, now_ms()],
        )?)?;
        transaction.commit()?;
        Ok(())
    }
}

fn recorded_task(row: &Row<'_>) -> rusqlite::Result<RecordedTask> {
    let submitted_at_ms: i64 = row.get(7)?;
    let finished_at_ms: Option<i64> = row.get(10)?;
    Ok(RecordedTask {
        view: TaskStatus {
            task_id: row.get(0)?,
            status: row.get(1)?,
            attention: row.get::<_, Option<String>>(2)?.into_iter().collect(),
            reason: row.get(3)?,
            thread_id: row.get(4)?,
            turn_id: row.get(5)?,
            native_status: row.get(6)?,
            submitted_at_ms,
            started_at_ms: row.get(8)?,
            updated_at_ms: row.get(9)?,
            finished_at_ms,
            elapsed_ms: finished_at_ms.map(|end| (end - submitted_at_ms).max(0)),
        },
        phase: row.get(11)?,
        spec_hash: row.get(12)?,
        repo: row.get::<_, Option<String>>(13)?.map(PathBuf::from),
        base_commit: row.get(14)?,
        settlement_json: row.get(15)?,
    })
}

fn ensure_one(changed: usize) -> Result<()> {
    ensure!(
        changed == 1,
        "task changed before its state could be recorded"
    );
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
