use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use uuid::Uuid;

use crate::contracts::{sha256, validate_text};

use super::{
    Store,
    artifacts::{artifact_id, index_artifact},
};

#[derive(Serialize)]
pub(crate) struct SteerAction {
    pub action_id: String,
    pub turn_id: String,
    pub artifact_id: String,
    pub state: String,
}

fn action(row: &rusqlite::Row<'_>) -> rusqlite::Result<SteerAction> {
    Ok(SteerAction {
        action_id: row.get(0)?,
        turn_id: row.get(1)?,
        artifact_id: row.get(2)?,
        state: row.get(3)?,
    })
}

impl Store {
    pub fn enqueue_steer(
        &mut self,
        task: &str,
        turn: &str,
        key: &str,
        input: &str,
    ) -> Result<SteerAction> {
        validate_text(input, "steer input")?;
        ensure!(
            !key.is_empty() && key.len() <= 128 && !key.chars().any(char::is_control),
            "invalid idempotency key"
        );
        let saved = self.task(task)?;
        let expected_artifact = artifact_id(task, "steer_input", &sha256(input.as_bytes()));
        let previous = self.db.query_row("SELECT action_id,turn_id,artifact_id,state FROM steer_actions WHERE task_id=?1 AND action_key=?2",
            params![task,key], action).optional()?;
        if let Some(previous) = previous {
            ensure!(
                previous.turn_id == turn && previous.artifact_id == expected_artifact,
                "steer idempotency conflict"
            );
            return Ok(previous);
        }
        ensure!(
            saved.view.turn_id.as_deref() == Some(turn),
            "expected turn is not the current turn"
        );
        ensure!(
            saved.phase == "running",
            "the expected turn is no longer accepting input"
        );
        let artifact = self.stage_artifact(task, "steer_input", input.as_bytes())?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous = tx.query_row("SELECT action_id,turn_id,artifact_id,state FROM steer_actions WHERE task_id=?1 AND action_key=?2",
            params![task,key], action).optional()?;
        if let Some(previous) = previous {
            ensure!(
                previous.turn_id == turn && previous.artifact_id == expected_artifact,
                "steer idempotency conflict"
            );
            return Ok(previous);
        }
        let allowed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE task_id=?1 AND turn_id=?2 AND phase='running'
              AND (native_status IS NULL OR native_status='inProgress') AND NOT EXISTS
              (SELECT 1 FROM task_cancellations WHERE task_id=?1))",
            params![task, turn],
            |r| r.get(0),
        )?;
        ensure!(allowed, "the expected turn is no longer accepting input");
        index_artifact(&tx, &artifact)?;
        let action = SteerAction {
            action_id: Uuid::new_v4().to_string(),
            turn_id: turn.into(),
            artifact_id: artifact.artifact_id,
            state: "queued".into(),
        };
        tx.execute(
            "INSERT INTO steer_actions VALUES (?1,?2,?3,?4,?5,'queued')",
            params![action.action_id, task, key, turn, action.artifact_id],
        )?;
        tx.commit()?;
        Ok(action)
    }

    pub fn claim_steer(&self, task: &str, turn: &str) -> Result<Option<SteerAction>> {
        Ok(self.db.query_row(
            "UPDATE steer_actions SET state='sending' WHERE action_id=(SELECT action_id FROM steer_actions
             WHERE task_id=?1 AND turn_id=?2 AND state='queued' AND NOT EXISTS
             (SELECT 1 FROM task_cancellations WHERE task_id=?1) ORDER BY rowid LIMIT 1)
             RETURNING action_id,turn_id,artifact_id,state",params![task,turn],action).optional()?)
    }

    pub fn mark_steer(&self, id: &str, state: &str) -> Result<()> {
        self.db.execute("UPDATE steer_actions SET state=?2 WHERE action_id=?1 AND state IN ('sending','delivery_unknown')",params![id,state])?;
        Ok(())
    }

    pub fn reconcile_controls(&self, task: &str, turn: &serde_json::Value) -> Result<()> {
        if let Some(items) = turn["items"].as_array() {
            for input in items.iter().filter(|value| value["type"] == "userMessage") {
                if let Some(id) = input["clientId"].as_str() {
                    self.db.execute("UPDATE steer_actions SET state='acknowledged' WHERE task_id=?1 AND action_id=?2
                        AND turn_id=?3 AND state IN ('sending','delivery_unknown')",params![task,id,turn["id"].as_str()])?;
                }
            }
        }
        Ok(())
    }

    pub fn close_steers(&self, task: &str, terminal: bool) -> Result<()> {
        self.db.execute("UPDATE steer_actions SET state=CASE WHEN state='sending' THEN 'delivery_unknown' ELSE 'expired' END
          WHERE task_id=?1 AND (state='sending' OR (?2 AND state='queued'))",params![task,terminal])?;
        Ok(())
    }

    pub fn steers(&self, task: &str) -> Result<Vec<SteerAction>> {
        let exists: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='steer_actions')",
            [],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(Vec::new());
        }
        let mut stmt=self.db.prepare("SELECT action_id,turn_id,artifact_id,state FROM steer_actions WHERE task_id=?1 ORDER BY rowid")?;
        Ok(stmt
            .query_map([task], action)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn dispatch_identity(&self, task: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT client_message_id FROM dispatch_identities WHERE task_id=?1",
                [task],
                |r| r.get(0),
            )
            .optional()?)
    }
}

impl Store {
    pub fn reclaim_state(&self, id: &str) -> Result<(Option<i64>, Option<i64>)> {
        let exists: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='workspace_reclaims')",
            [],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok((None, None));
        }
        Ok(self
            .db
            .query_row(
                "SELECT requested_at_ms,removed_at_ms FROM workspace_reclaims WHERE task_id=?1",
                [id],
                |r| Ok((Some(r.get(0)?), r.get(1)?)),
            )
            .optional()?
            .unwrap_or_default())
    }

    pub fn request_reclaim(&self, id: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO workspace_reclaims(task_id,requested_at_ms) VALUES (?1,?2)",
            params![id, super::tasks::now_ms()],
        )?;
        Ok(())
    }

    pub fn finish_reclaim(&self, id: &str) -> Result<()> {
        self.db.execute("UPDATE workspace_reclaims SET removed_at_ms=?2 WHERE task_id=?1 AND removed_at_ms IS NULL",
            params![id,super::tasks::now_ms()])?;
        Ok(())
    }
}

impl Store {
    pub fn record_repo_capture(&self, id: &str, digest: &str) -> Result<bool> {
        self.db.execute(
            "INSERT OR IGNORE INTO repo_captures VALUES(?1,?2)",
            params![id, digest],
        )?;
        let saved: String = self.db.query_row(
            "SELECT sha256 FROM repo_captures WHERE task_id=?1",
            [id],
            |r| r.get(0),
        )?;
        Ok(saved == digest)
    }

    pub fn worker_intervention(
        &mut self,
        project: &str,
        worker: &str,
        paused: bool,
        reason: &str,
    ) -> Result<serde_json::Value> {
        ensure!(
            super::valid_id(project) && super::valid_id(worker),
            "invalid project or worker ID"
        );
        validate_text(reason, "reason")?;
        let key = super::worker_key(project, worker);
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let registered: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workers WHERE id=?1)",
            [&key],
            |r| r.get(0),
        )?;
        ensure!(registered, "worker is not registered in this project");
        tx.execute("INSERT INTO worker_interventions(worker_id,paused,reason,recorded_at_ms) VALUES (?1,?2,?3,?4)",
            params![key,paused,reason,super::tasks::now_ms()])?;
        tx.commit()?;
        Ok(
            serde_json::json!({"project_id":project,"worker_id":worker,"paused":paused,"reason":reason}),
        )
    }

    pub(super) fn worker_pause_reason(&self, key: &str) -> Result<Option<String>> {
        let exists: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='worker_interventions')",
            [],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        Ok(self.db.query_row("SELECT CASE WHEN paused THEN reason END FROM worker_interventions WHERE worker_id=?1 ORDER BY id DESC LIMIT 1",[key],|r|r.get(0))
            .optional()?.flatten())
    }
}
