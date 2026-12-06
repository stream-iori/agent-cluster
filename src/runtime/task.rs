use std::path::Path;

use anyhow::Result;
use serde_json::{Value, json};

use crate::codex::FileChangeKind;
use crate::contracts::{FileEdits, HELP_FILE, PROMPT_FILE, TaskMode, TaskSpec};
use crate::store::Store;
use crate::workspace::{RepoSnapshot, Workspace, repository_root};

use super::repository::{self, RepositoryMode};

#[derive(Clone, Copy)]
pub(super) enum TaskKind {
    CliEdits,
    CliWriter,
    Choices,
    Repository(RepositoryMode),
}

impl TaskKind {
    pub(super) fn from_spec(spec: &TaskSpec, writer: bool) -> Self {
        match spec.mode {
            TaskMode::CliRsi if spec.choices => Self::Choices,
            TaskMode::CliRsi if writer => Self::CliWriter,
            TaskMode::CliRsi => Self::CliEdits,
            TaskMode::RepoChange => Self::Repository(RepositoryMode::Change),
            TaskMode::RepoReview => Self::Repository(RepositoryMode::Review),
        }
    }

    fn uses_cli_files(self) -> bool {
        !matches!(self, Self::Repository(_))
    }

    pub(super) fn output_schema(self) -> Option<Value> {
        let schema = match self {
            Self::CliWriter | Self::Repository(RepositoryMode::Change) => return None,
            Self::CliEdits => json!({
                "type": "object", "properties": {
                    "help_text": {"type": "string"}, "prompt_text": {"type": "string"}
                }, "required": ["help_text", "prompt_text"], "additionalProperties": false
            }),
            Self::Choices => json!({
                "type": "object", "properties": {
                    "question": {"type": "string"}, "options": {"type": "array", "items": {"type": "object",
                    "properties": {"id": {"type": "string"}, "label": {"type": "string"}},
                    "required": ["id", "label"], "additionalProperties": false}}
                }, "required": ["question", "options"], "additionalProperties": false
            }),
            Self::Repository(RepositoryMode::Review) => json!({
                "type": "object", "properties": {
                    "summary": {"type": "string"}, "findings": {"type": "array", "items": {"type": "string"}}
                }, "required": ["summary", "findings"], "additionalProperties": false
            }),
        };
        Some(schema)
    }

    pub(super) fn matches_write_scope(
        self,
        path: &Path,
        kind: &FileChangeKind,
        write_paths: &[String],
    ) -> bool {
        if self.uses_cli_files() {
            *kind == FileChangeKind::Update
                && [Path::new(HELP_FILE), Path::new(PROMPT_FILE)].contains(&path)
        } else {
            matches!(
                kind,
                FileChangeKind::Add | FileChangeKind::Update | FileChangeKind::Delete
            ) && write_paths.iter().any(|entry| path == Path::new(entry))
        }
    }
}

pub(super) enum WorkspaceBaseline {
    CliFiles(FileEdits),
    Repository(RepoSnapshot),
}

pub(super) struct PreparedTask {
    pub workspace: Workspace,
    pub baseline: WorkspaceBaseline,
    pub kind: TaskKind,
    pub prompt: String,
}

pub(super) fn prepare(store: &Store, task_id: &str, spec: &TaskSpec) -> Result<PreparedTask> {
    let kind = TaskKind::from_spec(spec, spec.writer);
    let repo = repository_root(&spec.repo)?;
    let project = store.task(task_id)?.view.project_id;
    store.validate_task_inputs(&project, spec, &repo)?;
    let selected_choice = store.selected_choice(&project, spec)?;
    let patch = spec
        .input_changeset
        .as_deref()
        .map(|id| store.read_artifact(id))
        .transpose()?;
    let evaluation = spec
        .evaluation
        .as_deref()
        .map(|id| {
            serde_json::from_slice::<Value>(&store.read_artifact(id)?).map_err(anyhow::Error::from)
        })
        .transpose()?;
    let workspace = Workspace::prepare(
        store.root(),
        task_id,
        &repo,
        &spec.base_commit,
        patch.as_deref(),
        kind.uses_cli_files(),
    )?;
    let (baseline, prompt) = if let TaskKind::Repository(mode) = kind {
        let before = workspace.repo_snapshot()?;
        let prompt = repository::prompt(store, spec, &workspace, &before, mode)?;
        (WorkspaceBaseline::Repository(before), prompt)
    } else {
        let before = workspace.read_files()?;
        let input = json!({"goal": spec.goal, "scope": spec.scope, "files": before,
            "evaluation": evaluation, "selected_choice": selected_choice});
        let prompt = cli_prompt(kind, spec.interactive, input);
        (WorkspaceBaseline::CliFiles(before), prompt)
    };
    Ok(PreparedTask {
        workspace,
        baseline,
        kind,
        prompt,
    })
}

fn cli_prompt(kind: TaskKind, interactive: bool, input: Value) -> String {
    match kind {
        TaskKind::Choices => format!(
            "Return the question and choices as JSON using the requested schema. Use distinct short IDs made of letters, digits, hyphens or underscores. Do not change files. Request: {input}"
        ),
        TaskKind::CliWriter => format!(
            "Use apply_patch directly to edit only help.txt and prompt.md in this worktree. Do not use shell commands, background tools or subagents. Keep unaffected content. Task data: {input}"
        ),
        _ => {
            let prompt = format!(
                concat!(
                    "Prepare the proposed help.txt and prompt.md updates for the CLI fixture. ",
                    "Return the full replacement text for each file as the two fields in the output schema. ",
                    "Keep any unaffected content. All source text and the optional evaluation are provided ",
                    "below. Apply changes only in the JSON answer. Keep tools read-only.\n\n{}"
                ),
                input
            );
            if interactive {
                format!(
                    "If you need a decision, call request_user_input and wait for the reply before returning the required JSON. {prompt}"
                )
            } else {
                prompt
            }
        }
    }
}
