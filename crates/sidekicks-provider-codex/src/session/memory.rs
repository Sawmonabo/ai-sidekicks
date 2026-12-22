//! A Codex session's Memory read, answered from the home its conversation runs in.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{
    SessionAutoMemory, SessionAutoMemoryReading, SessionMemoryEntry, SessionMemoryEntryKind,
    SessionMemoryHomeScope, SessionMemoryReadResponse,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_inspector::InspectedSession;

use crate::account::memory::{
    CodexMemorySettings, CodexMemoryStore, read_effective_config, read_memory_feature_switch,
    resolve_codex_memory_store,
};
use crate::config_read::{
    CodexConfigLayerSource, CodexConfigOrigin, read_codex_config, read_codex_requirements,
};
use crate::lifecycle::{CodexDriver, internal};
use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::thread::settings::memories::{
    CODEX_LEGACY_MEMORIES_FEATURE_KEY, CODEX_MEMORIES_FEATURE, CODEX_MEMORIES_FEATURE_KEY,
    CODEX_USE_MEMORIES_KEY,
};
use crate::thread::view::CodexThreadPaths;

mod conversation_modes;
mod home_flag;

#[derive(Deserialize, Default)]
struct CodexMemorySwitchConfig {
    features: Option<MemoryFeatures>,
    memories: Option<MemoryKeys>,
}

#[derive(Deserialize)]
struct MemoryFeatures {
    memories: Option<bool>,
    memory_tool: Option<bool>,
}

#[derive(Deserialize, Default)]
struct MemoryKeys {
    use_memories: Option<bool>,
    generate_memories: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct MemoryRequirements {
    feature_requirements: Option<HashMap<String, bool>>,
}

impl MemoryRequirements {
    fn pinned(&self, key: &str) -> Option<bool> {
        let requirements = self.feature_requirements.as_ref()?;
        if key == CODEX_MEMORIES_FEATURE_KEY {
            return requirements
                .get(CODEX_MEMORIES_FEATURE)
                .or_else(|| requirements.get(key))
                .copied();
        }
        requirements.get(key).copied()
    }
}

impl CodexMemorySwitchConfig {
    fn feature(&self) -> Option<bool> {
        let features = self.features.as_ref()?;
        features.memory_tool.or(features.memories)
    }

    fn feature_key(&self) -> &'static str {
        if self
            .features
            .as_ref()
            .is_some_and(|features| features.memory_tool.is_some())
        {
            CODEX_LEGACY_MEMORIES_FEATURE_KEY
        } else {
            CODEX_MEMORIES_FEATURE_KEY
        }
    }
}

// A thread's session flags win over the project and user settings. Managed overrides still
// win, and config/read omits origins for requirement-pinned keys.
fn held_setting(
    origins: &HashMap<String, CodexConfigOrigin>,
    requirements: &MemoryRequirements,
    key: &str,
    configured: Option<bool>,
) -> Option<bool> {
    requirements.pinned(key).or_else(|| {
        configured.filter(|_| {
            origins.get(key).is_none_or(|origin| {
                matches!(
                    origin.name.kind.as_str(),
                    CodexConfigLayerSource::LEGACY_MANAGED_FILE_KIND
                        | CodexConfigLayerSource::LEGACY_MANAGED_MDM_KIND
                )
            })
        })
    })
}

impl CodexDriver {
    /// The session's Memory section: the home its conversation runs in and whether that home's
    /// store is shared across accounts, the switch as the conversation runs it, one row per
    /// instruction file its conversation was last named, then the store Codex picks for it and the
    /// other store where that folder exists. One `config/read` for the session's folder and one
    /// feature list; no conversation is started; the home's service is started where it is down.
    /// Fails as that start or either read fails.
    pub(crate) async fn read_session_memory(
        &self,
        session: &InspectedSession,
    ) -> Result<SessionMemoryReadResponse, DriverError> {
        let live = self.sessions.views.conversation(session.session_id);
        let service = self.inspected_service(session, live.as_ref()).await?;
        let connection = service.connection()?;
        let read =
            read_codex_config::<Value>(&connection, Some(session.working_folder.as_path()), false)
                .await?;
        let requirements = read_codex_requirements::<MemoryRequirements>(&connection)
            .await?
            .unwrap_or_default();
        let config: CodexMemorySwitchConfig =
            read_effective_config(read.config.clone()).map_err(internal)?;
        // A loaded conversation's feature is Codex's answer for it, the key it was sent included;
        // one the service no longer holds reads as a session with none loaded.
        let conversation_feature = match &live {
            Some(view) => {
                match read_memory_feature_switch(&connection, Some(view.thread_id.clone())).await {
                    Ok(is_on) => Some(is_on),
                    Err(error) if error.is_thread_not_found() => None,
                    Err(error) => return Err(error.into()),
                }
            }
            None => None,
        };
        let is_feature_on = match conversation_feature {
            Some(is_on) => is_on,
            None => {
                let held = requirements.pinned(CODEX_MEMORIES_FEATURE_KEY).or_else(|| {
                    held_setting(
                        &read.origins,
                        &requirements,
                        config.feature_key(),
                        config.feature(),
                    )
                });
                match held.or(session.auto_memory).or(config.feature()) {
                    Some(enabled) => enabled,
                    None => read_memory_feature_switch(&connection, None).await?,
                }
            }
        };
        let configured = config.memories.and_then(|memory| memory.use_memories);
        let uses_memories = read_uses_memories(
            &read.origins,
            &requirements,
            configured,
            session.auto_memory,
        );
        let settings = CodexMemorySettings::read(read.config, is_feature_on).map_err(internal)?;
        compose_codex_memory_read(
            session.session_id,
            service.home(),
            settings,
            is_feature_on && uses_memories,
            self.sessions.views.thread_paths(session.session_id),
        )
        .await
    }
}

fn read_uses_memories(
    origins: &HashMap<String, CodexConfigOrigin>,
    requirements: &MemoryRequirements,
    configured: Option<bool>,
    auto_memory: Option<bool>,
) -> bool {
    held_setting(origins, requirements, CODEX_USE_MEMORIES_KEY, configured)
        .or(auto_memory)
        .or(configured)
        .unwrap_or(true)
}

// The Memory section of `session_id` in `home` under `settings`: a file row per path `kept`
// holds, then a folder row for the store Codex resolves and one for the other store where its
// folder is there, a failed check counting as not there; `listed_at_next_start` where no
// conversation of the session was kept. Fails as a path is not one the wire carries.
async fn compose_codex_memory_read(
    session_id: SessionId,
    home: &CodexServiceHome,
    settings: CodexMemorySettings,
    is_enabled: bool,
    kept: Option<CodexThreadPaths>,
) -> Result<SessionMemoryReadResponse, DriverError> {
    let store = resolve_codex_memory_store(&home.codex_home, settings).await;
    let other_store = match store {
        CodexMemoryStore::First => CodexMemoryStore::Second,
        CodexMemoryStore::Second => CodexMemoryStore::First,
    };
    let listed_at_next_start = kept.is_none();
    let mut rows: Vec<(String, SessionMemoryEntryKind)> = kept
        .into_iter()
        .flat_map(|paths| paths.instruction_sources)
        .map(|path| (path, SessionMemoryEntryKind::File))
        .collect();
    rows.push((
        home.codex_home
            .join(store.folder_name())
            .to_string_lossy()
            .into_owned(),
        SessionMemoryEntryKind::Folder,
    ));
    let other_folder = home.codex_home.join(other_store.folder_name());
    if matches!(tokio::fs::try_exists(&other_folder).await, Ok(true)) {
        rows.push((
            other_folder.to_string_lossy().into_owned(),
            SessionMemoryEntryKind::Folder,
        ));
    }
    let entries = rows
        .into_iter()
        .map(|(path, kind)| {
            Ok(SessionMemoryEntry {
                path: FilesystemPath::new(path).map_err(internal)?,
                kind,
            })
        })
        .collect::<Result<Vec<_>, DriverError>>()?;
    let home_scope = match &home.kind {
        CodexHomeKind::Switching => SessionMemoryHomeScope::SharedAcrossAccounts,
        CodexHomeKind::Account(_)
        | CodexHomeKind::ApiKeyAccount(_)
        | CodexHomeKind::PersonalFolder
        | CodexHomeKind::CapabilityRead
        | CodexHomeKind::McpSignIn
        | CodexHomeKind::RemovedAccount
        | CodexHomeKind::TokenStatusRead => SessionMemoryHomeScope::Account,
    };
    Ok(SessionMemoryReadResponse {
        session_id,
        home: FilesystemPath::new(home.codex_home.to_string_lossy().into_owned())
            .map_err(internal)?,
        home_scope,
        auto_memory: SessionAutoMemory {
            // Codex takes a change of the switch at every press; it gives no words for its state.
            reading: SessionAutoMemoryReading::Read {
                enabled: is_enabled,
                can_change: true,
                status: None,
            },
            enabled_at_next_turn: None,
        },
        entries,
        listed_at_next_start,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use serde_json::json;
    use sidekicks_contracts::provider::account::record::ProviderAccountId;
    use sidekicks_contracts::session::inspector::{
        SessionAutoMemoryReading, SessionMemoryEntry, SessionMemoryEntryKind,
        SessionMemoryHomeScope, SessionMemoryReadResponse,
    };
    use sidekicks_provider::driver::session_control::SessionAccountPin;
    use sidekicks_provider::driver::session_inspector::InspectedSession;
    use sidekicks_provider::driver::test_registry::new_session_id;

    use super::{MemoryRequirements, compose_codex_memory_read, read_uses_memories};
    use crate::account::memory::CodexMemorySettings;
    use crate::service::home::{CodexConversationHome, CodexHomeKind, CodexServiceHome};
    use crate::thread::view::CodexThreadPaths;

    // Kills reading a following session's memory in its account's home, and a fixed `account`.
    #[tokio::test]
    async fn a_session_following_the_current_account_reads_the_switching_homes_shared_store() {
        let folder = tempfile::tempdir().expect("the test makes a folder");
        let session = InspectedSession {
            session_id: new_session_id(),
            provider_account_id: ProviderAccountId::new("account-a".to_owned())
                .expect("an account id"),
            account_pin: SessionAccountPin::FollowsCurrent,
            runtime_metadata: None,
            working_folder: folder.path().join("work"),
            auto_memory: None,
        };
        assert_eq!(
            CodexConversationHome::of_inspected(&session),
            CodexConversationHome::Switching
        );

        let home = home_of(folder.path(), CodexHomeKind::Switching);
        let response = read(&home, false, None).await;

        assert_eq!(response.home.as_str(), home.codex_home.to_string_lossy());
        assert_eq!(
            response.home_scope,
            SessionMemoryHomeScope::SharedAcrossAccounts
        );
    }

    // Kills answering no rows for a session with no conversation, or the flag false.
    #[tokio::test]
    async fn a_session_with_no_loaded_conversation_answers_the_store_listed_at_next_start() {
        let folder = tempfile::tempdir().expect("the test makes a folder");
        let home = home_of(folder.path(), account_kind());

        let response = read(&home, false, None).await;

        assert_eq!(
            response.entries,
            vec![folder_row(&home.codex_home.join("memories"))]
        );
        assert!(response.listed_at_next_start);
    }

    // Kills dropping the instruction files a loaded conversation's reply named from the read.
    #[tokio::test]
    async fn a_conversations_kept_instruction_files_are_its_rows() {
        let folder = tempfile::tempdir().expect("the test makes a folder");
        let home = home_of(folder.path(), account_kind());
        let paths = CodexThreadPaths {
            instruction_sources: vec![
                "/work/AGENTS.md".to_owned(),
                "/work/repository/AGENTS.md".to_owned(),
            ],
            cwd: Some("/work/repository".to_owned()),
        };

        let response = read(&home, false, Some(paths)).await;

        assert_eq!(
            response.entries,
            vec![
                file_row("/work/AGENTS.md"),
                file_row("/work/repository/AGENTS.md"),
                folder_row(&home.codex_home.join("memories")),
            ]
        );
        assert!(!response.listed_at_next_start);
    }

    // Kills a fixed `memories/`: an On switch turns the feature on for its conversation, which
    // `config/read` on the home never shows, and with no `memories/` folder Codex picks
    // `memories_v2/`; the first store's folder made, Codex keeps to it.
    #[tokio::test]
    async fn the_store_is_the_one_codex_resolves_for_the_conversation() {
        let folder = tempfile::tempdir().expect("the test makes a folder");
        let home = home_of(folder.path(), account_kind());

        let response = read(&home, true, None).await;
        assert_eq!(
            response.entries,
            vec![folder_row(&home.codex_home.join("memories_v2"))]
        );
        assert!(matches!(
            response.auto_memory.reading,
            SessionAutoMemoryReading::Read { enabled: true, .. }
        ));

        std::fs::create_dir_all(home.codex_home.join("memories")).expect("the test makes a folder");
        let response = read(&home, true, None).await;
        assert_eq!(
            response.entries,
            vec![folder_row(&home.codex_home.join("memories"))]
        );
    }

    // The read of `home` for a session whose switch is `On` where `is_on` and never set otherwise,
    // over an effective config that sets no memory key and a home with the feature off.
    async fn read(
        home: &CodexServiceHome,
        is_on: bool,
        kept: Option<CodexThreadPaths>,
    ) -> SessionMemoryReadResponse {
        let config = json!({});
        let auto_memory = is_on.then_some(true);
        let is_feature_on = auto_memory.unwrap_or_default();
        let uses_memories = read_uses_memories(
            &HashMap::new(),
            &MemoryRequirements::default(),
            None,
            auto_memory,
        );
        let settings = CodexMemorySettings::read(config, is_feature_on).expect("the config reads");
        let is_enabled = is_feature_on && uses_memories;
        compose_codex_memory_read(new_session_id(), home, settings, is_enabled, kept)
            .await
            .expect("the read answers")
    }

    fn home_of(folder: &Path, kind: CodexHomeKind) -> CodexServiceHome {
        let codex_home = folder.join("home");
        std::fs::create_dir_all(&codex_home).expect("the test makes a folder");
        CodexServiceHome { codex_home, kind }
    }

    fn account_kind() -> CodexHomeKind {
        CodexHomeKind::Account(ProviderAccountId::new("account-a".to_owned()).expect("an id"))
    }

    fn folder_row(path: &Path) -> SessionMemoryEntry {
        row(&path.to_string_lossy(), SessionMemoryEntryKind::Folder)
    }

    fn file_row(path: &str) -> SessionMemoryEntry {
        row(path, SessionMemoryEntryKind::File)
    }

    fn row(path: &str, kind: SessionMemoryEntryKind) -> SessionMemoryEntry {
        SessionMemoryEntry {
            path: sidekicks_contracts::free_form_string::FilesystemPath::new(path.to_owned())
                .expect("a path"),
            kind,
        }
    }
}
