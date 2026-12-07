use anyhow::{Context, Result, ensure};
use rusqlite::{params, params_from_iter, types::Value as SqlValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::contracts::sha256;

use super::tasks::recorded_task;
use super::{Store, valid_id, worker_key};

#[derive(Serialize)]
pub(crate) struct TaskFilters {
    project: String,
    query: Option<String>,
    status: Vec<String>,
    worker: Option<String>,
    from: Option<i64>,
    before: Option<i64>,
}

#[derive(Deserialize, Serialize)]
struct Cursor {
    filter: String,
    submitted: i64,
    id: String,
}

impl TaskFilters {
    pub fn new(
        project: String,
        query: Option<String>,
        mut status: Vec<String>,
        worker: Option<String>,
        from: Option<i64>,
        before: Option<i64>,
    ) -> Result<Self> {
        ensure!(
            valid_id(&project) && worker.as_deref().is_none_or(valid_id),
            "invalid project or worker ID"
        );
        ensure!(
            status.iter().all(|value| matches!(
                value.as_str(),
                "queued" | "assigned" | "running" | "completed" | "failed" | "canceled"
            )),
            "unknown task status filter"
        );
        ensure!(
            from.zip(before).is_none_or(|(a, b)| a <= b),
            "invalid submission time range"
        );
        let query = query
            .map(|query| query.trim().to_ascii_lowercase())
            .filter(|query| !query.is_empty());
        ensure!(
            query.as_ref().is_none_or(|query| query.len() <= 1024),
            "search query is too long"
        );
        status.sort();
        status.dedup();
        Ok(Self {
            project,
            query,
            status,
            worker,
            from,
            before,
        })
    }
}

impl Store {
    pub fn list_tasks(
        &self,
        filters: &TaskFilters,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<Value> {
        let snapshot = self.db.unchecked_transaction()?;
        let filter = sha256(&serde_json::to_vec(filters)?);
        let cursor: Option<Cursor> = cursor
            .map(|cursor| serde_json::from_str(cursor).context("invalid task cursor"))
            .transpose()?;
        ensure!(
            cursor.as_ref().is_none_or(|cursor| cursor.filter == filter),
            "cursor belongs to different task filters"
        );
        let mut sql = format!(
            "WITH visible AS (SELECT {}, json_extract(spec_json,'$.goal') AS goal,
             json_extract(spec_json,'$.scope') AS scope FROM tasks)
             SELECT * FROM visible WHERE project_id=? AND
             (? IS NULL OR instr(lower(task_id),?)>0 OR instr(lower(coalesce(goal,'')),?)>0 OR instr(lower(coalesce(scope,'')),?)>0)
             AND (? IS NULL OR worker_key=?) AND (? IS NULL OR submitted_at_ms>=?) AND (? IS NULL OR submitted_at_ms<?)",
            self.task_fields()?
        );
        let worker = filters
            .worker
            .as_ref()
            .map(|worker| worker_key(&filters.project, worker));
        let mut values: Vec<SqlValue> = vec![
            filters.project.clone().into(),
            filters.query.clone().into(),
            filters.query.clone().into(),
            filters.query.clone().into(),
            filters.query.clone().into(),
            worker.clone().into(),
            worker.into(),
            filters.from.into(),
            filters.from.into(),
            filters.before.into(),
            filters.before.into(),
        ];
        if !filters.status.is_empty() {
            sql.push_str(" AND status IN (");
            sql.push_str(&vec!["?"; filters.status.len()].join(","));
            sql.push(')');
            values.extend(filters.status.iter().cloned().map(SqlValue::from));
        }
        if let Some(cursor) = cursor {
            sql.push_str(" AND (submitted_at_ms,task_id)<(?,?)");
            values.extend([cursor.submitted.into(), cursor.id.into()]);
        }
        sql.push_str(" ORDER BY submitted_at_ms DESC,task_id DESC LIMIT ?");
        values.push(i64::from(limit + 1).into());
        let mut stmt = self.db.prepare(&sql)?;
        let mut tasks = stmt
            .query_map(params_from_iter(values), |row| {
                Ok((
                    recorded_task(row)?.view,
                    row.get::<_, Option<String>>(19)?,
                    row.get::<_, Option<String>>(20)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_next = tasks.len() > limit as usize;
        if has_next {
            tasks.pop();
        }
        let next_cursor = tasks
            .last()
            .filter(|_| has_next)
            .map(|(task, _, _)| {
                serde_json::to_string(&Cursor {
                    filter,
                    submitted: task.submitted_at_ms,
                    id: task.task_id.clone(),
                })
            })
            .transpose()?;
        let items: Vec<_> = tasks
            .into_iter()
            .map(|(task, goal, scope)| {
                let mut value = json!(self.status(&task.task_id)?);
                value["goal"] = json!(goal);
                value["scope"] = json!(scope);
                Ok(value)
            })
            .collect::<Result<_>>()?;
        drop(stmt);
        snapshot.commit()?;
        Ok(json!({"items":items,"next_cursor":next_cursor}))
    }

    pub fn execution(&self, id: &str) -> Result<Value> {
        let snapshot = self.db.unchecked_transaction()?;
        let task = self.task(id)?;
        let spec: String = snapshot.query_row(
            "SELECT spec_json FROM tasks WHERE task_id=?1",
            [id],
            |row| row.get(0),
        )?;
        let spec: Value = serde_json::from_str(&spec)?;
        let input_artifacts = [
            &spec["input_changeset"],
            &spec["evaluation"],
            &spec["review"],
        ]
        .into_iter()
        .filter_map(Value::as_str)
        .map(|id| json!({"artifact_id":id}))
        .chain(
            spec["selected_choice"]["artifact_id"]
                .as_str()
                .map(|id| json!({"artifact_id":id})),
        )
        .collect::<Vec<_>>();
        let status = self.status(id)?;
        let mut result = json!({"task":status,"phase":task.phase,"repository":task.repo,
            "base_commit":task.base_commit,"mode":spec["mode"].as_str().unwrap_or("cli_rsi"),"write_paths":spec["write_paths"],"goal":spec["goal"],"scope":spec["scope"],
            "input_artifacts":input_artifacts,"output_artifacts":self.artifacts(id)?,
            "steer_actions":self.steers(id)?,"input_requests":self.list_requests(id,false)?,"approvals":self.list_requests(id,true)?});
        let has_recovery: bool = snapshot.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='task_recovery')",
            [], |row| row.get(0),
        )?;
        if has_recovery && let Some(context) = self.recovery_context(id)? {
            if let Some(profile) = context.codex_profile {
                result["codex_profile"] = profile;
            }
            if let Some(policy) = context.execution_policy {
                result["execution_policy"] = policy.report();
            }
        }
        snapshot.commit()?;
        Ok(result)
    }

    pub(super) fn waiting_for_human(&self, id: &str) -> Result<Vec<String>> {
        if !self.has_human_requests()? {
            return Ok(Vec::new());
        }
        let mut stmt = self.db.prepare(
            "SELECT DISTINCT CASE WHEN method='item/tool/requestUserInput' THEN 'waiting_user_input'
             ELSE 'waiting_approval' END FROM human_requests WHERE task_id=?1 AND state IN('pending','queued')
             AND (method <> 'item/tool/requestUserInput' OR json_extract(payload,'$.isBlocking')=1)
             ORDER BY 1")?;
        Ok(stmt
            .query_map(params![id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
}
