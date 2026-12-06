use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::contracts::TaskSpec;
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
    #[serde(default = "default_reserve")]
    pub min_settlement_free_bytes: u64,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

fn default_reserve() -> u64 {
    256 * 1024 * 1024
}

fn default_timeout() -> u64 {
    180
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppServerConfig {
    pub socket_path: PathBuf,
    pub history_namespace: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub repositories: Vec<PathBuf>,
    pub workers: BTreeMap<String, WorkerConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerConfig {
    #[serde(default)]
    pub writer: bool,
    #[serde(default)]
    pub writer_paths: Vec<String>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let mut config: Self =
            toml::from_str(&fs::read_to_string(path)?).context("invalid Runtime configuration")?;
        ensure!(
            (1..=64).contains(&config.runtime.max_active_executions),
            "max_active_executions must be 1..=64"
        );
        ensure!(
            (1..=3600).contains(&config.runtime.timeout_seconds),
            "timeout_seconds must be 1..=3600"
        );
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
            for worker in project.workers.values() {
                for path in &worker.writer_paths {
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
            !spec.writer || worker_policy.writer,
            "worker is not authorized for Writer tasks"
        );
        for path in &spec.write_paths {
            ensure!(
                worker_policy
                    .writer_paths
                    .iter()
                    .any(|root| std::path::Path::new(path).starts_with(root)),
                "path {path:?} is outside the Worker write policy"
            );
        }
        Ok(())
    }
}
