//! A Codex session's Memory read, answered from the home its conversation runs in.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{
    SessionAutoMemory, SessionAutoMemoryReading, SessionMemoryEntry, SessionMemoryEntryKind,
    SessionMemoryHomeScope, SessionMemoryReadResponse,
};
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_inspector::InspectedSession;

use super::errors::CodexError;
use super::establishment::mcp_read::CodexCall;
use super::slots::no_live_session_refusal;
use crate::account::memory::{
    CodexMemorySettings, CodexMemoryStore, read_effective_config, resolve_codex_memory_store,
};
use crate::app_server_protocol::EXPERIMENTAL_FEATURE_LIST_METHOD;
use crate::config_read::{
    FeatureRequirements, read_codex_config, read_codex_requirements, read_feature_switch,
};
use crate::lifecycle::{CodexDriver, internal};
use crate::plugins::accounts::files::FileHomes;
use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::thread::settings::memories::CODEX_MEMORIES_FEATURE;
use crate::thread::view::{CodexThreadPaths, read_thread_paths};
use crate::transport::connection::CodexAppServerConnection;

mod conversation_modes;
mod policy;

pub(super) use policy::{
    CodexMemorySwitchConfig, MemoryPolicy, ProjectDefaults, launch_policy, other_home_restriction,
};

// Pinned conversations keep their own payer. A dormant conversation in a switching home
// retains its history there, but only the currently confirmed account can answer for that home.
struct MemoryHome {
    service: Arc<CodexService>,
    account: ProviderAccountId,
    connection: Arc<CodexAppServerConnection>,
    _payer: CodexTurnLease,
}

impl MemoryHome {
    fn hold(
        service: Arc<CodexService>,
        session_id: SessionId,
        recorded: &ProviderAccountId,
        live: Option<&ProviderAccountId>,
    ) -> Result<Self, CodexError> {
        let account = match live {
            Some(account) => account.clone(),
            None if service.home().kind == CodexHomeKind::Switching => service
                .provider_account_id()
                .ok_or_else(|| no_live_session_refusal(session_id))?,
            None => recorded.clone(),
        };
        let connection = service.connection()?;
        let payer = CodexCall::new(&service, &account, &connection)?.hold()?;
        Ok(Self {
            service,
            account,
            connection,
            _payer: payer,
        })
    }

    fn check(&self) -> Result<(), CodexError> {
        CodexCall::new(&self.service, &self.account, &self.connection).map(drop)
    }

    async fn launch_restriction(
        &self,
        services: &CodexServiceRegistry,
        folder: &Path,
    ) -> Result<Option<ComposedText>, CodexError> {
        let guest = self.service.settings_guest(&self.account).await?;
        let reason = other_home_restriction(
            services,
            &self.service,
            &self.account,
            guest.as_ref(),
            folder,
        )
        .await?;
        self.service.check_personal_home()?;
        self.check()?;
        Ok(reason)
    }
}

async fn feature_switch(
    connection: &CodexAppServerConnection,
    thread_id: Option<String>,
) -> Result<Option<bool>, CodexError> {
    match read_feature_switch(connection, thread_id, CODEX_MEMORIES_FEATURE).await {
        Err(error) if error.unsupported_method() == Some(EXPERIMENTAL_FEATURE_LIST_METHOD) => {
            Ok(None)
        }
        result => result,
    }
}

impl CodexService {
    /// Record the original file at the time of the reply. An account change
    /// after this thread closes cannot redirect its retained Memory entries.
    pub(super) fn personal_thread_paths(
        &self,
        reply: &serde_json::value::RawValue,
    ) -> CodexThreadPaths {
        if let Some((thread, path)) = crate::thread::view::read_thread_file(reply) {
            let dependencies = self.dependencies();
            let path = match dependencies.guest.as_ref() {
                Some(guest) => guest.host_path(&path),
                None => path,
            };
            dependencies.exports.thread_file(self.id(), thread, path);
        }
        let mut paths = read_thread_paths(reply);
        if let Some(homes) = FileHomes::selected(self) {
            for path in &mut paths.instruction_sources {
                if let Some(source) = homes.instruction_source(path) {
                    *path = source;
                }
            }
        }
        paths
    }
}

impl CodexDriver {
    /// The session's Memory section: the home its conversation runs in and whether that home's
    /// store is shared across accounts, the switch as the conversation runs it, one row per
    /// instruction file its conversation was last named, then the store Codex picks for it and the
    /// other store where that folder exists. For a dormant thread, check managed launch
    /// settings before reporting On. Fails if a requested service or setting cannot be read.
    pub(crate) async fn read_session_memory(
        &self,
        session: &InspectedSession,
    ) -> Result<SessionMemoryReadResponse, DriverError> {
        if self.sessions.views.service(session.session_id).is_some() {
            self.parts()?.config_forks.join(session.session_id).await;
        }
        let live = self.sessions.views.conversation(session.session_id);
        let service = self.inspected_service(session, live.as_ref()).await?;
        let home = MemoryHome::hold(
            service,
            session.session_id,
            &session.provider_account_id,
            live.as_ref().map(|view| &view.provider_account_id),
        )?;
        let connection = &home.connection;
        let folder = sidekicks_platforms::wsl::process_path(&session.working_folder);
        let read = read_codex_config::<Value>(connection, Some(Path::new(&folder)), false).await?;
        let requirements = read_codex_requirements::<FeatureRequirements>(connection)
            .await?
            .unwrap_or_default();
        let config: CodexMemorySwitchConfig =
            read_effective_config(read.config.clone()).map_err(internal)?;
        let policy = MemoryPolicy::read(&config, &read.origins, &requirements);
        let mut pending = None;
        // Only the live thread's feature list includes its session flags. A fresh default
        // cannot describe the current thread or a change still waiting for a fork.
        let loaded = if let Some(view) = &live {
            match feature_switch(connection, Some(view.thread_id.clone())).await {
                Ok(feature) => {
                    if feature.is_some()
                        && !policy.blocked()
                        && view.memory_restriction.is_none()
                        && view.requested_memory != view.loaded_memory
                    {
                        pending = view.requested_memory;
                    }
                    Some((feature, view.loaded_memory))
                }
                Err(error) if error.is_missing_thread(&view.thread_id) => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let (feature, choice) = if let Some(loaded) = loaded {
            loaded
        } else {
            let native = feature_switch(connection, None).await?;
            let mut choice = session.auto_memory;
            if native.is_some_and(|native| policy.feature(&config, choice, native))
                && (policy.blocked()
                    || home
                        .launch_restriction(&self.registry, Path::new(&folder))
                        .await?
                        .is_some())
            {
                choice = Some(false);
            }
            (
                native.map(|native| policy.feature(&config, choice, native)),
                choice,
            )
        };
        let settings =
            CodexMemorySettings::read(read.config, feature.unwrap_or(false)).map_err(internal)?;
        let enabled = feature.map(|feature| policy.enabled(&config, choice, feature));
        let mut response = compose_codex_memory_read(
            session.session_id,
            home.service.home(),
            settings,
            enabled,
            self.sessions.views.thread_paths(session.session_id),
        )
        .await?;
        let service = home.service.dependencies();
        sidekicks_provider::account::memory_import::ProjectNotes::exclude_reported(
            &service.data_folder,
            service.guest.as_deref(),
            &mut response.entries,
        )
        .map_err(internal)?;
        if enabled == Some(true)
            && loaded.is_some()
            && let Some(view) = live
            && let Some(notes) = view.project_notes
            && view.memory_restriction.is_none()
            && home
                .launch_restriction(&self.registry, Path::new(&folder))
                .await?
                .is_none()
            && notes
                .current(
                    &service.pool,
                    session.session_id,
                    &view.working_directory,
                    service.guest.as_deref(),
                )
                .await
                .map_err(internal)?
            && self
                .sessions
                .views
                .conversation(session.session_id)
                .is_some_and(|current| {
                    current.thread_id == view.thread_id
                        && current.provider_account_id == home.account
                        && Arc::ptr_eq(&current.service, &home.service)
                        && current
                            .project_notes
                            .is_some_and(|grant| Arc::ptr_eq(&grant, &notes))
                })
        {
            notes.list(&mut response.entries).map_err(internal)?;
        }
        home.check()?;
        response.auto_memory.requested = session.auto_memory;
        response.auto_memory.enabled_at_next_turn = pending.filter(|value| Some(*value) != enabled);
        Ok(response)
    }
}

// The Memory section of `session_id` in `home` under `settings`: a file row per path `kept`
// holds, then a folder row for the store Codex resolves and one for the other store where its
// folder is there, a failed check counting as not there; `listed_at_next_start` where no
// conversation of the session was kept. Fails as a path is not one the wire carries.
async fn compose_codex_memory_read(
    session_id: SessionId,
    home: &CodexServiceHome,
    settings: CodexMemorySettings,
    is_enabled: Option<bool>,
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
                shared_project: false,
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
            requested: None,
            reading: match is_enabled {
                Some(enabled) => SessionAutoMemoryReading::Read {
                    enabled,
                    can_change: true,
                    status: None,
                },
                None => SessionAutoMemoryReading::Unread {
                    enabled: None,
                    can_change: None,
                    status: None,
                },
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

    use super::{
        CodexMemorySwitchConfig, FeatureRequirements, MemoryPolicy, compose_codex_memory_read,
    };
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
            CodexConversationHome::of_inspected(&session)
                .expect("a session with no saved conversation"),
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
        let memory = CodexMemorySwitchConfig::default();
        let policy = MemoryPolicy::read(&memory, &HashMap::new(), &FeatureRequirements::default());
        let settings = CodexMemorySettings::read(config, is_feature_on).expect("the config reads");
        let is_enabled = policy.enabled(&memory, auto_memory, is_feature_on);
        compose_codex_memory_read(new_session_id(), home, settings, Some(is_enabled), kept)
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
            shared_project: false,
            path: sidekicks_contracts::free_form_string::FilesystemPath::new(path.to_owned())
                .expect("a path"),
            kind,
        }
    }
}
