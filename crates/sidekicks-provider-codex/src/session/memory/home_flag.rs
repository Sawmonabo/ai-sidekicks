//! What a press of a Codex session's memory switch does in its home beyond the conversation's own
//! keys: the first On writes Codex's memories feature on there, and every press names each memory
//! setting a layer above the conversation's keys, or a refusal of the write, keeps from the switch.

use std::path::Path;

use serde_json::Value;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::controls::events::{
    SettingsIgnoredAtKeyNotice, SettingsIgnoredKind,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_platforms::PathRules;

use super::{CodexMemorySwitchConfig, MemoryRequirements, held_setting};
use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    CONFIG_VALUE_WRITE_METHOD, ConfigValueWriteParams, MergeStrategy,
};
use crate::config_read::{
    CODEX_INTERNAL_ERROR_CODE, CONFIG_REQUIREMENT_READONLY_CODE, CONFIG_VALIDATION_ERROR_CODE,
    CodexConfigLayerSource, CodexConfigRead, config_write_error_code, read_codex_config,
    read_codex_requirements,
};
use crate::session::errors::CodexError;
use crate::thread::settings::memories::{
    CODEX_GENERATE_MEMORIES_KEY, CODEX_MEMORIES_FEATURE_KEY, CODEX_USE_MEMORIES_KEY,
};
use crate::transport::connection::CodexAppServerConnection;

/// A memory setting the switch's press does not decide: its dotted key and the file of the layer
/// that sets it, `None` where that layer is written in no file or Codex refused the write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutrankedMemorySetting {
    /// The setting's dotted key.
    pub(crate) key: &'static str,
    /// The file the setting is written in, where one is known.
    pub(crate) file: Option<String>,
}

/// Writes the home flag only on a first On the home can take. A managed refusal names the
/// setting instead. Other failures let the caller put each conversation back.
pub(super) async fn apply_codex_memory_home_flag(
    connection: &CodexAppServerConnection,
    folder: &Path,
    is_enabled: bool,
) -> Result<Vec<OutrankedMemorySetting>, CodexError> {
    let read =
        read_codex_config::<CodexMemorySwitchConfig>(connection, Some(folder), false).await?;
    let requirements = read_codex_requirements::<MemoryRequirements>(connection)
        .await?
        .unwrap_or_default();
    let outranked = |read| read_outranked_memory_settings(read, &requirements, is_enabled);
    if !is_enabled
        || requirements.pinned(CODEX_MEMORIES_FEATURE_KEY).is_some()
        || read
            .config
            .features
            .as_ref()
            .is_some_and(|features| features.memories == Some(true))
        || read
            .origins
            .get(CODEX_MEMORIES_FEATURE_KEY)
            .is_some_and(|origin| origin.name.kind != CodexConfigLayerSource::USER_KIND)
    {
        return Ok(outranked(&read));
    }
    let written = connection
        .request(
            CONFIG_VALUE_WRITE_METHOD,
            &ConfigValueWriteParams {
                key_path: CODEX_MEMORIES_FEATURE_KEY.to_owned(),
                value: Value::Bool(true),
                merge_strategy: MergeStrategy::Replace,
                file_path: None,
                expected_version: None,
            },
        )
        .await;
    let uncertain = if let Err(error) = written {
        if matches!(
            config_write_error_code(&error),
            Some(CONFIG_VALIDATION_ERROR_CODE | CONFIG_REQUIREMENT_READONLY_CODE)
        ) {
            let mut notices = outranked(&read);
            notices.retain(|setting| setting.key != CODEX_MEMORIES_FEATURE_KEY);
            notices.push(OutrankedMemorySetting {
                key: CODEX_MEMORIES_FEATURE_KEY,
                file: None,
            });
            return Ok(notices);
        }
        if !matches!(
            error,
            CodexError::ProviderRequest {
                code: CODEX_INTERNAL_ERROR_CODE,
                ..
            } | CodexError::Unanswered { .. }
        ) {
            return Err(error);
        }
        Some(error)
    } else {
        None
    };
    // An internal error or lost reply may follow a landed write. A confirmed successful
    // write stays applied even if a follow-up read cannot confirm its effective value.
    match read_codex_config::<CodexMemorySwitchConfig>(connection, Some(folder), false).await {
        Ok(after) => {
            if after
                .config
                .features
                .as_ref()
                .and_then(|features| features.memories)
                != Some(true)
                && let Some(error) = uncertain
            {
                return Err(error);
            }
            Ok(outranked(&after))
        }
        Err(_unreadable) => {
            if let Some(error) = uncertain {
                return Err(error);
            }
            tracing::warn!("Could not read the home after enabling Codex memories");
            let mut notices = outranked(&read);
            notices.retain(|setting| setting.key != CODEX_MEMORIES_FEATURE_KEY);
            Ok(notices)
        }
    }
}

/// Names the key and its file if the provider supplied one. Fails on an invalid file path.
pub(super) fn compose_outranked_memory_notice(
    session_id: SessionId,
    agent_id: AgentId,
    setting: OutrankedMemorySetting,
) -> Result<SettingsIgnoredAtKeyNotice, sidekicks_provider::driver::contract::error::DriverError> {
    Ok(SettingsIgnoredAtKeyNotice {
        session_id,
        kind: SettingsIgnoredKind::Value,
        provider: DESCRIPTOR.provider_id(),
        agent_id,
        file: setting
            .file
            .map(FilesystemPath::new)
            .transpose()
            .map_err(crate::lifecycle::internal)?,
        key: ComposedText::new(setting.key.to_owned()),
        line: None,
        text: None,
    })
}

fn read_outranked_memory_settings(
    read: &CodexConfigRead<CodexMemorySwitchConfig>,
    requirements: &MemoryRequirements,
    is_enabled: bool,
) -> Vec<OutrankedMemorySetting> {
    let feature_pin = requirements.pinned(CODEX_MEMORIES_FEATURE_KEY);
    let feature = feature_pin.or(read.config.feature()) == Some(true);
    if !is_enabled && !feature {
        return Vec::new();
    }
    let mut outranked = Vec::new();
    let mut note = |key: &'static str| {
        let file = read
            .origins
            .get(key)
            .filter(|_| requirements.pinned(key).is_none())
            .and_then(|origin| {
                let rules = if origin
                    .name
                    .dot_codex_folder
                    .as_deref()
                    .is_some_and(|folder| {
                        PathRules::Posix.is_absolute(folder)
                            && !PathRules::NATIVE.names_complete_location(folder)
                    }) {
                    PathRules::Posix
                } else {
                    PathRules::NATIVE
                };
                origin.name.config_file(rules)
            });
        outranked.push(OutrankedMemorySetting { key, file });
    };
    if is_enabled && !feature {
        if feature_pin.is_some() {
            note(CODEX_MEMORIES_FEATURE_KEY);
        } else if read.origins.contains_key(read.config.feature_key()) {
            note(read.config.feature_key());
        }
    }
    let memory = read.config.memories.as_ref();
    for (key, value) in [
        (
            CODEX_USE_MEMORIES_KEY,
            memory.and_then(|table| table.use_memories),
        ),
        (
            CODEX_GENERATE_MEMORIES_KEY,
            memory.and_then(|table| table.generate_memories),
        ),
    ] {
        if held_setting(&read.origins, requirements, key, value) == Some(!is_enabled) {
            note(key);
        }
    }
    outranked
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use rstest::rstest;
    use serde_json::{Value, json};

    use super::{CodexMemorySwitchConfig, MemoryRequirements};
    use super::{
        OutrankedMemorySetting, apply_codex_memory_home_flag, read_outranked_memory_settings,
    };
    use crate::config_read::CodexConfigRead;
    use crate::transport::connection::scripted_service::scripted_connection;

    /// How long a press and its script run before the test fails instead of hanging.
    const SCRIPT_WAIT: Duration = Duration::from_secs(10);

    // Only one press writes, and the driver's follow-up read sees it.
    #[tokio::test]
    async fn only_the_first_on_writes_the_feature_into_the_home() {
        let (connection, mut script, _frames) = scripted_connection();
        let folder = Path::new("/work");
        let first_on = async {
            let read = script.next_sent().await;
            assert_eq!(read["method"], "config/read", "{read}");
            assert_eq!(read["params"]["cwd"], "/work", "{read}");
            script.answer(&read, &json!({"config": {}, "origins": {}}));
            let requirements = script.next_sent().await;
            assert_eq!(requirements["method"], "configRequirements/read");
            script.answer(&requirements, &json!({"requirements": null}));
            let write = script.next_sent().await;
            assert_eq!(write["method"], "config/value/write", "{write}");
            assert_eq!(write["params"]["keyPath"], "features.memories", "{write}");
            assert_eq!(write["params"]["value"], true, "{write}");
            script.answer(
                &write,
                &json!({"status": "ok", "version": "v2", "filePath": "/h"}),
            );
            let reread = script.next_sent().await;
            assert_eq!(reread["method"], "config/read", "{reread}");
            script.answer(&reread, &on_in_user());
        };
        let (outranked, ()) = tokio::time::timeout(SCRIPT_WAIT, async {
            tokio::join!(
                apply_codex_memory_home_flag(&connection, folder, true),
                first_on
            )
        })
        .await
        .expect("the press and its script settle");
        assert_eq!(outranked.expect("the press applies"), vec![]);

        for (is_enabled, feature) in [(true, true), (false, true), (false, false)] {
            let later = async {
                let read = script.next_sent().await;
                assert_eq!(read["method"], "config/read", "{read}");
                let mut config = on_in_user();
                config["config"]["features"]["memories"] = json!(feature);
                script.answer(&read, &config);
                let requirements = script.next_sent().await;
                assert_eq!(requirements["method"], "configRequirements/read");
                script.answer(&requirements, &json!({"requirements": null}));
            };
            let (outranked, ()) = tokio::time::timeout(SCRIPT_WAIT, async {
                tokio::join!(
                    apply_codex_memory_home_flag(&connection, folder, is_enabled),
                    later
                )
            })
            .await
            .expect("the press and its script settle");
            assert_eq!(outranked.expect("the press applies"), vec![]);
            assert!(
                script.sent.try_recv().is_err(),
                "a home with the feature on is written nothing"
            );
        }
    }

    // A home whose own config sets the feature on.
    fn on_in_user() -> Value {
        json!({
            "config": {"features": {"memories": true}},
            "origins": {"features.memories": {"name": {"type": "user", "file": "/h/config.toml"}}},
        })
    }

    // A conversation can override the user layer but not a managed setting.
    #[rstest]
    #[case::on_feature_true(true, json!({"features": {"memories": true}}), json!({}), vec![])]
    #[case::on_feature_false_in_user(
        true,
        json!({"features": {"memories": false}}),
        json!({"features.memories": {"name": {"type": "user", "file": "/home/config.toml"}}}),
        vec![("features.memories", Some("/home/config.toml"))]
    )]
    #[case::on_feature_false_in_project(
        true,
        json!({"features": {"memories": false}}),
        json!({"features.memories": {"name": {
            "type": "project", "dotCodexFolder": "/work/.codex"
        }}}),
        vec![("features.memories", Some("/work/.codex/config.toml"))]
    )]
    #[case::on_feature_false_in_mdm(
        true,
        json!({"features": {"memories": false}}),
        json!({"features.memories": {"name": {"type": "mdm"}}}),
        vec![("features.memories", None)]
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
        json!({"memories": {"use_memories": true}}),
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
        let expected: Vec<OutrankedMemorySetting> = expected
            .into_iter()
            .map(|(key, file)| OutrankedMemorySetting {
                key,
                file: file.map(str::to_owned),
            })
            .collect();
        assert_eq!(
            read_outranked_memory_settings(&read, &MemoryRequirements::default(), is_enabled),
            expected
        );
    }
}
