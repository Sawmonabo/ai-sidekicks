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

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    CONFIG_VALUE_WRITE_METHOD, ConfigValueWriteParams, MergeStrategy,
};
use crate::config_read::{
    CONFIG_REQUIREMENT_READONLY_CODE, CONFIG_VALIDATION_ERROR_CODE, CONFIG_WRITE_ERROR_CODE_MEMBER,
    CodexConfigLayerSource, CodexConfigRead, read_codex_config,
};
use crate::session::errors::{CODEX_INVALID_REQUEST_CODE, CodexError};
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

/// Applies a press of the switch to `is_enabled` in the home `connection`'s service runs: an On
/// press whose home's config for `folder` lacks `features.memories = true` writes it into that
/// home's own config, never false; then every memory setting that keeps the switch from holding is
/// named. A write Codex refuses as invalid or held by a requirement is named, and the press goes
/// on. Fails as a read fails or the write fails otherwise, so the caller moves its sends back.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the session's memory switch press calls it after its sends"
    )
)]
pub(crate) async fn apply_codex_memory_home_flag(
    connection: &CodexAppServerConnection,
    folder: &Path,
    is_enabled: bool,
) -> Result<Vec<OutrankedMemorySetting>, CodexError> {
    let read = read_codex_config::<Value>(connection, Some(folder), false).await?;
    if !is_enabled || is_feature_on(&read.config) {
        return Ok(read_outranked_memory_settings(&read, is_enabled));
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
    if let Err(error) = written {
        if !is_refused_by_codex_rules(&error) {
            return Err(error);
        }
        let mut outranked = read_outranked_memory_settings(&read, is_enabled);
        if !outranked
            .iter()
            .any(|setting| setting.key == CODEX_MEMORIES_FEATURE_KEY)
        {
            outranked.push(OutrankedMemorySetting {
                key: CODEX_MEMORIES_FEATURE_KEY,
                file: None,
            });
        }
        return Ok(outranked);
    }
    // Codex reloads nothing on a write; the read after it answers what the home now holds.
    let read = read_codex_config::<Value>(connection, Some(folder), false).await?;
    Ok(read_outranked_memory_settings(&read, is_enabled))
}

/// The notice of `setting`, posted for `session_id` in `agent_id`'s transcript.
#[expect(dead_code, reason = "the session's memory switch press posts it")]
pub(crate) fn compose_outranked_memory_notice(
    session_id: SessionId,
    agent_id: AgentId,
    setting: &OutrankedMemorySetting,
) -> SettingsIgnoredAtKeyNotice {
    SettingsIgnoredAtKeyNotice {
        session_id,
        kind: SettingsIgnoredKind::Value,
        provider: DESCRIPTOR.provider_id(),
        agent_id,
        file: setting
            .file
            .clone()
            .and_then(|file| FilesystemPath::new(file).ok()),
        key: ComposedText::new(setting.key.to_owned()),
        line: None,
        text: None,
    }
}

// The memory settings in `read` that keep the switch at `is_enabled` from holding. On: the
// feature not true where any layer sets it, and either memory key false where a legacy managed
// layer sets it. Off: with the feature true, either memory key true where a legacy managed layer
// sets it. A key a lower layer sets is outranked by the conversation's own keys and names nothing.
fn read_outranked_memory_settings(
    read: &CodexConfigRead<Value>,
    is_enabled: bool,
) -> Vec<OutrankedMemorySetting> {
    let is_feature_on = is_feature_on(&read.config);
    if !is_enabled && !is_feature_on {
        return Vec::new();
    }
    let mut outranked = Vec::new();
    if is_enabled
        && !is_feature_on
        && let Some(origin) = read.origins.get(CODEX_MEMORIES_FEATURE_KEY)
    {
        outranked.push(OutrankedMemorySetting {
            key: CODEX_MEMORIES_FEATURE_KEY,
            file: origin.name.config_file(PathRules::NATIVE),
        });
    }
    for (key, member) in [
        (CODEX_USE_MEMORIES_KEY, "use_memories"),
        (CODEX_GENERATE_MEMORIES_KEY, "generate_memories"),
    ] {
        let value = read
            .config
            .get("memories")
            .and_then(|memories| memories.get(member))
            .and_then(Value::as_bool);
        let Some(origin) = read.origins.get(key) else {
            continue;
        };
        let is_legacy_managed = origin.name.kind
            == CodexConfigLayerSource::LEGACY_MANAGED_FILE_KIND
            || origin.name.kind == CodexConfigLayerSource::LEGACY_MANAGED_MDM_KIND;
        if is_legacy_managed && value == Some(!is_enabled) {
            outranked.push(OutrankedMemorySetting {
                key,
                file: origin.name.config_file(PathRules::NATIVE),
            });
        }
    }
    outranked
}

// Whether `config`, an effective config, sets `features.memories` to true.
fn is_feature_on(config: &Value) -> bool {
    config
        .get("features")
        .and_then(|features| features.get("memories"))
        .and_then(Value::as_bool)
        == Some(true)
}

// Whether Codex refused the write by its own rules: the config would no longer validate, or a
// requirement holds the key read-only.
fn is_refused_by_codex_rules(error: &CodexError) -> bool {
    let CodexError::ProviderRequest { code, data, .. } = error else {
        return false;
    };
    let write_error_code = data
        .as_deref()
        .and_then(|data| data.get(CONFIG_WRITE_ERROR_CODE_MEMBER))
        .and_then(Value::as_str)
        .filter(|_code| *code == CODEX_INVALID_REQUEST_CODE);
    matches!(
        write_error_code,
        Some(CONFIG_VALIDATION_ERROR_CODE | CONFIG_REQUIREMENT_READONLY_CODE)
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use rstest::rstest;
    use serde_json::{Value, json};

    use super::{
        OutrankedMemorySetting, apply_codex_memory_home_flag, read_outranked_memory_settings,
    };
    use crate::config_read::CodexConfigRead;
    use crate::transport::connection::scripted_service::scripted_connection;

    /// How long a press and its script run before the test fails instead of hanging.
    const SCRIPT_WAIT: Duration = Duration::from_secs(10);

    // Kills writing false, writing on every press, writing on an Off press, and skipping the read
    // after the write.
    #[tokio::test]
    async fn only_the_first_on_writes_the_feature_into_the_home() {
        let (connection, mut script, _frames) = scripted_connection();
        let folder = Path::new("/work");
        let first_on = async {
            let read = script.next_sent().await;
            assert_eq!(read["method"], "config/read", "{read}");
            assert_eq!(read["params"]["cwd"], "/work", "{read}");
            script.answer(&read, &json!({"config": {}, "origins": {}}));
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

        for is_enabled in [true, false] {
            let later = async {
                let read = script.next_sent().await;
                assert_eq!(read["method"], "config/read", "{read}");
                script.answer(&read, &on_in_user());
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

    // Kills checking the feature alone or on an Off press, counting a `user` origin as outranking
    // the conversation's keys, and a missing check.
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
        let read: CodexConfigRead<Value> =
            serde_json::from_value(json!({"config": config, "origins": origins}))
                .expect("the read parses");
        let expected: Vec<OutrankedMemorySetting> = expected
            .into_iter()
            .map(|(key, file)| OutrankedMemorySetting {
                key,
                file: file.map(str::to_owned),
            })
            .collect();
        assert_eq!(read_outranked_memory_settings(&read, is_enabled), expected);
    }
}
