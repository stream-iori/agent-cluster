use std::collections::BTreeMap;
use std::fs::{self, DirBuilder};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::codex::ModelCatalog;
use crate::contracts::sha256;
use crate::store::valid_id;

use super::Setting;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSelection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
}

impl ModelSelection {
    fn validate(&self) -> Result<()> {
        for (field, value) in [
            ("model", &self.model),
            ("reasoning_effort", &self.reasoning_effort),
            ("service_tier", &self.service_tier),
        ] {
            if let Some(value) = value {
                ensure!(
                    !value.is_empty()
                        && !value.chars().any(|c| c.is_whitespace() || c.is_control()),
                    "invalid Codex {field}"
                );
            }
        }
        Ok(())
    }

    fn with_defaults(&self, defaults: &Self) -> Self {
        Self {
            model: self.model.clone().or_else(|| defaults.model.clone()),
            reasoning_effort: self
                .reasoning_effort
                .clone()
                .or_else(|| defaults.reasoning_effort.clone()),
            service_tier: self
                .service_tier
                .clone()
                .or_else(|| defaults.service_tier.clone()),
        }
    }

    fn is_empty(&self) -> bool {
        self.model.is_none() && self.reasoning_effort.is_none() && self.service_tier.is_none()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexProfile {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subagents: BTreeMap<String, NativeRole>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRole {
    description: String,
    model: Option<String>,
    reasoning_effort: Option<String>,
    service_tier: Option<String>,
}

impl NativeRole {
    fn selection(&self) -> ModelSelection {
        ModelSelection {
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            service_tier: self.service_tier.clone(),
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct ExecutionProfile {
    pub selection: ModelSelection,
    pub subagents: BTreeMap<String, NativeRole>,
}

impl CodexProfile {
    pub(super) fn selection_report(&self, defaults: &ModelSelection) -> Value {
        fn setting<'a>(
            worker: &'a Option<String>,
            backend: &'a Option<String>,
        ) -> Setting<Option<&'a str>> {
            let (value, source) = match (worker.as_deref(), backend.as_deref()) {
                (Some(value), _) => (Some(value), "worker"),
                (_, Some(value)) => (Some(value), "app_server_defaults"),
                (None, None) => (None, "codex_default"),
            };
            Setting { value, source }
        }
        json!({
            "model": setting(&self.model, &defaults.model),
            "reasoning_effort": setting(&self.reasoning_effort, &defaults.reasoning_effort),
            "service_tier": setting(&self.service_tier, &defaults.service_tier),
            "subagents": self.subagents,
        })
    }

    pub fn resolve(&self, defaults: &ModelSelection) -> Result<ExecutionProfile> {
        defaults.validate()?;
        let selection = ModelSelection {
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            service_tier: self.service_tier.clone(),
        }
        .with_defaults(defaults);
        selection.validate()?;
        for (name, role) in &self.subagents {
            ensure!(
                valid_id(name)
                    && !matches!(
                        name.as_str(),
                        "default"
                            | "explorer"
                            | "worker"
                            | "enabled"
                            | "max_threads"
                            | "max_concurrent_threads_per_session"
                            | "max_depth"
                            | "default_subagent_model"
                            | "default_subagent_reasoning_effort"
                            | "job_max_runtime_seconds"
                            | "interrupt_message"
                    ),
                "invalid or reserved Codex subagent role {name:?}"
            );
            ensure!(
                !role.description.trim().is_empty(),
                "Codex subagent {name} requires a description"
            );
            role.selection()
                .validate()
                .with_context(|| format!("Codex subagent {name}"))?;
        }
        Ok(ExecutionProfile {
            selection,
            subagents: self.subagents.clone(),
        })
    }
}

impl ExecutionProfile {
    pub fn is_empty(&self) -> bool {
        self.selection.is_empty() && self.subagents.is_empty()
    }

    pub fn validate_catalog(&self, models: &ModelCatalog, backend: Option<&str>) -> Result<()> {
        let parent = models.validate(
            self.selection.model.as_deref(),
            self.selection.reasoning_effort.as_deref(),
            self.selection.service_tier.as_deref(),
        )?;
        for (name, role) in &self.subagents {
            let model = models
                .validate(
                    role.model.as_deref().or(Some(parent)),
                    role.reasoning_effort.as_deref(),
                    role.service_tier.as_deref(),
                )
                .with_context(|| format!("Codex subagent {name}"))?;
            if let Some(tier) = &role.service_tier {
                ensure!(
                    models.role_tier_verified(backend, parent, model, tier),
                    "Codex subagent {name} service_tier {tier:?} has no verified role-only override on this backend"
                );
            }
        }
        Ok(())
    }

    pub fn materialize_roles(&self, root: &Path) -> Result<(Value, Value)> {
        let mut agents = serde_json::Map::new();
        let mut revisions = serde_json::Map::new();
        if self.subagents.is_empty() {
            return Ok((agents.into(), revisions.into()));
        }
        let directory = root.join("codex-roles");
        match DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let metadata = directory.symlink_metadata()?;
        ensure!(
            metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
            "Codex role directory must be private"
        );
        for (name, role) in &self.subagents {
            let mut table = toml::Table::new();
            for (key, value) in [
                ("model", &role.model),
                ("model_reasoning_effort", &role.reasoning_effort),
                ("service_tier", &role.service_tier),
            ] {
                if let Some(value) = value {
                    table.insert(key.to_owned(), toml::Value::String(value.clone()));
                }
            }
            let content = toml::to_string(&table)?;
            let digest = sha256(content.as_bytes());
            let path = directory.join(format!("{digest}.toml"));
            let mut staged = tempfile::NamedTempFile::new_in(&directory)?;
            staged.write_all(content.as_bytes())?;
            staged.as_file().sync_all()?;
            match staged.persist_noclobber(&path) {
                Ok(_) => {}
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    ensure!(
                        path.symlink_metadata()?.is_file()
                            && fs::read(&path)? == content.as_bytes(),
                        "Codex role file does not match its recorded digest"
                    );
                }
                Err(error) => return Err(error.into()),
            }
            agents.insert(
                name.clone(),
                json!({"description":role.description,"config_file":path}),
            );
            revisions.insert(name.clone(), json!(digest));
        }
        Ok((agents.into(), revisions.into()))
    }
}
