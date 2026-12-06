use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};

use crate::codex::Codex;
use crate::config::Config;
use crate::store::{Store, execution_mode};

use super::{execute, private_socket, recover, settle_unsent_cancel};

pub(crate) async fn serve(state: &Path, config: Config) -> Result<()> {
    let store = Store::open(state)?;
    let _lease = execution_mode(store.root(), true)?;
    let config = Arc::new(config);
    let limit = config.runtime.max_active_executions;
    let mut jobs = JoinSet::new();
    let mut workers = HashSet::new();
    let mut retry_after = HashMap::new();
    let mut ticks = tokio::time::interval(Duration::from_millis(150));

    loop {
        tokio::select! {
            _ = ticks.tick() => {
                let candidates = store.candidates()?;
                let now = Instant::now();
                retry_after.retain(|_, retry| *retry > now);
                let mut occupied = candidates.iter().filter(|candidate| !candidate.queued).count();
                for candidate in candidates {
                    if jobs.len() >= limit { break; }
                    if workers.contains(&candidate.worker) || retry_after.contains_key(&candidate.id)
                        || (candidate.queued && occupied >= limit) {
                        continue;
                    }
                    if candidate.queued { occupied += 1; }
                    workers.insert(candidate.worker.clone());
                    let config = Arc::clone(&config);
                    let state = store.root().to_owned();
                    jobs.spawn_local(async move {
                        let result = drive(&state, &config, &candidate.id).await;
                        (candidate.id, candidate.worker, result)
                    });
                }
            }
            Some(result) = jobs.join_next() => {
                let (id, worker, result) = result.context("task runner stopped unexpectedly")?;
                workers.remove(&worker);
                let backoff = if let Err(error) = result {
                    eprintln!("task {id}: {error:#}");
                    Duration::from_secs(2)
                } else {
                    Duration::from_secs(1)
                };
                retry_after.insert(id, Instant::now() + backoff);
            }
        }
    }
}

async fn drive(state: &Path, config: &Config, id: &str) -> Result<()> {
    let mut store = Store::open_existing(state)?;
    let task = store.task(id)?;
    if task.view.finished_at_ms.is_some() {
        return Ok(());
    }
    let socket = &config.app_server.socket_path;
    let namespace = &config.app_server.history_namespace;
    let turn_timeout = Duration::from_secs(config.runtime.timeout_seconds);
    let can_restart_preparation = task.phase == "preparing"
        && matches!(std::fs::symlink_metadata(state.join("worktrees").join(id)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    if task.phase != "queued" && !can_restart_preparation {
        recover(&mut store, id, socket, namespace, turn_timeout).await?;
        return Ok(());
    }

    let Some(_worker) = store.try_lock_runner(&task.view.runner_key())? else {
        return Ok(());
    };
    let spec = store.stored_spec(id)?;
    if let Err(error) = config.authorize(&task.view.project_id, &task.view.worker_id, &spec) {
        store.hold(id, "project_policy_changed", &format!("{error:#}"))?;
        return Ok(());
    }
    let connected = async {
        let socket = private_socket(socket)?;
        let client = timeout(
            Duration::from_secs(3),
            Codex::connect(&socket, spec.interactive),
        )
        .await??;
        let home = client
            .codex_home
            .as_ref()
            .and_then(|path| path.to_str())
            .context("App Server did not report its history home")?;
        store.verify_backend(namespace, home)?;
        Ok::<_, anyhow::Error>((socket, client))
    }
    .await;
    let (socket, client) = match connected {
        Ok(connection) => connection,
        Err(error) => {
            let current = store.task(id)?;
            if current.view.finished_at_ms.is_none() {
                store.hold(id, "backend_unavailable", &format!("{error:#}"))?;
            }
            return Ok(());
        }
    };
    match super::capacity::check(
        &store,
        client.codex_home.as_deref(),
        config.runtime.min_settlement_free_bytes,
    ) {
        Ok(true) => {}
        Ok(false) => {
            let status = store.task(id)?.view;
            if status.finished_at_ms.is_none()
                && !status
                    .attention
                    .iter()
                    .any(|entry| entry == "disk_pressure")
            {
                store.hold(
                    id,
                    "disk_pressure",
                    "Available space is below the configured settlement reserve",
                )?;
            }
            return Ok(());
        }
        Err(error) => {
            if store.task(id)?.view.finished_at_ms.is_none() {
                store.hold(id, "capacity_unknown", &format!("{error:#}"))?;
            }
            return Ok(());
        }
    }
    if task.phase == "queued" && !store.claim_queued(id, config.runtime.max_active_executions)? {
        return Ok(());
    }
    settle_unsent_cancel(&mut store, id)?;
    if store.task(id)?.view.finished_at_ms.is_some() {
        return Ok(());
    }
    execute(
        &mut store,
        id,
        &spec,
        &socket,
        namespace,
        turn_timeout,
        Some(client),
    )
    .await
}
