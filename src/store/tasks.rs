use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::contracts::{FileEdits, Settlement, TaskSpec};

use super::artifacts::index_artifact;
use super::{Store, worker_lock_name};

const TASK_FIELDS: &str = "task_id, status, attention, reason, thread_id, turn_id, native_status,
    submitted_at_ms, started_at_ms, updated_at_ms, finished_at_ms, phase, spec_hash, repo,
    base_commit, settlement_json";

#[derive(Debug, Serialize)]
pub struct TaskStatus {
    pub task_id: String,
    pub worker_id: String,
    pub project_id: String,
    pub reason_code: Option<&'static str>,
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

impl TaskStatus {
    pub fn runner_key(&self) -> String {
        super::worker_key(&self.project_id, &self.worker_id)
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<FileEdits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_before: Option<crate::workspace::RepoSnapshot>,
    #[serde(default)]
    pub writer: bool,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_profile: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_policy: Option<crate::config::ExecutionPolicy>,
}

impl Store {
    pub(super) fn task_fields(&self) -> Result<String> {
        let migrated: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name = 'worker_id')",
            [],
            |row| row.get(0),
        )?;
        let projects: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tasks') WHERE name = 'project_id')",
            [],
            |row| row.get(0),
        )?;
        let project = if projects { "project_id" } else { "'default'" };
        let worker = if migrated { "worker_id" } else { "'default'" };
        let has_cancellation: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'task_cancellations')",
            [],
            |row| row.get(0),
        )?;
        if has_cancellation {
            let fields = TASK_FIELDS.replacen("status", "CASE WHEN EXISTS(SELECT 1 FROM task_cancellations c WHERE c.task_id = tasks.task_id AND c.confirmed = 1) THEN 'canceled' ELSE status END AS status", 1);
            Ok(format!(
                "{fields}, {worker} AS worker_key, EXISTS(SELECT 1 FROM task_cancellations c WHERE c.task_id = tasks.task_id AND c.confirmed = 0), {project} AS project_id"
            ))
        } else {
            Ok(format!(
                "{TASK_FIELDS}, {worker} AS worker_key, 0, {project} AS project_id"
            ))
        }
    }

    pub fn by_submission(&self, project: &str, key: &str) -> Result<Option<RecordedTask>> {
        Ok(self
            .db
            .query_row(
                &format!(
                    "SELECT {} FROM tasks WHERE project_id = ?1 AND idempotency_key = ?2",
                    self.task_fields()?
                ),
                [project, key],
                recorded_task,
            )
            .optional()?)
    }

    pub fn task(&self, task_id: &str) -> Result<RecordedTask> {
        self.db
            .query_row(
                &format!(
                    "SELECT {} FROM tasks WHERE task_id = ?1",
                    self.task_fields()?
                ),
                [task_id],
                recorded_task,
            )
            .optional()?
            .with_context(|| format!("task {task_id} was not found"))
    }

    pub fn status(&self, task_id: &str) -> Result<TaskStatus> {
        let mut task = self.task(task_id)?;
        if self.is_quarantined() && task.view.finished_at_ms.is_none() {
            task.view.attention.push("restore_quarantine".to_owned());
            return Ok(task.view);
        }
        if task.phase == "queued"
            && let Some(reason) = self.worker_pause_reason(&task.view.runner_key())?
        {
            task.view.attention.push("worker_paused".into());
            task.view.reason.get_or_insert(reason);
        }
        if task.view.finished_at_ms.is_some()
            || task.phase == "queued"
            || !task.view.attention.is_empty()
        {
            return Ok(task.view);
        }

        if let Ok(lock) = File::open(self.root.join(worker_lock_name(&task.view.runner_key())?))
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
                current.view.reason = Some("The task runner exited before settlement".into());
            }
            return Ok(current.view);
        }
        task.view.attention.extend(self.waiting_for_human(task_id)?);
        Ok(task.view)
    }

    pub fn create_task(
        &self,
        spec: &TaskSpec,
        spec_json: &str,
        spec_hash: &str,
        worker: &str,
    ) -> Result<String> {
        let registered: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM workers WHERE id = ?1)",
            [worker],
            |r| r.get(0),
        )?;
        ensure!(registered, "worker {worker} is not configured");
        let active: Option<String> = self
            .db
            .query_row(
                "SELECT task_id FROM tasks WHERE worker_id = ?1 AND finished_at_ms IS NULL AND phase <> 'queued'",
                [worker],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(active) = active {
            anyhow::bail!("task {active} is unsettled; inspect it with task status");
        }
        let id = Uuid::new_v4().to_string();
        self.db.execute(
            "INSERT INTO tasks (task_id, idempotency_key, spec_hash, spec_json, base_commit,
             status, phase, submitted_at_ms, updated_at_ms, worker_id)
             VALUES (?1, ?2, ?3, ?4, ?5, 'assigned', 'preparing', ?6, ?6, ?7)",
            params![
                id,
                spec.idempotency_key,
                spec_hash,
                spec_json,
                spec.base_commit,
                now_ms(),
                worker,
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

    pub fn start_dispatch(
        &mut self,
        task_id: &str,
        recovery: &RecoveryContext,
        client_message_id: &str,
    ) -> Result<bool> {
        let tx = self.db.transaction()?;
        let changed = tx.execute(
            "UPDATE tasks SET phase = 'dispatching', updated_at_ms = ?2
             WHERE task_id = ?1 AND phase = 'thread_ready'
             AND NOT EXISTS (SELECT 1 FROM task_cancellations WHERE task_id = ?1)",
            params![task_id, now_ms()],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO task_recovery (task_id, context_json) VALUES (?1, ?2)",
            params![task_id, serde_json::to_string(recovery)?],
        )?;
        tx.execute(
            "INSERT INTO dispatch_identities VALUES (?1, ?2)",
            params![task_id, client_message_id],
        )?;
        tx.commit()?;
        Ok(true)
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

    pub fn begin_settlement(&self, task_id: &str, result: &Settlement) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE tasks SET phase = 'settling', native_status = 'completed',
             settlement_json = ?2, updated_at_ms = ?3
             WHERE task_id = ?1 AND phase = 'running'
             AND NOT EXISTS (SELECT 1 FROM task_cancellations WHERE task_id = ?1)",
            params![task_id, serde_json::to_string(result)?, now_ms()],
        )? == 1)
    }

    pub fn abandon_preparation(&self, id: &str) -> Result<()> {
        ensure_one(self.db.execute(
            "UPDATE tasks SET status='failed',phase='finished',attention=NULL,
            reason='Preparation explicitly abandoned',updated_at_ms=?2,finished_at_ms=?2
            WHERE task_id=?1 AND phase IN ('creating_thread','thread_ready') AND turn_id IS NULL
              AND NOT EXISTS(SELECT 1 FROM dispatch_identities WHERE task_id=?1)
              AND NOT EXISTS(SELECT 1 FROM task_recovery WHERE task_id=?1)",
            params![id, now_ms()],
        )?)
    }

    pub fn request_cancel(&mut self, task_id: &str) -> Result<TaskStatus> {
        self.task(task_id)?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO task_cancellations (task_id, requested_at_ms)
             SELECT task_id, ?2 FROM tasks WHERE task_id = ?1
             AND finished_at_ms IS NULL AND phase <> 'settling'",
            params![task_id, now_ms()],
        )?;
        let now = now_ms();
        let canceled = tx.execute(
            "UPDATE tasks SET phase='finished',status='failed',reason='Canceled by caller',
                finished_at_ms=?2,updated_at_ms=?2 WHERE task_id=?1 AND phase='queued'
                AND EXISTS(SELECT 1 FROM task_cancellations WHERE task_id=?1)",
            params![task_id, now],
        )?;
        if canceled == 1 {
            tx.execute(
                "UPDATE task_cancellations SET confirmed=1 WHERE task_id=?1",
                [task_id],
            )?;
        }
        tx.commit()?;
        Ok(self.task(task_id)?.view)
    }

    pub fn cancellation_requested(&self, task_id: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_cancellations WHERE task_id = ?1 AND confirmed = 0)",
            [task_id],
            |row| row.get(0),
        )?)
    }

    /// Remember the attempt before sending the interrupt across the socket.
    pub fn claim_interrupt(&self, task_id: &str) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE task_cancellations SET interrupt_started = 1
             WHERE task_id = ?1 AND confirmed = 0 AND interrupt_started = 0",
            [task_id],
        )? == 1)
    }

    pub fn finish_cancellation(
        &mut self,
        task_id: &str,
        native_status: Option<&str>,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_one(tx.execute(
            "UPDATE task_cancellations SET confirmed = 1 WHERE task_id = ?1 AND confirmed = 0",
            [task_id],
        )?)?;
        ensure_one(tx.execute(
            "UPDATE tasks SET phase = 'finished', status = 'failed', native_status = ?2,
             attention = NULL, reason = 'Canceled by caller', updated_at_ms = ?3, finished_at_ms = ?3
             WHERE task_id = ?1 AND finished_at_ms IS NULL AND phase <> 'settling'",
            params![task_id, native_status, now_ms()],
        )?)?;
        tx.commit()?;
        Ok(())
    }

    pub fn hold(&self, task_id: &str, attention: &str, reason: &str) -> Result<()> {
        ensure_one(self.db.execute(
            "UPDATE tasks SET attention = ?2, reason = ?3, updated_at_ms = ?4
             WHERE task_id = ?1 AND finished_at_ms IS NULL",
            params![task_id, attention, reason, now_ms()],
        )?)
    }

    pub fn retry_interrupt(&self, task_id: &str) -> Result<()> {
        self.db.execute(
            "UPDATE task_cancellations SET interrupt_started=0 WHERE task_id=?1 AND confirmed=0",
            [task_id],
        )?;
        Ok(())
    }

    pub fn fail(&mut self, task_id: &str, reason: &str, native_status: Option<&str>) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let canceled = tx.execute(
            "UPDATE task_cancellations SET confirmed=1 WHERE task_id=?1 AND confirmed=0",
            [task_id],
        )? == 1;
        let reason = if canceled {
            "Canceled by caller"
        } else {
            reason
        };
        ensure_one(tx.execute(
            "UPDATE tasks SET phase = 'finished', status = 'failed', reason = ?2,
             native_status = coalesce(?3, native_status), attention = NULL,
             updated_at_ms = ?4, finished_at_ms = ?4, settlement_json = NULL
             WHERE task_id = ?1 AND finished_at_ms IS NULL",
            params![task_id, reason, native_status, now_ms()],
        )?)?;
        tx.commit()?;
        Ok(())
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

pub(super) fn recorded_task(row: &Row<'_>) -> rusqlite::Result<RecordedTask> {
    let submitted_at_ms: i64 = row.get(7)?;
    let finished_at_ms: Option<i64> = row.get(10)?;
    let mut attention: Vec<String> = row.get::<_, Option<String>>(2)?.into_iter().collect();
    if row.get::<_, bool>(17)? && finished_at_ms.is_none() {
        attention.push("cancel_requested".into());
    }
    let project_id: String = row.get(18)?;
    let worker_key: String = row.get(16)?;
    let worker_id = worker_key
        .split_once('.')
        .map_or(worker_key.as_str(), |(_, worker)| worker)
        .to_owned();
    let status: String = row.get(1)?;
    let native_status: Option<String> = row.get(6)?;
    let reason: Option<String> = row.get(3)?;
    let reason_code = match (status.as_str(), native_status.as_deref()) {
        ("failed", None) if reason.as_deref() == Some("Preparation explicitly abandoned") => {
            Some("preparation_abandoned")
        }
        ("canceled", _) => Some("canceled_by_request"),
        ("failed", Some("failed")) => Some("native_failed"),
        ("failed", Some("interrupted")) => Some("native_interrupted"),
        ("failed", Some("completed")) => Some("required_artifact_invalid"),
        ("failed", _) => Some("execution_failed"),
        _ => None,
    };
    Ok(RecordedTask {
        view: TaskStatus {
            task_id: row.get(0)?,
            worker_id,
            project_id,
            reason_code,
            status,
            attention,
            reason,
            thread_id: row.get(4)?,
            turn_id: row.get(5)?,
            native_status,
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

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn cancel_and_settlement_have_one_transactional_winner() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("state")).unwrap();
        let edits = || FileEdits {
            help_text: "help".into(),
            prompt_text: "prompt".into(),
        };
        let captured = Settlement {
            before: edits(),
            edits: edits(),
            writer: true,
        };
        for cancel_first in [true, false] {
            let worker = if cancel_first { "default" } else { "second" };
            store.register_worker(worker).unwrap();
            let spec = TaskSpec {
                idempotency_key: worker.into(),
                writer: true,
                interactive: false,
                goal: "test".into(),
                scope: None,
                choices: false,
                mode: Default::default(),
                write_paths: Vec::new(),
                context_paths: Vec::new(),
                review: None,
                selected_choice: None,
                repo: "/tmp".into(),
                base_commit: "1".repeat(40),
                input_changeset: None,
                evaluation: None,
            };
            let task = store.create_task(&spec, "{}", worker, worker).unwrap();
            store
                .db
                .execute("UPDATE tasks SET phase='running' WHERE task_id=?1", [&task])
                .unwrap();
            if cancel_first {
                store.request_cancel(&task).unwrap();
                assert!(!store.begin_settlement(&task, &captured).unwrap());
                store.finish_cancellation(&task, Some("completed")).unwrap();
                assert_eq!(store.task(&task).unwrap().view.status, "canceled");
            } else {
                assert!(store.begin_settlement(&task, &captured).unwrap());
                store.request_cancel(&task).unwrap();
                assert!(!store.cancellation_requested(&task).unwrap());

                let rpc_id = serde_json::json!(42);
                let method = "item/tool/requestUserInput";
                let payload = serde_json::json!({});
                store
                    .record_request(&task, "old-connection", &rpc_id, method, &payload, false)
                    .unwrap();
                store.stale_requests(&task).unwrap();
                let stale = store.list_requests(&task, false).unwrap();
                assert_eq!(stale[0]["state"], "stale");
                store
                    .record_request(&task, "new-connection", &rpc_id, method, &payload, false)
                    .unwrap();
                let requests = store.list_requests(&task, false).unwrap();
                assert_ne!(requests[0]["request_id"], requests[1]["request_id"]);
                assert_eq!(requests[1]["state"], "pending");
            }
        }
    }
}
