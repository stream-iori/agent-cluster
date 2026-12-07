use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::json;

use super::Codex;

#[derive(Default)]
pub(crate) struct ModelCatalog(Vec<Model>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    data: Vec<Model>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    model: String,
    #[serde(default)]
    is_default: bool,
    supported_reasoning_efforts: Vec<Effort>,
    #[serde(default)]
    service_tiers: Vec<Tier>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Effort {
    reasoning_effort: String,
}

#[derive(Deserialize)]
struct Tier {
    id: String,
}

// Entries require a captured downstream request for a spawn that specified only its role.
const VERIFIED_ROLE_TIERS: &[(&str, &str, &str, &str)] = &[];

impl Codex {
    pub(crate) async fn model_catalog(&mut self) -> Result<ModelCatalog> {
        let mut data = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor = None;
        loop {
            let id = self
                .rpc
                .request("model/list", json!({"cursor":cursor}))
                .await?;
            let (page, _) = self
                .rpc
                .response(id, |_| false)
                .await
                .context("list Codex models")?;
            let page: Page = serde_json::from_value(page).context("invalid Codex model catalog")?;
            data.extend(page.data);
            let Some(next) = page.next_cursor else {
                return Ok(ModelCatalog(data));
            };
            ensure!(
                seen.insert(next.clone()),
                "Codex model catalog repeated its cursor"
            );
            cursor = Some(next);
        }
    }
}

impl ModelCatalog {
    pub(crate) fn validate(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
        tier: Option<&str>,
    ) -> Result<&str> {
        let entry = match model {
            Some(name) => self
                .0
                .iter()
                .find(|entry| entry.model == name)
                .with_context(|| format!("Codex model {name:?} is unavailable"))?,
            None => self
                .0
                .iter()
                .find(|entry| entry.is_default)
                .context("Codex did not advertise a default model")?,
        };
        if let Some(effort) = effort {
            ensure!(
                entry
                    .supported_reasoning_efforts
                    .iter()
                    .any(|option| option.reasoning_effort == effort),
                "Codex model {:?} does not support reasoning_effort {effort:?}",
                entry.model
            );
        }
        if let Some(tier) = tier {
            ensure!(
                tier == "default" || entry.service_tiers.iter().any(|option| option.id == tier),
                "Codex model {:?} does not support service_tier {tier:?}",
                entry.model
            );
        }
        Ok(&entry.model)
    }

    pub(crate) fn role_tier_verified(
        &self,
        backend: Option<&str>,
        parent: &str,
        child: &str,
        tier: &str,
    ) -> bool {
        backend.is_some_and(|backend| VERIFIED_ROLE_TIERS.contains(&(backend, parent, child, tier)))
    }
}
