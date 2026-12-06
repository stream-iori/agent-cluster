use std::io::Write;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::NamedTempFile;

use super::fixture::CLI;
use super::{Demo, output, run_json};

const JSON_EXAMPLE: &str = "demo-cli --format json";

#[derive(Deserialize)]
struct Artifact {
    artifact_id: String,
    kind: String,
    sha256: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Evaluation {
    pub(super) change_set: String,
    pub(super) report_id: String,
    pub(super) stdout: String,
    pub(super) passed: bool,
}

impl Demo {
    pub(super) fn evaluate(&self, task_id: &str) -> Result<Evaluation> {
        let artifacts: Vec<Artifact> =
            run_json(self.command().args(["task", "artifacts", task_id]))?;
        let change_set = find_artifact(&artifacts, "change_set")?;
        let help = find_artifact(&artifacts, "help_text")?;
        let prompt = find_artifact(&artifacts, "prompt_text")?;
        let help_bytes = output(self.command().args(["artifact", "read", &help.artifact_id]))?;
        let prompt_text = String::from_utf8(output(self.command().args([
            "artifact",
            "read",
            &prompt.artifact_id,
        ]))?)?;
        let mut help_file = NamedTempFile::new_in(&self.directory)?;
        help_file.write_all(&help_bytes)?;

        // Run the trusted fixture CLI. The Agent's output is input data for --help.
        let stdout = String::from_utf8(output(
            Command::new("/bin/sh")
                .args(["-c", CLI, "demo-cli", "--help"])
                .env("CLI_HELP_FILE", help_file.path()),
        )?)?;
        let passed = check_help(&stdout, &prompt_text)?;
        let report = json!({
            "version": 1, "task_id": task_id, "help": stdout,
            "decision": if passed { "pass" } else { "needs_follow_up" },
            "missing": if passed { Vec::new() } else { vec![JSON_EXAMPLE] },
            "inputs": [
                {"artifact_id": change_set.artifact_id, "sha256": change_set.sha256},
                {"artifact_id": help.artifact_id, "sha256": help.sha256},
                {"artifact_id": prompt.artifact_id, "sha256": prompt.sha256},
            ],
        });
        let mut file = NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut file, &report)?;
        let registered: Artifact = run_json(
            self.command()
                .args([
                    "artifact",
                    "register",
                    "--task",
                    task_id,
                    "--kind",
                    "evaluation",
                    "--file",
                ])
                .arg(file.path()),
        )?;
        Ok(Evaluation {
            change_set: change_set.artifact_id.clone(),
            report_id: registered.artifact_id,
            stdout,
            passed,
        })
    }
}

fn check_help(help: &str, prompt: &str) -> Result<bool> {
    ensure!(
        help.lines()
            .any(|line| line.trim_start().starts_with("--format text|json")),
        "the resulting --help does not describe --format text|json"
    );
    ensure!(
        prompt.contains("--format text") && prompt.contains("--format json"),
        "prompt.md does not document both output formats"
    );
    Ok(help.lines().any(|line| line.trim() == JSON_EXAMPLE))
}

fn find_artifact<'a>(artifacts: &'a [Artifact], kind: &str) -> Result<&'a Artifact> {
    artifacts
        .iter()
        .find(|artifact| artifact.kind == kind)
        .with_context(|| format!("task did not register a {kind} artifact"))
}

#[cfg(test)]
mod tests {
    use super::{JSON_EXAMPLE, check_help};

    #[test]
    fn reports_when_the_json_example_is_still_missing() {
        let help = "Options:\n  --format text|json  Select the output format.\n";
        let prompt = "Use --format text or --format json.";
        assert!(!check_help(help, prompt).unwrap());
        assert!(check_help(&format!("{help}\nExamples:\n  {JSON_EXAMPLE}\n"), prompt).unwrap());
        assert!(check_help(help, "No format documented").is_err());
    }
}
