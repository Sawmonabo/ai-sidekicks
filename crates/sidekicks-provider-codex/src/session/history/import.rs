//! Copy the person's active and archived conversations through the app-server's paged reads.

pub(super) mod children;
mod timeline;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::terminal::{TerminalPage, TerminalRead, TurnPosition};
use sidekicks_provider::driver::import::{
    ConversationListing, ConversationRead, ConversationReader, ConversationSource,
    ImportedConversation, ImportedRow, ImportedTurn, StoredConversation,
};
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_store::database::stored_column::StoredJsonFault;
use sidekicks_workspace::wsl::{distribution_place, placed_path};

use super::record::activity::Activity;
use super::record::{RecordedItems, is_helper_move_note, recorded_codex_item, recorded_prompt};
use super::{CODEX_TURNS_PAGE_LIMIT, read_turns_page};
use crate::app_server_protocol::{
    THREAD_LIST_METHOD, THREAD_TURNS_LIST_METHOD, TurnItemsView, USER_MESSAGE_ITEM_TYPE,
};
use crate::delivery::rows::{CodexRowRun, item_type};
use crate::lifecycle::CodexDriver;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::thread::ancestry::{ThreadListing, read_thread_list_page};
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors};
use crate::turn_evidence::recorded_codex_turn_end;

#[derive(Deserialize)]
struct ConversationFile {
    path: PathBuf,
}

#[derive(Deserialize)]
struct ListedConversation {
    id: String,
    path: Option<PathBuf>,
    cwd: PathBuf,
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedTurn {
    #[serde(flatten)]
    recorded: RecordedItems,
    root_turn_id: Option<String>,
    started_at: Option<i64>,
    status: String,
    error: Option<Value>,
}

impl ConversationReader for CodexDriver {
    fn read_terminal_page(
        &self,
        request: TerminalRead,
    ) -> BoxFuture<'_, Result<Option<TerminalPage>, DriverError>> {
        Box::pin(async move {
            let Some((service, native)) = self
                .registry
                .terminal_service_for_thread(&request.reference.to_string(), None)
                .await?
            else {
                return Err(DriverError::Internal(Box::new(std::io::Error::from(
                    std::io::ErrorKind::NotConnected,
                ))));
            };
            let connection = service.connection()?;
            let Some((mut selected, following)) =
                terminal_turn(&connection, &native, &request.position).await?
            else {
                return Ok(None);
            };
            selected
                .recorded
                .load_items(&connection, &native, None)
                .await?;
            // The ordinary mapper needs a lead and binding. No run or event is stored.
            let speech = timeline::terminal(&connection, &native, &selected.recorded).await?;
            let mut activity = Activity::new(&connection, &native, None);
            let turn = mapped_turn(
                &mut selected,
                speech,
                request.reference,
                AgentId::try_from(mint_uuid_v7()).expect("a minted UUID identifies a lead"),
                mint_runtime_binding_id(),
                &self.shells.snapshot().line_shells,
                &mut activity,
            )
            .await?;
            request
                .page(&selected.recorded.id, following.as_deref(), turn)
                .map(Some)
        })
    }

    fn list_conversations(&self) -> BoxFuture<'_, Result<ConversationListing, DriverError>> {
        Box::pin(async move {
            let mut listing = ConversationListing::default();
            let mut holds = Vec::new();
            for place in self.registry.import_places().await? {
                let guest = match place {
                    Some(place) => Some(self.registry.personal_guest(&place).await?),
                    None => None,
                };
                let held = self
                    .registry
                    .hold_personal_service(guest.as_ref(), PersonalFolderRead::Config)
                    .await?;
                let before = listing.conversations.len();
                let connection = held.service().connection()?;
                let home = placed_path(&held.service().home().codex_home).map_err(internal)?;
                list_personal_threads(&connection, guest.as_deref(), &home, &mut listing).await?;
                if listing.conversations.len() > before {
                    holds.push(held);
                }
            }
            if !holds.is_empty() {
                listing.service_hold = Some(Box::new(holds));
            }
            Ok(listing)
        })
    }

    fn read_conversation(
        &self,
        request: ConversationRead,
    ) -> BoxFuture<'_, Result<ImportedConversation, DriverError>> {
        Box::pin(async move {
            let request = &request;
            let read = |service: Arc<CodexService>| async move {
                let home = placed_path(&service.home().codex_home).map_err(internal)?;
                if let ConversationSource::Local { home: expected, .. } = &request.source
                    && *expected != home
                {
                    return Err(internal(std::io::Error::from(
                        std::io::ErrorKind::InvalidData,
                    )));
                }
                let connection = service.connection()?;
                let turns = self.read_import_turns(&connection, request).await?;
                Ok(ImportedConversation { home, turns })
            };
            match &request.source {
                ConversationSource::Local { file, .. } => {
                    let guest = match distribution_place(request.place.as_ref()) {
                        Some(place) => Some(match self.registry.import_guest(file) {
                            Some(guest) if &guest.place == place => guest,
                            _ => self.registry.personal_guest(place).await?,
                        }),
                        None => None,
                    };
                    Ok(self
                        .registry
                        .read_on_personal_folder(guest.as_ref(), PersonalFolderRead::Config, read)
                        .await?)
                }
                ConversationSource::Account(account) => {
                    let guest = self
                        .registry
                        .account_guest(request.place.as_ref(), Some(account))
                        .await?;
                    Ok(self
                        .registry
                        .read_on_account_home(account, guest.as_ref(), read)
                        .await?)
                }
            }
        })
    }
}

async fn list_personal_threads(
    connection: &CodexAppServerConnection,
    guest: Option<&GuestHome>,
    home: &PlacedPath,
    listing: &mut ConversationListing,
) -> Result<(), CodexError> {
    let host_path = |path: PathBuf| match guest {
        Some(guest) => guest.host_path(&path),
        None => path,
    };
    for archived in [false, true] {
        let mut cursor = None;
        let mut cursors = CodexPageCursors::default();
        loop {
            let page =
                read_thread_list_page(connection, cursor, ThreadListing::Interactive { archived })
                    .await?;
            for raw in page.data {
                let thread: ListedConversation = match serde_json::from_str(raw.get()) {
                    Ok(thread) => thread,
                    Err(error) => {
                        let file: ConversationFile =
                            serde_json::from_str(raw.get()).map_err(|failure| {
                                let cause = StoredJsonFault::from(failure);
                                tracing::debug!(
                                    error = &cause as &(dyn std::error::Error + 'static),
                                    "the Codex conversation file path could not be read"
                                );
                                internal(StoredJsonFault::from(error))
                            })?;
                        listing.unreadable.push(host_path(file.path));
                        continue;
                    }
                };
                if let Some(file) = thread.path {
                    listing.conversations.push(StoredConversation {
                        home: home.clone(),
                        provider_session_id: thread.id,
                        directory: host_path(thread.cwd),
                        title: thread.name,
                        file: host_path(file),
                    });
                }
            }
            cursor = cursors.next(THREAD_LIST_METHOD, page.next_cursor)?;
            if cursor.is_none() {
                break;
            }
        }
    }
    Ok(())
}

impl CodexDriver {
    async fn read_import_turns(
        &self,
        connection: &CodexAppServerConnection,
        request: &ConversationRead,
    ) -> Result<Vec<ImportedTurn>, CodexError> {
        let shells = self.shells.snapshot();
        let thread = &request.provider_session_id;
        if let Some(turns) = timeline::read(connection, request, &shells.line_shells).await? {
            return Ok(turns);
        }
        // Archived stores can serve turns and sealed speech independently.
        // A server without either speech API still serves the ordinary conversation.
        let mut turns = Vec::new();
        let mut cursor = None;
        let mut cursors = CodexPageCursors::default();
        while let Some(page) = read_turns_page(
            connection,
            thread,
            cursor,
            CODEX_TURNS_PAGE_LIMIT,
            TurnItemsView::Full,
            None,
        )
        .await?
        {
            for raw in page.data {
                let mut source: RecordedTurn = serde_json::from_str(raw.get()).map_err(internal)?;
                source
                    .recorded
                    .load_items(connection, thread, None)
                    .await
                    .map_err(CodexError::Driver)?;
                turns.push(source);
            }
            cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
            if cursor.is_none() {
                break;
            }
        }
        turns.reverse();
        timeline::from_turns(connection, request, turns, &shells.line_shells).await
    }
}

// Scan newest first. Keep only one candidate when fewer than the requested turns exist.
async fn terminal_turn(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    position: &TurnPosition,
) -> Result<Option<(RecordedTurn, Option<String>)>, CodexError> {
    let mut ordinal = 0;
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    let mut previous = None;
    let mut oldest = None;
    while let Some(page) = read_turns_page(
        connection,
        thread_id,
        cursor,
        CODEX_TURNS_PAGE_LIMIT,
        TurnItemsView::Full,
        None,
    )
    .await?
    {
        for raw in page.data {
            let source: RecordedTurn = serde_json::from_str(raw.get()).map_err(internal)?;
            if source.recorded.id.trim().is_empty() {
                return Err(internal(std::io::Error::from(
                    std::io::ErrorKind::InvalidData,
                )));
            }
            ordinal += 1;
            if position.matches(&source.recorded.id, ordinal) {
                return Ok(Some((source, previous)));
            }
            let following = previous.replace(source.recorded.id.clone());
            if matches!(position, TurnPosition::Latest(_)) {
                oldest = Some((source, following));
            }
        }
        cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            break;
        }
    }
    Ok(oldest)
}

impl RecordedTurn {
    fn turn(&self) -> ImportedTurn {
        let at = self
            .started_at
            .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
            .and_then(WireInstant::from_timestamp);
        let mut turn = ImportedTurn::new(at);
        turn.end = recorded_codex_turn_end(turn.run_id, &self.status, self.error.as_ref());
        turn
    }
}

async fn mapped_turn(
    source: &mut RecordedTurn,
    mut speech: HashMap<usize, Vec<ImportedRow>>,
    session_id: SessionId,
    agent_id: AgentId,
    binding_id: RuntimeBindingId,
    shells: &Arc<[PathBuf]>,
    activity: &mut Activity<'_>,
) -> Result<ImportedTurn, CodexError> {
    let mut turn = source.turn();
    activity.begin_turn(&source.recorded.id);
    let run = CodexRowRun {
        session_id,
        agent_id,
        run_id: turn.run_id,
        binding_id,
    };
    for (index, item) in source.recorded.items.drain(..).enumerate() {
        if let Some(rows) = speech.remove(&index) {
            turn.rows.extend(rows);
        } else {
            map_item(&mut turn, &item, &run, shells, activity).await?;
        }
    }
    Ok(turn)
}

async fn map_item(
    turn: &mut ImportedTurn,
    item: &Map<String, Value>,
    run: &CodexRowRun,
    shells: &Arc<[PathBuf]>,
    activity: &mut Activity<'_>,
) -> Result<(), CodexError> {
    if item_type(item) == Some(USER_MESSAGE_ITEM_TYPE) {
        if turn.parent_run_id.is_none()
            && !is_helper_move_note(item)
            && let Some(prompt) =
                recorded_prompt(item, turn.occurred_at.clone()).map_err(CodexError::Driver)?
        {
            turn.rows.push(ImportedRow::Prompt(prompt));
        }
    } else {
        let rows = recorded_codex_item(item, run, shells).map_err(CodexError::Driver)?;
        for (row, timestamp) in rows {
            turn.record(row, timestamp);
        }
        for event in activity.read(item, run).await.map_err(CodexError::Driver)? {
            turn.rows.push(ImportedRow::Event(Box::new(event.row)));
        }
    }
    Ok(())
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> CodexError {
    CodexError::Driver(DriverError::Internal(Box::new(error)))
}
