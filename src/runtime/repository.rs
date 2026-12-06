use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::contracts::{MAX_EVALUATION_BYTES, TaskSpec, sha256, validate_text};
use crate::store::Store;
use crate::workspace::{RepoSnapshot, Workspace};

#[derive(Clone, Copy)]
pub(super) enum RepositoryMode {
    Change,
    Review,
}

pub(super) fn prompt(
    store: &Store,
    spec: &TaskSpec,
    workspace: &Workspace,
    snapshot: &RepoSnapshot,
    mode: RepositoryMode,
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
    let (instructions, input) = match mode {
        RepositoryMode::Change => (
            "Edit only write_paths using apply_patch. Use the supplied materialized context. Do not use shell commands or background tools. Changes will be captured from this worktree.",
            serde_json::Value::Null,
        ),
        RepositoryMode::Review => {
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
            (
                "Review the supplied ChangeSet in the read-only worktree. Return JSON with summary and findings (strings). Read tools are allowed; make no changes.",
                json!({"change_set":id,"patch_preview":&diff[..end],"preview_truncated":end<diff.len(),"paths":snapshot.keys().collect::<Vec<_>>()}),
            )
        }
    };
    Ok(format!(
        "{instructions}\n\n{}",
        json!({"goal":spec.goal,"scope":spec.scope,"write_paths":spec.write_paths,
        "files":files,"input":input,"review":review})
    ))
}

pub(super) struct CapturedChange {
    pub patch: Vec<u8>,
    pub manifest: Vec<u8>,
}

pub(super) fn capture_change(
    workspace: &Workspace,
    before: &RepoSnapshot,
    spec: &TaskSpec,
) -> Result<Option<CapturedChange>> {
    let after = workspace.repo_snapshot()?;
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
        return Ok(None);
    }
    let patch = workspace.repo_patch(&after)?;
    let manifest = json!({"version":1,"repository":spec.repo,"base_commit":spec.base_commit,"input_changeset":spec.input_changeset,
        "patch_sha256":sha256(&patch),"files":after,"task_paths":changed});
    Ok(Some(CapturedChange {
        patch,
        manifest: serde_json::to_vec(&manifest)?,
    }))
}

pub(super) fn verify_review_workspace(workspace: &Workspace, before: &RepoSnapshot) -> Result<()> {
    ensure!(
        &workspace.repo_snapshot()? == before,
        "read-only worktree changed"
    );
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Review {
    summary: String,
    findings: Vec<String>,
}

pub(super) fn review_artifact(
    store: &Store,
    changeset: Option<&str>,
    output: Option<&str>,
) -> Result<Vec<u8>> {
    let text = output.context("no final review output")?;
    ensure!(
        text.len() <= MAX_EVALUATION_BYTES,
        "review exceeds output limit"
    );
    let review: Review = serde_json::from_str(text)?;
    validate_text(&review.summary, "review summary")?;
    for item in &review.findings {
        validate_text(item, "finding")?;
    }
    let artifact = store.artifact(changeset.context("missing ChangeSet")?)?;
    Ok(serde_json::to_vec(
        &json!({"version":1,"input_changeset":artifact.artifact_id,
        "patch_sha256":artifact.sha256,"summary":review.summary,"findings":review.findings}),
    )?)
}
