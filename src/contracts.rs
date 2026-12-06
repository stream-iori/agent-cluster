use std::path::PathBuf;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const HELP_FILE: &str = "help.txt";
pub const PROMPT_FILE: &str = "prompt.md";
pub const MAX_TEXT_BYTES: usize = 16 * 1024;
pub const MAX_PATCH_BYTES: usize = 1024 * 1024;

pub const MAX_EVALUATION_BYTES: usize = 128 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "TaskMode::legacy")]
    pub mode: TaskMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub writer: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub interactive: bool,
    pub goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub repo: PathBuf,
    pub base_commit: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub choices: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_choice: Option<SelectedChoice>,
    pub input_changeset: Option<String>,
    pub evaluation: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskMode {
    #[default]
    CliRsi,
    RepoChange,
    RepoReview,
}
impl TaskMode {
    pub fn legacy(&self) -> bool {
        *self == Self::CliRsi
    }
}

pub fn validate_repo_path(path: &str) -> Result<()> {
    ensure!(
        path.len() <= 512
            && !path.contains('\\')
            && !path.chars().any(char::is_control)
            && path.split('/').all(|part| !part.is_empty()
                && !matches!(part, "." | "..")
                && !part.eq_ignore_ascii_case(".git")),
        "invalid repository-relative path {path:?}"
    );
    Ok(())
}

impl TaskSpec {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=128).contains(&self.idempotency_key.len())
                && !self.idempotency_key.chars().any(char::is_control),
            "idempotency_key must contain 1 to 128 bytes and no control characters"
        );
        validate_text(&self.goal, "goal")?;
        if let Some(scope) = &self.scope {
            validate_text(scope, "scope")?;
        }
        ensure!(self.repo.is_absolute(), "repo must be an absolute path");
        ensure!(
            [40, 64].contains(&self.base_commit.len())
                && self
                    .base_commit
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "base_commit must be a full lowercase Git commit ID"
        );
        ensure!(
            self.evaluation.is_none() || self.input_changeset.is_some(),
            "evaluation requires an input_changeset"
        );
        ensure!(
            !self.choices || !self.writer && !self.interactive,
            "choices mode is read-only and returns its answer as an artifact"
        );
        ensure!(
            self.write_paths.len() <= 32 && self.context_paths.len() <= 32,
            "too many declared paths"
        );
        for paths in [&self.write_paths, &self.context_paths] {
            let mut seen = std::collections::HashSet::new();
            for path in paths {
                validate_repo_path(path)?;
                ensure!(seen.insert(path), "duplicate path {path}");
            }
        }
        match self.mode {
            TaskMode::CliRsi => ensure!(
                self.write_paths.is_empty()
                    && self.context_paths.is_empty()
                    && self.review.is_none(),
                "repository paths and review require a repository task mode"
            ),
            TaskMode::RepoChange => ensure!(
                self.writer
                    && !self.choices
                    && !self.write_paths.is_empty()
                    && (self.review.is_none() || self.input_changeset.is_some()),
                "repo_change requires writer, write_paths and a ChangeSet for any review"
            ),
            TaskMode::RepoReview => ensure!(
                !self.writer
                    && !self.choices
                    && self.write_paths.is_empty()
                    && self.review.is_none()
                    && self.input_changeset.is_some(),
                "repo_review requires a read-only task and input_changeset"
            ),
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedChoice {
    pub artifact_id: String,
    pub option_id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Choices {
    pub question: String,
    pub options: Vec<Choice>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub id: String,
    pub label: String,
}

impl Choices {
    pub fn parse(text: &str) -> Result<Self> {
        ensure!(
            text.len() <= MAX_TEXT_BYTES,
            "choices payload exceeds the size limit"
        );
        let value: Self = serde_json::from_str(text)?;
        validate_text(&value.question, "question")?;
        ensure!(
            (2..=16).contains(&value.options.len()),
            "provide 2 to 16 choices"
        );
        let mut ids = std::collections::HashSet::new();
        for option in &value.options {
            ensure!(
                crate::store::valid_id(&option.id) && ids.insert(&option.id),
                "invalid or duplicate option ID"
            );
            validate_text(&option.label, "option label")?;
        }
        Ok(value)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileEdits {
    pub help_text: String,
    pub prompt_text: String,
}

impl FileEdits {
    pub fn validate(&self) -> Result<()> {
        validate_text(&self.help_text, HELP_FILE)?;
        validate_text(&self.prompt_text, PROMPT_FILE)?;
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Settlement {
    #[serde(default)]
    pub writer: bool,
    pub before: FileEdits,
    pub edits: FileEdits,
}

fn is_false(value: &bool) -> bool {
    !value
}

pub fn validate_text(text: &str, field: &str) -> Result<()> {
    ensure!(
        !text.trim().is_empty() && text.len() <= MAX_TEXT_BYTES && !text.contains('\0'),
        "{field} must be nonempty text of at most {MAX_TEXT_BYTES} bytes"
    );
    Ok(())
}

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
