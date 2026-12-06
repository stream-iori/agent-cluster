use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::codex::CompletedTurn;
use crate::contracts::{MAX_EVALUATION_BYTES, TaskMode, TaskSpec, sha256};
use crate::store::Store;
use crate::workspace::{RepoSnapshot, Workspace};

pub(super) fn prompt(
    store: &Store,
    spec: &TaskSpec,
    workspace: &Workspace,
    snapshot: &RepoSnapshot,
) -> Result<String> {
    let review = spec
        .review
        .as_deref()
        .map(|id| store.read_artifact(id))
        .transpose()?
        .map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes))
        .transpose()?;
    let paths = spec.context_paths.iter().chain(&spec.write_paths).cloned();
    let files = workspace.repo_context(paths)?;
    let instructions = if spec.mode == TaskMode::RepoChange {
        "Edit only write_paths using apply_patch. Use the supplied materialized context. Do not use shell commands or background tools. Changes will be captured from this worktree."
    } else {
        "Review the supplied ChangeSet in the read-only worktree. Return JSON with summary and findings (strings). Read tools are allowed; make no changes."
    };
    let input = if spec.mode == TaskMode::RepoReview {
        let id = spec
            .input_changeset
            .as_deref()
            .context("review requires a ChangeSet")?;
        let bytes = store.read_artifact(id)?;
        let diff = std::str::from_utf8(&bytes)?;
        let mut end = diff.len().min(64 * 1024);
        while !diff.is_char_boundary(end) {
            end -= 1;
        }
        json!({"change_set":id,"patch_preview":&diff[..end],"preview_truncated":end<diff.len(),"paths":snapshot.keys().collect::<Vec<_>>()})
    } else {
        serde_json::Value::Null
    };
    Ok(format!(
        "{instructions}\n\n{}",
        json!({"goal":spec.goal,"scope":spec.scope,"write_paths":spec.write_paths,
        "files":files,"input":input,"review":review})
    ))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Review {
    summary: String,
    findings: Vec<String>,
}

pub(super) fn settle(
    store: &mut Store,
    id: &str,
    workspace: &Workspace,
    before: &RepoSnapshot,
    spec: &TaskSpec,
    completed: CompletedTurn,
) -> Result<()> {
    let prepared = (|| {
        let after = workspace.repo_snapshot()?;
        if spec.mode == TaskMode::RepoReview {
            ensure!(&after == before, "read-only worktree changed");
            return Ok::<_, anyhow::Error>(RepositoryOutput::Review);
        }
        let changed: BTreeSet<_> = before
            .keys()
            .chain(after.keys())
            .filter(|path| before.get(*path) != after.get(*path))
            .cloned()
            .collect();
        for path in &changed {
            ensure!(
                spec.write_paths.contains(path),
                "worktree changed outside declared paths: {path}"
            );
        }
        if changed.is_empty() {
            return Ok(RepositoryOutput::Unchanged);
        }
        let patch = workspace.repo_patch(&after)?;
        let manifest = json!({"version":1,"repository":spec.repo,"base_commit":spec.base_commit,"input_changeset":spec.input_changeset,
            "patch_sha256":sha256(&patch),"files":after,"task_paths":changed});
        Ok(RepositoryOutput::Patch(
            patch,
            serde_json::to_vec(&manifest)?,
        ))
    })();
    let outcome = match prepared {
        Ok(RepositoryOutput::Patch(patch, manifest)) => {
            if !store.record_repo_capture(id, &sha256(&manifest))? {
                return store.hold(
                    id,
                    "workspace_changed",
                    "worktree changed after the first capture",
                );
            }
            store.complete_repository(
                id,
                &[("change_set", &patch), ("change_set_manifest", &manifest)],
            )
        }
        Ok(RepositoryOutput::Review) => {
            let result = (|| {
                let text = completed
                    .output
                    .as_deref()
                    .context("no final review output")?;
                ensure!(
                    text.len() <= MAX_EVALUATION_BYTES,
                    "review exceeds output limit"
                );
                let review: Review = serde_json::from_str(text)?;
                crate::contracts::validate_text(&review.summary, "review summary")?;
                for item in &review.findings {
                    crate::contracts::validate_text(item, "finding")?;
                }
                let artifact = store.artifact(
                    spec.input_changeset
                        .as_deref()
                        .context("missing ChangeSet")?,
                )?;
                Ok::<_, anyhow::Error>(serde_json::to_vec(
                    &json!({"version":1,"input_changeset":artifact.artifact_id,
                    "patch_sha256":artifact.sha256,"summary":review.summary,"findings":review.findings}),
                )?)
            })();
            match result {
                Ok(body) => store.complete_repository(id, &[("review", &body)]),
                Err(error) => {
                    return store.fail(
                        id,
                        &format!("Invalid review: {error:#}"),
                        Some("completed"),
                    );
                }
            }
        }
        Ok(RepositoryOutput::Unchanged) => {
            return store.fail(
                id,
                "Writer made no changes to the materialized version",
                Some("completed"),
            );
        }
        Err(error) => {
            return store.mark_recovery_observation(
                id,
                "completed",
                Some("workspace_changed"),
                Some(&format!("{error:#}")),
            );
        }
    };
    match outcome {
        Ok(true) => Ok(()),
        Ok(false) => store.finish_cancellation(id, Some("completed")),
        Err(error) => store.mark_recovery_observation(
            id,
            "completed",
            Some("settlement_pending"),
            Some(&format!("{error:#}")),
        ),
    }
}

enum RepositoryOutput {
    Review,
    Unchanged,
    Patch(Vec<u8>, Vec<u8>),
}
