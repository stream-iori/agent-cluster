mod codex;
mod policy;

use self::codex::CodexProfile;
pub(crate) use self::codex::{ExecutionProfile, ModelSelection};
pub(crate) use self::policy::ExecutionPolicy;
use self::policy::InstructionFile;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::contracts::{TaskMode, TaskSpec};
use crate::store::valid_id;
use crate::workspace::repository_root;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub runtime: RuntimeConfig,
    pub app_server: AppServerConfig,
    pub projects: BTreeMap<String, ProjectConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    pub max_active_executions: usize,
    min_settlement_free_bytes: Option<u64>,
    timeout_seconds: Option<u64>,
    recovery_timeout_seconds: Option<u64>,
}

const DEFAULT_RESERVE_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_TIMEOUT_SECONDS: u64 = 180;
const DISPATCH_CONNECT_SECONDS: u64 = 3;
const CHECK_CONNECT_SECONDS: u64 = 5;
const RECOVERY_CONNECT_SECONDS: u64 = 30;

impl RuntimeConfig {
    pub fn min_settlement_free_bytes(&self) -> u64 {
        self.min_settlement_free_bytes
            .unwrap_or(DEFAULT_RESERVE_BYTES)
    }

    pub fn timeout_seconds(&self) -> u64 {
        self.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS)
    }

    pub fn recovery_timeout_seconds(&self) -> u64 {
        self.recovery_timeout_seconds
            .unwrap_or_else(|| self.timeout_seconds())
    }

    fn timeout_setting(&self) -> Setting<u64> {
        configured(self.timeout_seconds, DEFAULT_TIMEOUT_SECONDS, "runtime")
    }

    fn recovery_timeout_setting(&self) -> Setting<u64> {
        configured(
            self.recovery_timeout_seconds.or(self.timeout_seconds),
            DEFAULT_TIMEOUT_SECONDS,
            "runtime",
        )
    }
}

#[derive(Serialize)]
struct Setting<T> {
    value: T,
    source: &'static str,
}

fn configured<T>(value: Option<T>, default: T, source: &'static str) -> Setting<T> {
    match value {
        Some(value) => Setting { value, source },
        None => Setting {
            value: default,
            source: "built_in_default",
        },
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppServerConfig {
    pub socket_path: PathBuf,
    pub history_namespace: String,
    #[serde(default)]
    codex_defaults: ModelSelection,
    connect_timeout_seconds: Option<u64>,
}

impl AppServerConfig {
    pub fn dispatch_connect_seconds(&self) -> u64 {
        self.connect_timeout_seconds
            .unwrap_or(DISPATCH_CONNECT_SECONDS)
    }

    pub fn check_connect_seconds(&self) -> u64 {
        self.connect_timeout_seconds
            .unwrap_or(CHECK_CONNECT_SECONDS)
    }

    pub fn recovery_connect_seconds(&self) -> u64 {
        self.connect_timeout_seconds
            .unwrap_or(RECOVERY_CONNECT_SECONDS)
    }

    fn connect_setting(&self, default: u64) -> Setting<u64> {
        configured(self.connect_timeout_seconds, default, "app_server")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub repositories: Vec<PathBuf>,
    pub workers: BTreeMap<String, WorkerConfig>,
    context_file: Option<PathBuf>,
    #[serde(skip)]
    context: Option<InstructionFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    writer: Option<bool>,
    writer_paths: Option<Vec<String>>,
    allowed_task_modes: Option<Vec<TaskMode>>,
    allow_interactive: Option<bool>,
    timeout_seconds: Option<u64>,
    instructions_file: Option<PathBuf>,
    #[serde(skip)]
    instructions: Option<InstructionFile>,
    #[serde(default)]
    codex: CodexProfile,
}

const ALL_TASK_MODES: &[TaskMode] = &[TaskMode::CliRsi, TaskMode::RepoChange, TaskMode::RepoReview];

impl WorkerConfig {
    fn allowed_task_modes(&self) -> &[TaskMode] {
        self.allowed_task_modes.as_deref().unwrap_or(ALL_TASK_MODES)
    }

    fn allow_interactive(&self) -> bool {
        self.allow_interactive.unwrap_or(true)
    }

    fn timeout_setting(&self, runtime: &RuntimeConfig) -> Setting<u64> {
        self.timeout_seconds.map_or_else(
            || runtime.timeout_setting(),
            |value| Setting {
                value,
                source: "worker",
            },
        )
    }

    pub fn writer(&self) -> bool {
        self.writer.unwrap_or(false)
    }

    pub fn writer_paths(&self) -> &[String] {
        self.writer_paths.as_deref().unwrap_or_default()
    }
}

fn validate_timeout(name: &str, seconds: Option<u64>) -> Result<()> {
    ensure!(
        seconds.is_none_or(|seconds| (1..=3600).contains(&seconds)),
        "{name} must be 1..=3600"
    );
    Ok(())
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let mut config: Self =
            toml::from_str(&fs::read_to_string(path)?).context("invalid Runtime configuration")?;
        ensure!(
            (1..=64).contains(&config.runtime.max_active_executions),
            "max_active_executions must be 1..=64"
        );
        validate_timeout("runtime.timeout_seconds", config.runtime.timeout_seconds)?;
        validate_timeout(
            "runtime.recovery_timeout_seconds",
            config.runtime.recovery_timeout_seconds,
        )?;
        validate_timeout(
            "app_server.connect_timeout_seconds",
            config.app_server.connect_timeout_seconds,
        )?;
        ensure!(
            config.app_server.socket_path.is_absolute()
                && valid_id(&config.app_server.history_namespace),
            "App Server requires an absolute socket path and a valid history namespace"
        );
        ensure!(
            !config.projects.is_empty(),
            "configure at least one project"
        );
        for (id, project) in &mut config.projects {
            ensure!(
                valid_id(id) && !project.repositories.is_empty() && !project.workers.is_empty(),
                "invalid or empty project {id}"
            );
            ensure!(
                project.workers.keys().all(|worker| valid_id(worker)),
                "invalid worker ID in project {id}"
            );
            project.context = project
                .context_file
                .as_deref()
                .map(|file| InstructionFile::load(path, file))
                .transpose()
                .with_context(|| format!("project {id} context_file"))?;
            for (name, worker) in &mut project.workers {
                validate_timeout("timeout_seconds", worker.timeout_seconds)
                    .with_context(|| format!("project {id}, Worker {name}"))?;
                worker.instructions = worker
                    .instructions_file
                    .as_deref()
                    .map(|file| InstructionFile::load(path, file))
                    .transpose()
                    .with_context(|| format!("project {id}, Worker {name} instructions_file"))?;
                worker
                    .codex
                    .resolve(&config.app_server.codex_defaults)
                    .with_context(|| format!("project {id}, Worker {name}"))?;
                for path in worker.writer_paths() {
                    crate::contracts::validate_repo_path(path)?;
                }
            }
            for repo in &mut project.repositories {
                ensure!(
                    repo.is_absolute(),
                    "project {id} requires absolute repository paths"
                );
                *repo = repository_root(repo)
                    .with_context(|| format!("project {id} repository {}", repo.display()))?;
            }
        }
        Ok(config)
    }

    pub fn effective_config(&self, project: &ProjectConfig) -> Value {
        let workers: BTreeMap<_, _> = project.workers.iter().map(|(id, worker)| {
            (id, json!({
                "writer": configured(worker.writer, false, "worker"),
                "writer_paths": configured(worker.writer_paths.as_deref(), &[][..], "worker"),
                        "allowed_task_modes": configured(worker.allowed_task_modes.as_deref(), ALL_TASK_MODES, "worker"),
                        "allow_interactive": configured(worker.allow_interactive, true, "worker"),
                "timeout_seconds": worker.timeout_setting(&self.runtime),
                        "instructions_file": worker.instructions.as_ref().map(InstructionFile::revision),
                "codex": worker.codex.selection_report(&self.app_server.codex_defaults),
            }))
        }).collect();
        json!({
            "activation": "on_runtime_start",
            "repositories": Setting { value: &project.repositories, source: "project" },
            "context_file": project.context.as_ref().map(InstructionFile::revision),
            "workers": workers,
            "runtime": {
                "max_active_executions": Setting { value: self.runtime.max_active_executions, source: "runtime" },
                "timeout_seconds": self.runtime.timeout_setting(),
                "recovery_timeout_seconds": self.runtime.recovery_timeout_setting(),
                "min_settlement_free_bytes": configured(self.runtime.min_settlement_free_bytes, DEFAULT_RESERVE_BYTES, "runtime"),
            },
            "app_server": {
                "socket_path": Setting { value: &self.app_server.socket_path, source: "app_server" },
                "history_namespace": Setting { value: &self.app_server.history_namespace, source: "app_server" },
                "connect_timeout_seconds": {
                    "dispatch": self.app_server.connect_setting(DISPATCH_CONNECT_SECONDS),
                    "check": self.app_server.connect_setting(CHECK_CONNECT_SECONDS),
                    "recovery": self.app_server.connect_setting(RECOVERY_CONNECT_SECONDS),
                },
            },
        })
    }

    pub fn execution_policy(
        &self,
        project: &ProjectConfig,
        worker: &WorkerConfig,
    ) -> ExecutionPolicy {
        ExecutionPolicy {
            writer: worker.writer(),
            writer_paths: worker.writer_paths().to_vec(),
            allowed_task_modes: worker.allowed_task_modes().to_vec(),
            allow_interactive: worker.allow_interactive(),
            timeout_seconds: worker.timeout_setting(&self.runtime).value,
            recovery_timeout_seconds: self.runtime.recovery_timeout_seconds(),
            connect_timeout_seconds: self.app_server.dispatch_connect_seconds(),
            recovery_connect_timeout_seconds: self.app_server.recovery_connect_seconds(),
            project_context: project.context.clone(),
            worker_instructions: worker.instructions.clone(),
        }
    }

    pub fn execution_profile(&self, worker: &WorkerConfig) -> Result<ExecutionProfile> {
        worker.codex.resolve(&self.app_server.codex_defaults)
    }

    pub fn authorize(&self, project: &str, worker: &str, spec: &TaskSpec) -> Result<()> {
        let policy = self
            .projects
            .get(project)
            .with_context(|| format!("unknown project {project}"))?;
        let worker_policy = policy
            .workers
            .get(worker)
            .context("worker is not configured for this project")?;
        ensure!(
            policy.repositories.contains(&spec.repo),
            "repository is outside project {project}"
        );
        ensure!(
            !spec.writer || worker_policy.writer(),
            "worker is not authorized for Writer tasks"
        );
        ensure!(
            worker_policy.allowed_task_modes().contains(&spec.mode),
            "Worker {worker} does not allow task mode {:?}",
            spec.mode
        );
        ensure!(
            !spec.interactive || worker_policy.allow_interactive(),
            "Worker {worker} does not allow interactive tasks"
        );
        for path in &spec.write_paths {
            ensure!(
                worker_policy
                    .writer_paths()
                    .iter()
                    .any(|root| std::path::Path::new(path).starts_with(root)),
                "path {path:?} is outside the Worker write policy"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_and_recovery_timeouts_resolve_independently() {
        let runtime: RuntimeConfig =
            toml::from_str("max_active_executions=1\ntimeout_seconds=45").unwrap();
        let inherited: WorkerConfig = toml::from_str("").unwrap();
        let worker: WorkerConfig = toml::from_str("timeout_seconds=90").unwrap();
        assert_eq!(inherited.timeout_setting(&runtime).value, 45);
        assert_eq!(inherited.timeout_setting(&runtime).source, "runtime");
        assert_eq!(worker.timeout_setting(&runtime).value, 90);
        assert_eq!(worker.timeout_setting(&runtime).source, "worker");
        assert_eq!(runtime.recovery_timeout_seconds(), 45);
        assert!(validate_timeout("timeout_seconds", Some(0)).is_err());
        assert!(validate_timeout("timeout_seconds", Some(3601)).is_err());
    }

    #[test]
    fn authorization_checks_mode_and_interaction_with_compatible_defaults() {
        let mut policy: WorkerConfig = toml::from_str("").unwrap();
        assert_eq!(policy.allowed_task_modes(), ALL_TASK_MODES);
        assert!(policy.allow_interactive());
        policy =
            toml::from_str("allowed_task_modes=['repo_review']\nallow_interactive=false").unwrap();
        let mut config: Config = toml::from_str(
            r#"
            [runtime]
            max_active_executions=1
            [app_server]
            socket_path="/var/tmp/socket"
            history_namespace="test"
            [projects.demo]
            repositories=["/repo"]
            [projects.demo.workers.reviewer]
        "#,
        )
        .unwrap();
        config
            .projects
            .get_mut("demo")
            .unwrap()
            .workers
            .insert("reviewer".into(), policy);
        let mut spec: TaskSpec = serde_json::from_value(json!({
            "idempotency_key":"key","goal":"Inspect code","repo":"/repo","base_commit":"unused"
        }))
        .unwrap();
        assert!(
            format!(
                "{:#}",
                config.authorize("demo", "reviewer", &spec).unwrap_err()
            )
            .contains("task mode")
        );
        spec.mode = TaskMode::RepoReview;
        assert!(config.authorize("demo", "reviewer", &spec).is_ok());
        spec.interactive = true;
        assert!(
            format!(
                "{:#}",
                config.authorize("demo", "reviewer", &spec).unwrap_err()
            )
            .contains("interactive")
        );
        assert!(toml::from_str::<WorkerConfig>("allowed_task_modes=['invalid']").is_err());
    }
}
