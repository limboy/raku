use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::ProviderKind;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct DaemonSettings {
    pub disabled_providers: Vec<ProviderKind>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub provider_binary_overrides: HashMap<ProviderKind, String>,
    /// User-written system prompt text per provider, with optional per-model
    /// additions. Appended after Raku's own instructions at launch.
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub provider_system_prompts: HashMap<ProviderKind, ProviderSystemPrompt>,
    /// Opt-in post-turn, empty-composer next-prompt ghost text. Each
    /// prediction issues an extra background request against the session's
    /// prompt cache.
    pub composer_predictions_enabled: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for DaemonSettings {
    fn default() -> Self {
        Self {
            disabled_providers: Vec::new(),
            provider_binary_overrides: HashMap::new(),
            provider_system_prompts: HashMap::new(),
            composer_predictions_enabled: false,
            extra: BTreeMap::new(),
        }
    }
}

/// A provider's custom system prompt: text for every session on the provider,
/// and text added only when a given model id is selected.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ProviderSystemPrompt {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub prompt: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
}

impl ProviderSystemPrompt {
    pub fn is_empty(&self) -> bool {
        self.prompt.trim().is_empty() && self.models.values().all(|text| text.trim().is_empty())
    }

    /// The model's own text, if it has any.
    pub fn model_prompt(&self, model: &str) -> Option<&str> {
        self.models
            .get(model)
            .map(|text| text.trim())
            .filter(|text| !text.is_empty())
    }
}

impl DaemonSettings {
    /// The user's text a runtime on `provider` running `model` launches with:
    /// the provider's prompt, then the model's. `None` when both are empty.
    pub fn custom_instructions(
        &self,
        provider: ProviderKind,
        model: Option<&str>,
    ) -> Option<String> {
        let prompts = self.provider_system_prompts.get(&provider)?;
        let parts = [
            Some(prompts.prompt.trim()).filter(|text| !text.is_empty()),
            model.and_then(|model| prompts.model_prompt(model)),
        ];
        let text = parts.into_iter().flatten().collect::<Vec<_>>().join("\n\n");
        (!text.is_empty()).then_some(text)
    }

    pub fn default_path() -> PathBuf {
        if cfg!(debug_assertions) {
            return PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("temp/daemon-settings.json");
        }
        Self::legacy_path()
    }

    /// The old shared path is still a migration source, including in Debug.
    pub fn legacy_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(".raku")
            .join("settings.json")
    }

    pub fn discard_legacy_app_keys(&mut self) {
        for key in [
            "analytics_enabled",
            "favorite_models",
            "theme",
            "language",
            "computer_use_enabled",
            "computer_use_allowed_apps",
        ] {
            self.extra.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_instructions_layer_provider_then_model_text() {
        let mut settings = DaemonSettings::default();
        assert_eq!(
            settings.custom_instructions(ProviderKind::Claude, None),
            None
        );
        settings.provider_system_prompts.insert(
            ProviderKind::Claude,
            ProviderSystemPrompt {
                prompt: "  Be brief.  ".into(),
                models: BTreeMap::from([
                    ("opus".into(), "Think hard.".into()),
                    ("haiku".into(), "   ".into()),
                ]),
            },
        );
        assert_eq!(
            settings
                .custom_instructions(ProviderKind::Claude, Some("opus"))
                .as_deref(),
            Some("Be brief.\n\nThink hard.")
        );
        assert_eq!(
            settings
                .custom_instructions(ProviderKind::Claude, Some("haiku"))
                .as_deref(),
            Some("Be brief.")
        );
        assert_eq!(
            settings
                .custom_instructions(ProviderKind::Claude, None)
                .as_deref(),
            Some("Be brief.")
        );
        assert_eq!(
            settings.custom_instructions(ProviderKind::Codex, Some("opus")),
            None
        );

        settings
            .provider_system_prompts
            .get_mut(&ProviderKind::Claude)
            .unwrap()
            .prompt
            .clear();
        assert_eq!(
            settings
                .custom_instructions(ProviderKind::Claude, Some("opus"))
                .as_deref(),
            Some("Think hard.")
        );
    }

    #[test]
    fn system_prompts_round_trip_and_omit_when_empty() {
        let empty = serde_json::to_value(DaemonSettings::default()).unwrap();
        assert!(empty.get("provider_system_prompts").is_none());

        let decoded: DaemonSettings = serde_json::from_str(
            r#"{"provider_system_prompts":{"codex":{"prompt":"p","models":{"gpt":"m"}}}}"#,
        )
        .unwrap();
        let codex = &decoded.provider_system_prompts[&ProviderKind::Codex];
        assert_eq!(codex.prompt, "p");
        assert_eq!(codex.model_prompt("gpt"), Some("m"));
        assert!(decoded.extra.is_empty());
    }
}
