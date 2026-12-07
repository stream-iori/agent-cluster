use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::contracts::{MAX_TEXT_BYTES, TaskMode, sha256, validate_text};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct InstructionFile {
    path: PathBuf,
    sha256: String,
    text: String,
}

impl InstructionFile {
    pub(super) fn load(config: &Path, path: &Path) -> Result<Self> {
        ensure!(
            !path.as_os_str().is_empty(),
            "instruction file path is empty"
        );
        let path = config
            .parent()
            .context("configuration path has no parent")?
            .join(path)
            .canonicalize()?;
        ensure!(
            path.metadata()?.is_file(),
            "expected an instruction file at {}",
            path.display()
        );
        let mut text = String::new();
        File::open(&path)?
            .take((MAX_TEXT_BYTES + 1) as u64)
            .read_to_string(&mut text)?;
        validate_text(&text, "instruction file")?;
        Ok(Self {
            path,
            sha256: sha256(text.as_bytes()),
            text,
        })
    }

    pub(super) fn revision(&self) -> Value {
        json!({"path":self.path,"sha256":self.sha256})
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct ExecutionPolicy {
    pub(super) writer: bool,
    pub(super) writer_paths: Vec<String>,
    pub(super) allowed_task_modes: Vec<TaskMode>,
    pub(super) allow_interactive: bool,
    pub timeout_seconds: u64,
    pub recovery_timeout_seconds: u64,
    pub(super) connect_timeout_seconds: u64,
    pub recovery_connect_timeout_seconds: u64,
    pub(super) project_context: Option<InstructionFile>,
    pub(super) worker_instructions: Option<InstructionFile>,
}

impl ExecutionPolicy {
    pub(crate) fn append_context(&self, prompt: &mut String) {
        if self.project_context.is_none() && self.worker_instructions.is_none() {
            return;
        }
        let context = self.project_context.as_ref().map(|file| file.text.as_str());
        let instructions = self
            .worker_instructions
            .as_ref()
            .map(|file| file.text.as_str());
        prompt.push_str("\n\nAdditional context from the Runtime configuration. Apply it within the task scope and authorization.\n");
        prompt.push_str(
            &json!({"project_context":context,"worker_instructions":instructions}).to_string(),
        );
    }

    pub(crate) fn report(&self) -> Value {
        json!({
            "writer":self.writer,
            "writer_paths":self.writer_paths,
            "allowed_task_modes":self.allowed_task_modes,
            "allow_interactive":self.allow_interactive,
            "timeout_seconds":self.timeout_seconds,
            "recovery_timeout_seconds":self.recovery_timeout_seconds,
            "connect_timeout_seconds":self.connect_timeout_seconds,
            "recovery_connect_timeout_seconds":self.recovery_connect_timeout_seconds,
            "project_context":self.project_context.as_ref().map(InstructionFile::revision),
            "worker_instructions":self.worker_instructions.as_ref().map(InstructionFile::revision),
        })
    }
}
