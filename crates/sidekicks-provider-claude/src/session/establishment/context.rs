//! Where and with what a session's process starts, read at every spawn: the place and the session's
//! own advisor, step bound and `Auto memory` switch the daemon resolves for it, and the output
//! style the session's own command set, each read again so a relaunch starts with the newest.

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::machine::settings::{ProviderRowValue, ProviderRowValues};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::declaration::ProviderDeclarationId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::{
    AccountFoldersError, SessionSpawnContext, SessionSpawnContextResolver,
};
use sidekicks_provider::port::session_advisor_store::SessionAdvisorStore;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};

use super::spawn_sources::ClaudeSpawnSources;
use crate::account::ClaudeSessionAccount;
use crate::session::conversation_home::guest_config_folder;
use crate::spawn::environment::ClaudeAccountFolders;
use crate::spawn::legs::ClaudeSpawnContext;
use crate::spawn::settings::ClaudeSessionAdvisor;

/// The id of the Settings row holding the output style new sessions start with.
pub(crate) const CLAUDE_OUTPUT_STYLE_ROW_ID: &str = "outputStyle";

/// The id of the Settings row holding the advisor new sessions start with.
pub(crate) const CLAUDE_ADVISOR_ROW_ID: &str = "advisor";

// The newest output style the session's own command set.
const SELECT_OUTPUT_STYLE_SQL: &str = "SELECT json_extract(payload, '$.outputStyle')
  FROM session_events WHERE session_id = ? AND type = ? ORDER BY sequence DESC LIMIT 1";

/// Why a session's stored output style could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeStoredReadError {
    /// The read reached no connection.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// SQLite refused the read.
    #[error("the session's stored output style could not be read")]
    Sql(#[from] rusqlite::Error),
}

/// Why a session's spawn context could not be resolved.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeSpawnContextError {
    /// The daemon could not say where the session runs.
    #[error("where the session runs could not be resolved")]
    Place(#[source] Box<dyn Error + Send + Sync>),
    /// The session's own output style could not be read.
    #[error(transparent)]
    Stored(#[from] ClaudeStoredReadError),
}

/// Resolves the context `session_id`'s process starts in on `provider_account_id`'s account,
/// `row_values` being the Settings values the app stored for the provider. Fails as the place or
/// the session's stored output style cannot be read.
pub(crate) async fn resolve_claude_spawn_context(
    sources: &ClaudeSpawnSources,
    working_folder: Option<PathBuf>,
    session_id: SessionId,
    provider_account_id: ProviderAccountId,
    row_values: &ProviderRowValues,
) -> Result<ClaudeSpawnContext, ClaudeSpawnContextError> {
    let unavailable =
        || ClaudeSpawnContextError::Place(Box::new(AccountFoldersError::CredentialHomeUnavailable));
    let registered = sources
        .own_setup
        .registered_folders(&provider_account_id)
        .await
        .map_err(|error| ClaudeSpawnContextError::Place(Box::new(error)))?
        .ok_or_else(|| ClaudeSpawnContextError::Place(Box::new(AccountFoldersError::NotFound)))?;
    let spawn_contexts = &sources.ports.spawn_contexts;
    // A hook already knows the agent's working folder. The parent session may have no folder.
    let folder = working_folder.map(|folder| (folder, None)).or_else(|| {
        sources.agent.as_ref().map(|agent| {
            (
                agent.working_folder.clone(),
                agent.git_common_folder.clone(),
            )
        })
    });
    let context = match folder {
        Some((working_folder, git_common_folder)) => spawn_contexts
            .require_port()
            .map_err(|error| ClaudeSpawnContextError::Place(Box::new(error)))?
            .resolve_agent_spawn_context(
                session_id,
                provider_account_id.clone(),
                working_folder,
                git_common_folder,
                sources
                    .agent
                    .as_ref()
                    .and_then(|agent| agent.workspace.clone()),
            )
            .await
            .map_err(ClaudeSpawnContextError::Place)?,
        None => {
            resolve_session_spawn_context(spawn_contexts, session_id, provider_account_id.clone())
                .await?
        }
    };
    let output_style = sources
        .pool
        .read(ReadLength::Short, move |reader| {
            read_stored_output_style(reader, &session_id)
        })
        .await?;
    // A relaunch may keep the conversation in its first home. Its sign-in always comes
    // from the selected account, in the spelling of the place running this process.
    let folders = &context.account_folders;
    if folders.identity != registered.identity
        || folders.configuration_folder.as_os_str() != registered.configuration_folder.as_os_str()
        || folders.credential_store_folder.as_os_str()
            != registered.credential_store_folder.as_os_str()
    {
        return Err(unavailable());
    }
    let account_folders = match &context.guest {
        Some(guest) => {
            let account = guest.account.as_ref().ok_or_else(unavailable)?;
            let expected = guest_config_folder(&guest.data, &provider_account_id);
            let store = guest
                .mounted_path(&sources.data_folder, &registered.credential_store_folder)
                .map_err(|error| ClaudeSpawnContextError::Place(Box::new(error)))?;
            if account.local.as_os_str() != expected.as_os_str()
                || account.store.as_os_str() != store.as_os_str()
            {
                return Err(unavailable());
            }
            ClaudeAccountFolders::from(account)
        }
        None => ClaudeAccountFolders::from(&registered),
    };
    Ok(ClaudeSpawnContext {
        payer: ClaudeSessionAccount::new(provider_account_id, registered),
        guest: context.guest,
        working_directory: context.working_directory,
        git_common_folder: context.git_common_folder,
        every_project_rows: context.every_project_rows,
        project_rows: context.project_rows,
        account_folders,
        // The session's own advisor and style, else the ones the app keeps for new sessions.
        advisor: context.advisor_model.map_or_else(
            || {
                read_claude_row_choice(row_values, CLAUDE_ADVISOR_ROW_ID)
                    .map_or(ClaudeSessionAdvisor::Unpicked, |choice| {
                        ClaudeSessionAdvisor::of(choice.as_deref())
                    })
            },
            |advisor_model| ClaudeSessionAdvisor::of(advisor_model.as_deref()),
        ),
        output_style: output_style
            .or_else(|| read_claude_row_text(row_values, CLAUDE_OUTPUT_STYLE_ROW_ID)),
        step_bound: context.step_bound,
        auto_memory: context.auto_memory,
        language: context.dictation_language,
    })
}

/// The spawn context the daemon resolves for `session_id` on `provider_account_id`'s account.
/// Fails as the resolver is not registered or cannot resolve it.
pub(crate) async fn resolve_session_spawn_context(
    spawn_contexts: &PortRegistration<Arc<dyn SessionSpawnContextResolver>>,
    session_id: SessionId,
    provider_account_id: ProviderAccountId,
) -> Result<SessionSpawnContext, ClaudeSpawnContextError> {
    spawn_contexts
        .require_port()
        .map_err(|error| ClaudeSpawnContextError::Place(Box::new(error)))?
        .resolve_spawn_context(session_id, provider_account_id)
        .await
        .map_err(ClaudeSpawnContextError::Place)
}

/// Keeps the advisor Claude Code resolved at a start no one picked one for as the session's own,
/// so every later start runs with it; nothing where `picked` is a pick, the reply named none or the
/// store is not registered yet. Fails when the store's write fails.
pub(crate) async fn record_claude_resolved_advisor(
    store: Option<&Arc<dyn SessionAdvisorStore>>,
    session_id: SessionId,
    picked: &ClaudeSessionAdvisor,
    resolved: &ClaudeSessionAdvisor,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    match (picked, resolved, store) {
        (
            ClaudeSessionAdvisor::Unpicked,
            ClaudeSessionAdvisor::Off | ClaudeSessionAdvisor::Model(_),
            Some(store),
        ) => {
            store
                .record_resolved(session_id, resolved.model().map(str::to_owned))
                .await
        }
        _ => Ok(()),
    }
}

/// The choice the app keeps for new sessions on the Settings row `row_id`, where one is chosen.
pub(crate) fn read_claude_row_text(row_values: &ProviderRowValues, row_id: &str) -> Option<String> {
    read_claude_row_choice(row_values, row_id).flatten()
}

/// The pick the app made for new sessions on the choice row `row_id`: `None` where it made none,
/// so Claude Code's own setting holds, and `Some(None)` for the row's none.
#[expect(
    clippy::option_option,
    reason = "a row the app never set differs from one set to its none"
)]
pub(crate) fn read_claude_row_choice(
    row_values: &ProviderRowValues,
    row_id: &str,
) -> Option<Option<String>> {
    let id = ProviderDeclarationId::new(row_id.to_owned()).expect("a row's id fits the id pattern");
    match row_values.as_map().get(&id)? {
        ProviderRowValue::Value(value) => Some(value.as_ref().map(|text| text.as_str().to_owned())),
        ProviderRowValue::Places(_) => None,
    }
}

fn read_stored_output_style(
    reader: &Connection,
    session_id: &SessionId,
) -> Result<Option<String>, ClaudeStoredReadError> {
    Ok(reader
        .prepare_cached(SELECT_OUTPUT_STYLE_SQL)?
        .query_row(
            [
                session_id.text().as_str(),
                SessionEventType::SessionOutputStyleChanged.as_str(),
            ],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}
