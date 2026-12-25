//! Keep the DeepSeek catalog local to its threads. Setting model_catalog_json
//! on the server would also replace the default provider's model list.
use crate::credentials::{self, Secret};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;
use tempfile::NamedTempFile;

use super::{Client, Effort, Model, field};

pub const ID: &str = "deepseek";
pub const FLASH: &str = "deepseek-flash";
const MODELS: [(&str, &str); 2] = [
    (FLASH, "Fast replies for everyday coding and image analysis"),
    ("deepseek-v4-pro", "Complex coding and reasoning"),
];

pub fn input_modalities(model: &str) -> &'static [&'static str] {
    match model {
        FLASH => &["text", "image"],
        _ => &["text"],
    }
}

pub fn is_model(name: &str) -> bool {
    MODELS.iter().any(|(slug, _)| name == *slug)
}

pub fn models() -> impl Iterator<Item = Model> {
    MODELS.into_iter().map(|(name, description)| Model {
        provider: Some(ID.into()),
        name: name.into(),
        description: description.into(),
        hidden: false,
        default_effort: Some("high".into()),
        efforts: [
            ("low", "Faster replies for simple tasks"),
            ("high", "Reasoning for everyday coding"),
            ("max", "Deepest reasoning for complex tasks"),
        ]
        .into_iter()
        .map(|(name, description)| Effort {
            name: name.into(),
            description: description.into(),
        })
        .collect(),
    })
}

// Codex reads model metadata from a path. Only public model descriptions and
// capabilities go in this file, never conversation data or credentials.
fn catalog() -> Result<NamedTempFile> {
    let entries = models().map(|m| {
        let levels = m.efforts.iter().map(|e| {
            json!({"effort":e.name,"description":e.description})
        }).collect::<Vec<_>>();
        json!({
            "slug":m.name, "display_name":m.name, "description":m.description,
            "default_reasoning_level":m.default_effort, "supported_reasoning_levels":levels,
            "visibility":"list", "supported_in_api":true, "priority":1,
            "context_window":1_048_576, "prefer_websockets":false,
            "shell_type":"shell_command", "apply_patch_tool_type":"freeform",
            "supports_parallel_tool_calls":true, "experimental_supported_tools":[],
            "truncation_policy":{"mode":"tokens","limit":10000},
            "input_modalities":input_modalities(&m.name), "support_verbosity":true,
            "supports_reasoning_summaries":true, "default_reasoning_summary":"none",
            "base_instructions":"You are a coding assistant in a shared workspace. Follow the user's instructions, respect project guidance and permissions, and verify your changes."
        })
    }).collect::<Vec<_>>();
    let file = NamedTempFile::new()?;
    serde_json::to_writer(&file, &json!({"models":entries}))?;
    Ok(file)
}

#[derive(Debug)]
pub struct MissingKey(pub String);

impl std::fmt::Display for MissingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Set {} to use DeepSeek.", self.0)
    }
}

impl std::error::Error for MissingKey {}

pub struct Setup {
    pub default_provider: String,
    catalog: NamedTempFile,
    configured: bool,
    env_override: Option<&'static str>,
}

impl Setup {
    pub async fn load(
        client: &mut Client,
        cwd: &Path,
        input: Option<&Secret>,
    ) -> Result<(Self, Option<Client>)> {
        let providers = client.call("modelProvider/list", json!({})).await?;
        let default_provider = field(&providers, "defaultProviderId")?.to_owned();
        let existing = providers["data"]
            .as_array()
            .context("Invalid provider list from Codex")?
            .iter()
            .find(|p| p["id"] == ID);
        // Only use the Harness store for the official API, never for custom gateways.
        let official = existing.is_none_or(|p| {
            p["baseUrl"].as_str().is_some_and(|url| {
                matches!(
                    url.trim_end_matches('/'),
                    "https://api.deepseek.com" | "https://api.deepseek.com/v1"
                )
            })
        });
        let env_name = match existing {
            Some(p) if official && p["settings"]["auth"]["mode"] == "none" => {
                Some(credentials::NAME)
            }
            Some(p) => p["settings"]["auth"]["envKey"].as_str(),
            None => Some(credentials::NAME),
        };
        let mut replacement = None;
        if let Some(name) = env_name
            && client.key_override.as_deref() != Some(name)
        {
            let inherited = std::env::var(name).ok().map(Secret::new);
            let resolved = if official && name == credentials::NAME {
                credentials::discover(cwd)
            } else {
                inherited.as_ref().and_then(|s| credentials::key(s))
            };
            let value = resolved
                .as_ref()
                .or(input)
                .ok_or_else(|| MissingKey(name.into()))?;
            if inherited.as_ref() != Some(value) {
                replacement = Some(client.with_key(cwd, name, value).await?);
            }
        }
        let env_override = if replacement.is_some()
            || (env_name.is_some() && client.key_override.as_deref() == env_name)
        {
            Some(credentials::OVERRIDE)
        } else if official && existing.is_some_and(|p| p["settings"]["auth"]["mode"] == "none") {
            Some(credentials::NAME)
        } else {
            None
        };
        Ok((
            Self {
                default_provider,
                configured: existing.is_some(),
                env_override,
                catalog: catalog().context("Failed to prepare DeepSeek's model catalog")?,
            },
            replacement,
        ))
    }

    pub fn configure(&self, params: &mut Value) {
        // Don't inherit a Codex-only service tier or reasoning level.
        params["serviceTier"] = Value::Null;
        let config = &mut params["config"];
        if config["model_reasoning_effort"].is_null() {
            config["model_reasoning_effort"] = "high".into();
        }
        config["model_catalog_json"] = json!(self.catalog.path());
        if !self.configured {
            config["model_providers"][ID] = json!({
                "name":"DeepSeek", "base_url":"https://api.deepseek.com",
                "wire_api":"responses", "env_key":"DEEPSEEK_API_KEY",
                "requires_openai_auth":false, "supports_websockets":false,
            });
        }
        if let Some(name) = self.env_override {
            config["model_providers"][ID]["env_key"] = name.into();
        }
    }
}
