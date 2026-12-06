use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use super::Store;

pub(crate) struct QueuedReply {
    pub request_id: String,
    pub rpc_id: Value,
    pub result: Value,
}

impl Store {
    pub(super) fn has_human_requests(&self) -> Result<bool> {
        Ok(self.db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='human_requests')", [], |row| row.get(0))?)
    }

    pub fn record_request(
        &self,
        task: &str,
        connection: &str,
        rpc_id: &Value,
        method: &str,
        payload: &Value,
        allowed: bool,
    ) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO human_requests
             (request_id,task_id,connection,rpc_id,method,payload,approval_allowed)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                uuid::Uuid::new_v4().to_string(),
                task,
                connection,
                rpc_id.to_string(),
                method,
                payload.to_string(),
                allowed
            ],
        )?;
        Ok(())
    }

    pub fn list_requests(&self, task: &str, approvals: bool) -> Result<Vec<Value>> {
        self.task(task)?;
        if !self.has_human_requests()? {
            return Ok(Vec::new());
        }
        let mut stmt = self.db.prepare(
            "SELECT request_id,method,payload,state,approval_allowed FROM human_requests
             WHERE task_id=?1 AND (method <> 'item/tool/requestUserInput') = ?2 ORDER BY rowid",
        )?;
        let rows = stmt.query_map(params![task, approvals], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, bool>(4)?,
            ))
        })?;
        let quarantined = self.is_quarantined();
        rows.map(|row| {
            let (id, method, payload, state, allowed) = row?;
            let frozen = quarantined && matches!(state.as_str(),"pending"|"queued"|"sending"|"sent");
            Ok(json!({"request_id":id,"method":method,"params":serde_json::from_str::<Value>(&payload)?,
                "state":if frozen {"restore_quarantine"} else {&state},"accept_allowed":allowed && !frozen}))
        }).collect()
    }

    pub fn queue_reply(
        &self,
        id: &str,
        answers: Option<Value>,
        decision: Option<&str>,
    ) -> Result<Value> {
        let (task, method, payload, allowed): (String, String, String, bool) = self.db.query_row(
            "SELECT task_id,method,payload,approval_allowed FROM human_requests WHERE request_id=?1 AND state='pending'",
            [id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))
        ).optional()?.context("request is unavailable or already answered")?;
        let status = self.task(&task)?.view;
        ensure!(
            self.try_lock_runner(&status.runner_key())?.is_none(),
            "request owner is disconnected"
        );
        let payload: Value = serde_json::from_str(&payload)?;
        let reply = if method == "item/tool/requestUserInput" {
            let answers = answers
                .as_ref()
                .and_then(Value::as_object)
                .context("expected an answers object")?;
            let questions = payload["questions"]
                .as_array()
                .context("invalid question payload")?;
            ensure!(
                questions.len() == answers.len(),
                "answer every question by its ID"
            );
            for question in questions {
                let key = question["id"].as_str().context("missing question ID")?;
                ensure!(
                    question["isSecret"] != true,
                    "secret answers are unsupported"
                );
                let values = answers
                    .get(key)
                    .and_then(|entry| entry["answers"].as_array())
                    .context("missing answer list")?;
                ensure!(values.len() == 1, "provide one answer per question");
                let answer = values[0]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .context("empty or invalid answer")?;
                if let Some(options) = question["options"].as_array()
                    && question["isOther"] != true
                {
                    ensure!(
                        options.iter().any(|o| o["label"] == answer),
                        "answer must match an option label"
                    );
                }
            }
            json!({"answers":answers})
        } else {
            let decision = decision.context("expected an approval decision")?;
            ensure!(
                decision == "decline" || decision == "accept" && allowed,
                "approval exceeds task authorization"
            );
            let decision = if decision == "decline"
                && payload["availableDecisions"]
                    .as_array()
                    .is_some_and(|items| {
                        !items.contains(&json!("decline")) && items.contains(&json!("cancel"))
                    }) {
                "cancel"
            } else {
                decision
            };
            json!({"decision":decision})
        };
        ensure!(self.db.execute(
            "UPDATE human_requests SET state='queued',reply=?2 WHERE request_id=?1 AND state='pending'
             AND EXISTS(SELECT 1 FROM tasks WHERE task_id=?3 AND phase='running')
             AND NOT EXISTS(SELECT 1 FROM task_cancellations WHERE task_id=?3)",
            params![id, reply.to_string(), task],
        )? == 1, "request expired or task is canceling");
        Ok(json!({"request_id":id,"state":"queued"}))
    }

    pub fn next_reply(&self, task: &str, connection: &str) -> Result<Option<QueuedReply>> {
        let row: Option<(String, String, String)> = self.db.query_row(
            "UPDATE human_requests SET state='sending'
             WHERE request_id=(SELECT request_id FROM human_requests WHERE task_id=?1 AND connection=?2
             AND state='queued' AND NOT EXISTS(SELECT 1 FROM task_cancellations WHERE task_id=?1) ORDER BY rowid LIMIT 1)
             RETURNING request_id,rpc_id,reply", params![task,connection],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))
        ).optional()?;
        row.map(|(request_id, rpc, reply)| {
            Ok(QueuedReply {
                request_id,
                rpc_id: serde_json::from_str(&rpc)?,
                result: serde_json::from_str(&reply)?,
            })
        })
        .transpose()
    }

    pub fn mark_reply_sent(&self, id: &str) -> Result<()> {
        self.db.execute(
            "UPDATE human_requests SET state='sent' WHERE request_id=?1 AND state='sending'",
            [id],
        )?;
        Ok(())
    }

    pub fn close_request(&self, connection: &str, rpc_id: &Value) -> Result<()> {
        self.db.execute("UPDATE human_requests SET state=CASE WHEN state='sent' THEN 'sent_closed' ELSE 'closed' END
            WHERE connection=?1 AND rpc_id=?2 AND state IN ('pending','queued','sending','sent')",
            params![connection,rpc_id.to_string()])?;
        Ok(())
    }

    pub fn stale_requests(&self, task: &str) -> Result<()> {
        self.db.execute("UPDATE human_requests SET state=CASE WHEN state='sending' THEN 'delivery_unknown' ELSE 'stale' END
            WHERE task_id=?1 AND state IN ('pending','queued','sending')", [task])?;
        Ok(())
    }
}
