//! The conversation's flags outrank ordinary configuration. Requirements and the two legacy
//! managed layers still decide over those flags. No memory action edits either home.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::inspector::SessionAutoMemoryReading;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::wsl::GuestHome;

use crate::config_read::{
    CodexConfigLayerSource, CodexConfigOrigin, FeatureRequirements, read_codex_config,
    read_codex_requirements,
};
use crate::service::home::CodexHomeKind;
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::CodexCall;
use crate::thread::settings::memories::{
    CODEX_GENERATE_MEMORIES_KEY, CODEX_LEGACY_MEMORIES_FEATURE_KEY, CODEX_MEMORIES_FEATURE_KEY,
    CODEX_USE_MEMORIES_KEY,
};
use crate::transport::connection::CodexAppServerConnection;

#[derive(Deserialize, Default)]
pub(in crate::session) struct CodexMemorySwitchConfig {
    features: Option<MemoryFeatures>,
    memories: Option<MemoryKeys>,
}

#[derive(Deserialize)]
struct MemoryFeatures {
    memories: Option<bool>,
    memory_tool: Option<bool>,
}

#[derive(Deserialize)]
struct MemoryKeys {
    use_memories: Option<bool>,
    generate_memories: Option<bool>,
}

/// The selected home's effective values before thread overrides.
#[derive(Clone)]
pub(in crate::session) struct ProjectDefaults {
    /// Whether a conversation without an explicit preference can use notes.
    pub(in crate::session) enabled: bool,
}

/// The three independent controls that can prevent the session choice from taking effect.
pub(in crate::session) struct MemoryPolicy {
    feature_key: &'static str,
    feature: Option<bool>,
    uses: Option<bool>,
    generates: Option<bool>,
}

impl MemoryPolicy {
    /// A config read includes the effective feature even when no layer sets it.
    pub(in crate::session) fn read(
        config: &CodexMemorySwitchConfig,
        origins: &HashMap<String, CodexConfigOrigin>,
        requirements: &FeatureRequirements,
    ) -> Self {
        let held = |key: &str, value: Option<bool>| {
            value.filter(|_| {
                origins.get(key).is_some_and(|origin| {
                    matches!(
                        origin.name.kind.as_str(),
                        CodexConfigLayerSource::LEGACY_MANAGED_FILE_KIND
                            | CodexConfigLayerSource::LEGACY_MANAGED_MDM_KIND
                    )
                })
            })
        };
        let (feature_key, feature) = if let Some((key, value)) = requirements.memory_pin() {
            (key, Some(value))
        } else if let Some(legacy) = config.features.as_ref().and_then(|f| f.memory_tool) {
            (
                CODEX_LEGACY_MEMORIES_FEATURE_KEY,
                held(CODEX_LEGACY_MEMORIES_FEATURE_KEY, Some(legacy)),
            )
        } else {
            (
                CODEX_MEMORIES_FEATURE_KEY,
                held(
                    CODEX_MEMORIES_FEATURE_KEY,
                    config.features.as_ref().and_then(|f| f.memories),
                ),
            )
        };
        let memory = config.memories.as_ref();
        Self {
            feature_key,
            feature,
            uses: held(CODEX_USE_MEMORIES_KEY, memory.and_then(|m| m.use_memories)),
            generates: held(
                CODEX_GENERATE_MEMORIES_KEY,
                memory.and_then(|m| m.generate_memories),
            ),
        }
    }

    /// Keep managed disablement in force for the app's helper prompts and folders as well.
    pub(in crate::session) fn blocked(&self) -> bool {
        self.restriction(true).is_some()
    }

    /// Availability describes reversing the effective setting. A managed restriction can
    /// prevent applying the new value without preventing a session from saving its preference.
    pub(super) fn switch_reading(
        &self,
        enabled: Option<bool>,
        launch_blocked: bool,
    ) -> SessionAutoMemoryReading {
        match enabled {
            Some(enabled) => SessionAutoMemoryReading::Read {
                enabled,
                can_change: self.restriction(!enabled).is_none() && (enabled || !launch_blocked),
                status: None,
            },
            None => SessionAutoMemoryReading::Unread {
                enabled: None,
                can_change: None,
                status: None,
            },
        }
    }

    fn restriction(&self, enabled: bool) -> Option<&'static str> {
        if enabled && self.feature == Some(false) {
            return Some(self.feature_key);
        }
        if self.uses == Some(!enabled) && (enabled || self.feature == Some(true)) {
            return Some(CODEX_USE_MEMORIES_KEY);
        }
        if self.generates == Some(!enabled) {
            return Some(CODEX_GENERATE_MEMORIES_KEY);
        }
        // Even when both keys can be turned off, this flag alone admits the startup pass.
        (!enabled && self.feature == Some(true)).then_some(self.feature_key)
    }

    /// Identify the enforced setting and, when supplied, its file at the attempted action.
    pub(in crate::session) fn explanation(
        &self,
        enabled: bool,
        origins: &HashMap<String, CodexConfigOrigin>,
        requirements: &FeatureRequirements,
        rules: PathRules,
    ) -> Option<ComposedText> {
        let key = self.restriction(enabled)?;
        let mut reason = if !enabled && self.feature == Some(true) {
            format!("Choice saved · Managed settings keep background memory processing on · {key}")
        } else {
            format!("Choice saved · Managed settings control {key}")
        };
        if requirements
            .memory_pin()
            .is_none_or(|(required, _)| required != key)
            && let Some(file) = origins
                .get(key)
                .and_then(|origin| origin.name.config_file(rules))
        {
            reason.push_str(" · ");
            reason.push_str(&file);
        }
        ComposedText::new(reason)
    }

    /// The effective feature for a session that is not yet loaded.
    pub(super) fn feature(
        &self,
        config: &CodexMemorySwitchConfig,
        choice: Option<bool>,
        native: bool,
    ) -> bool {
        let configured = config
            .features
            .as_ref()
            .and_then(|features| features.memory_tool.or(features.memories));
        self.feature.or(choice).or(configured).unwrap_or(native)
    }

    /// The app-server supplies the effective feature in config/read. An omitted
    /// feature cannot authorize a folder, even where the memory keys are unset.
    pub(in crate::session) fn project_default(
        &self,
        config: &CodexMemorySwitchConfig,
    ) -> ProjectDefaults {
        ProjectDefaults {
            enabled: self.enabled(config, None, self.feature(config, None, false)),
        }
    }

    /// Apply each managed setting separately, with provider defaults for unsent keys.
    pub(super) fn enabled(
        &self,
        config: &CodexMemorySwitchConfig,
        choice: Option<bool>,
        feature: bool,
    ) -> bool {
        let memory = config.memories.as_ref();
        let uses = self
            .uses
            .or(choice)
            .or_else(|| memory.and_then(|m| m.use_memories))
            .unwrap_or(true);
        let generates = self
            .generates
            .or(choice)
            .or_else(|| memory.and_then(|m| m.generate_memories))
            .unwrap_or(true);
        feature && uses && generates
    }
}

/// Check the same personal and account restrictions as a launch. The caller already
/// checked the active service. Only a switching service has a separate account home.
pub(in crate::session) async fn other_home_restriction(
    services: &CodexServiceRegistry,
    service: &CodexService,
    account: &ProviderAccountId,
    guest: Option<&Arc<GuestHome>>,
    folder: &Path,
) -> Result<Option<ComposedText>, CodexError> {
    let rules = if guest.is_some() {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    };
    let check = |selected: Arc<CodexService>| async move {
        let connection = selected.connection()?;
        let call = selected
            .home()
            .provider_account_id()
            .map(|_| CodexCall::new(&selected, account, &connection))
            .transpose()?;
        let _payer = call.map(|call| call.hold()).transpose()?;
        let reason = restriction(&connection, folder, true, rules).await?;
        if let Some(call) = call {
            call.check()?;
        }
        Ok::<_, CodexError>(reason)
    };
    if service.home().kind == CodexHomeKind::Switching
        && let Some(reason) = services.read_on_account_home(account, guest, check).await?
    {
        return Ok(Some(reason));
    }
    services
        .read_on_personal_folder(guest, PersonalFolderRead::Config, check)
        .await
}

/// A read-only check of the settings the requested conversation cannot override.
pub(in crate::session) async fn restriction(
    connection: &CodexAppServerConnection,
    folder: &Path,
    enabled: bool,
    rules: PathRules,
) -> Result<Option<ComposedText>, CodexError> {
    Ok(launch_policy(connection, folder, enabled, rules).await?.0)
}

/// Resolve both the managed restriction and the effective default from the same home.
pub(in crate::session) async fn launch_policy(
    connection: &CodexAppServerConnection,
    folder: &Path,
    enabled: bool,
    rules: PathRules,
) -> Result<(Option<ComposedText>, ProjectDefaults), CodexError> {
    let read =
        read_codex_config::<CodexMemorySwitchConfig>(connection, Some(folder), false).await?;
    let requirements = read_codex_requirements::<FeatureRequirements>(connection)
        .await?
        .unwrap_or_default();
    let policy = MemoryPolicy::read(&read.config, &read.origins, &requirements);
    Ok((
        policy.explanation(enabled, &read.origins, &requirements, rules),
        policy.project_default(&read.config),
    ))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use rstest::rstest;
    use serde_json::{Value, json};
    use sidekicks_platforms::PathRules;

    use super::{CodexMemorySwitchConfig, FeatureRequirements, MemoryPolicy, restriction};
    use crate::config_read::CodexConfigRead;
    use crate::transport::connection::scripted_service::scripted_connection;

    #[tokio::test]
    async fn the_switch_only_reads_the_home_even_on_the_first_press() {
        let (connection, mut script, _frames) = scripted_connection();
        let folder = Path::new("/work");
        for (enabled, feature) in [
            (true, None),
            (true, Some(true)),
            (false, Some(true)),
            (false, Some(false)),
        ] {
            let reads = async {
                let read = script.next_sent().await;
                assert_eq!(read["method"], "config/read");
                assert_eq!(read["params"]["cwd"], "/work");
                let config = feature.map_or_else(|| json!({"config": {}, "origins": {}}), |value|
                    json!({"config": {"features": {"memories": value}}, "origins": {
                        "features.memories": {"name": {"type": "user", "file": "/h/config.toml"}}
                    }}));
                script.answer(&read, &config);
                let requirements = script.next_sent().await;
                assert_eq!(requirements["method"], "configRequirements/read");
                script.answer(&requirements, &json!({"requirements": null}));
            };
            let (blocked, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(
                    restriction(&connection, folder, enabled, PathRules::Posix),
                    reads
                )
            })
            .await
            .expect("the press and its script settle");
            assert_eq!(blocked.expect("the setting reads"), None);
            assert!(
                script.sent.try_recv().is_err(),
                "no write may follow the reads"
            );
        }
    }

    // A conversation can override the user layer but not a managed setting.
    #[rstest]
    #[case::on_feature_true(true, json!({"features": {"memories": true}}), json!({}), vec![])]
    #[case::on_feature_false_in_user(
        true,
        json!({"features": {"memories": false}}),
        json!({"features.memories": {"name": {"type": "user", "file": "/home/config.toml"}}}),
        vec![]
    )]
    #[case::on_feature_false_in_project(
        true,
        json!({"features": {"memories": false}}),
        json!({"features.memories": {"name": {
            "type": "project", "dotCodexFolder": "/work/.codex"
        }}}),
        vec![]
    )]
    #[case::on_feature_false_in_mdm(
        true,
        json!({"features": {"memories": false}}),
        json!({"features.memories": {"name": {"type": "mdm"}}}),
        vec![]
    )]
    #[case::on_key_false_in_legacy_managed(
        true,
        json!({"features": {"memories": true}, "memories": {"use_memories": false}}),
        json!({"memories.use_memories": {"name": {
            "type": "legacyManagedConfigTomlFromFile", "file": "/etc/codex/managed_config.toml"
        }}}),
        vec![("memories.use_memories", Some("/etc/codex/managed_config.toml"))]
    )]
    #[case::on_key_false_in_user(
        true,
        json!({"features": {"memories": true}, "memories": {"generate_memories": false}}),
        json!({"memories.generate_memories": {"name": {
            "type": "user", "file": "/home/config.toml"
        }}}),
        vec![]
    )]
    #[case::off_feature_not_true(
        false,
        json!({"features": {"memories": false}, "memories": {"use_memories": true}}),
        json!({"memories.use_memories": {"name": {"type": "legacyManagedConfigTomlFromMdm"}}}),
        vec![]
    )]
    #[case::off_key_true_in_legacy_managed(
        false,
        json!({"features": {"memories": true}, "memories": {"generate_memories": true}}),
        json!({"memories.generate_memories": {"name": {"type": "legacyManagedConfigTomlFromMdm"}}}),
        vec![("memories.generate_memories", None)]
    )]
    #[case::off_key_true_in_project(
        false,
        json!({"features": {"memories": true}, "memories": {"use_memories": true}}),
        json!({"memories.use_memories": {"name": {
            "type": "project", "dotCodexFolder": "/w/.codex"
        }}}),
        vec![]
    )]
    fn each_press_names_the_memory_settings_that_outrank_it(
        #[case] is_enabled: bool,
        #[case] config: Value,
        #[case] origins: Value,
        #[case] expected: Vec<(&'static str, Option<&str>)>,
    ) {
        let read: CodexConfigRead<CodexMemorySwitchConfig> =
            serde_json::from_value(json!({"config": config, "origins": origins}))
                .expect("the read parses");
        let policy =
            MemoryPolicy::read(&read.config, &read.origins, &FeatureRequirements::default());
        let actual = policy.restriction(is_enabled).map(|key| {
            let file = read
                .origins
                .get(key)
                .and_then(|origin| origin.name.config_file(PathRules::Posix));
            (key, file)
        });
        assert_eq!(
            actual.into_iter().collect::<Vec<_>>(),
            expected
                .into_iter()
                .map(|(key, file)| (key, file.map(str::to_owned)))
                .collect::<Vec<_>>()
        );
    }
}
