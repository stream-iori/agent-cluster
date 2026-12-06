use anyhow::{Context, Result, ensure};

use crate::codex::CompletedTurn;
use crate::contracts::{Choices, FileEdits, Settlement, TaskSpec, sha256};
use crate::store::{RecordedTask, RecoveryContext, Store};
use crate::workspace::{RepoSnapshot, Workspace};

use super::repository::{self, RepositoryMode};
use super::task::TaskKind;

pub(super) fn record_terminal(
    store: &mut Store,
    task_id: &str,
    workspace: &Workspace,
    recovery: &RecoveryContext,
    completed: CompletedTurn,
) -> Result<()> {
    if recovery.writer && !completed.writer_quiet {
        return store.mark_recovery_observation(
            task_id,
            &completed.status,
            Some("writer_stop_unverified"),
            Some("Writer tool history does not establish that writes stopped"),
        );
    }
    if store.cancellation_requested(task_id)? {
        return store.finish_cancellation(task_id, Some(&completed.status));
    }
    if completed.status != "completed" {
        let reason = completed
            .error
            .unwrap_or_else(|| format!("Codex turn {}", completed.status));
        return store.fail(task_id, &reason, Some(&completed.status));
    }

    let spec = store.stored_spec(task_id)?;
    let kind = TaskKind::from_spec(&spec, recovery.writer);
    if let TaskKind::Repository(mode) = kind {
        let before = recovery
            .repo_before
            .as_ref()
            .context("missing repository baseline")?;
        return match mode {
            RepositoryMode::Change => {
                settle_repository_change(store, task_id, workspace, before, &spec)
            }
            RepositoryMode::Review => settle_repository_review(
                store,
                task_id,
                workspace,
                before,
                spec.input_changeset.as_deref(),
                completed.output.as_deref(),
            ),
        };
    }
    let before = recovery
        .before
        .as_ref()
        .context("missing legacy workspace baseline")?;
    if matches!(kind, TaskKind::Choices) {
        settle_choices(
            store,
            task_id,
            workspace,
            before,
            completed.output.as_deref(),
        )
    } else {
        settle_cli_files(
            store,
            task_id,
            workspace,
            before,
            recovery.writer,
            completed.output.as_deref(),
        )
    }
}

fn settle_cli_files(
    store: &mut Store,
    task_id: &str,
    workspace: &Workspace,
    before: &FileEdits,
    writer: bool,
    output: Option<&str>,
) -> Result<()> {
    let edits = match if writer {
        workspace.read_files()
    } else {
        output_edits(output, before)
    } {
        Ok(edits) => edits,
        Err(error) if writer => {
            return store.hold(task_id, "workspace_changed", &format!("{error:#}"));
        }
        Err(error) => {
            return store.fail(
                task_id,
                &format!("Invalid Codex output: {error:#}"),
                Some("completed"),
            );
        }
    };
    match workspace.read_files() {
        Ok(current) if &current == if writer { &edits } else { before } => {}
        Ok(_) => {
            return store.hold(
                task_id,
                "workspace_changed",
                "The files changed during the read-only turn",
            );
        }
        Err(error) => return store.hold(task_id, "workspace_changed", &format!("{error:#}")),
    }
    if writer && before == &edits {
        return store.fail(task_id, "Writer made no changes", Some("completed"));
    }
    let settlement = Settlement {
        before: before.clone(),
        edits,
        writer,
    };
    if !store.begin_settlement(task_id, &settlement)? {
        return store.finish_cancellation(task_id, Some("completed"));
    }
    finish_saved_edits(store, task_id, workspace, &settlement)
}

fn output_edits(output: Option<&str>, before: &FileEdits) -> Result<FileEdits> {
    let edits: FileEdits = serde_json::from_str(output.context("no final structured answer")?)?;
    edits.validate()?;
    ensure!(edits != *before, "no changes to help.txt or prompt.md");
    Ok(edits)
}

fn settle_choices(
    store: &mut Store,
    task_id: &str,
    workspace: &Workspace,
    before: &FileEdits,
    output: Option<&str>,
) -> Result<()> {
    if !workspace.read_files().is_ok_and(|files| &files == before) {
        return store.hold(task_id, "workspace_changed", "The choices worktree changed");
    }
    let choices = match output
        .context("no final choices output")
        .and_then(Choices::parse)
    {
        Ok(choices) => choices,
        Err(error) => {
            return store.fail(
                task_id,
                &format!("Invalid choices output: {error:#}"),
                Some("completed"),
            );
        }
    };
    let result = store.complete_choices(task_id, &choices);
    record_artifact_settlement(store, task_id, result)
}

fn settle_repository_change(
    store: &mut Store,
    task_id: &str,
    workspace: &Workspace,
    before: &RepoSnapshot,
    spec: &TaskSpec,
) -> Result<()> {
    let captured = match repository::capture_change(workspace, before, spec) {
        Ok(Some(captured)) => captured,
        Ok(None) => {
            return store.fail(
                task_id,
                "Writer made no changes to the materialized version",
                Some("completed"),
            );
        }
        Err(error) => return record_workspace_change(store, task_id, error),
    };
    if !store.record_repo_capture(task_id, &sha256(&captured.manifest))? {
        return store.hold(
            task_id,
            "workspace_changed",
            "worktree changed after the first capture",
        );
    }
    let result = store.complete_repository(
        task_id,
        &[
            ("change_set", &captured.patch),
            ("change_set_manifest", &captured.manifest),
        ],
    );
    record_artifact_settlement(store, task_id, result)
}

fn settle_repository_review(
    store: &mut Store,
    task_id: &str,
    workspace: &Workspace,
    before: &RepoSnapshot,
    changeset: Option<&str>,
    output: Option<&str>,
) -> Result<()> {
    if let Err(error) = repository::verify_review_workspace(workspace, before) {
        return record_workspace_change(store, task_id, error);
    }
    let body = match repository::review_artifact(store, changeset, output) {
        Ok(body) => body,
        Err(error) => {
            return store.fail(
                task_id,
                &format!("Invalid review: {error:#}"),
                Some("completed"),
            );
        }
    };
    let result = store.complete_repository(task_id, &[("review", &body)]);
    record_artifact_settlement(store, task_id, result)
}

fn record_workspace_change(store: &Store, task_id: &str, error: anyhow::Error) -> Result<()> {
    store.mark_recovery_observation(
        task_id,
        "completed",
        Some("workspace_changed"),
        Some(&format!("{error:#}")),
    )
}

fn record_artifact_settlement(
    store: &mut Store,
    task_id: &str,
    result: Result<bool>,
) -> Result<()> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => store.finish_cancellation(task_id, Some("completed")),
        Err(error) => store.mark_recovery_observation(
            task_id,
            "completed",
            Some("settlement_pending"),
            Some(&format!("{error:#}")),
        ),
    }
}

pub(super) fn resume(store: &mut Store, task: &RecordedTask) -> Result<()> {
    let settlement = serde_json::from_str(
        task.settlement_json
            .as_deref()
            .context("missing saved edits")?,
    )?;
    let repo = task.repo.clone().context("missing task repository")?;
    let task_id = &task.view.task_id;
    let workspace = Workspace::existing(store.root(), task_id, repo, &task.base_commit);
    finish_saved_edits(store, task_id, &workspace, &settlement)
}

fn finish_saved_edits(
    store: &mut Store,
    task_id: &str,
    workspace: &Workspace,
    settlement: &Settlement,
) -> Result<()> {
    let result = workspace
        .settle(settlement)
        .and_then(|patch| store.complete(task_id, &patch, &settlement.edits));
    match result {
        Ok(()) => Ok(()),
        Err(error) => store.hold(task_id, "settlement_pending", &format!("{error:#}")),
    }
}
