//! Import the surviving conversation chain, including the tool results recorded as user frames.

use std::collections::BTreeMap;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_platforms::PathRules;
use sidekicks_platforms::wsl::host_path;
use sidekicks_provider::driver::contract::account::ProjectSessionHeader;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::terminal::{
    TerminalInput, TerminalInvocation, TerminalPage, TerminalRead,
};
use sidekicks_provider::driver::import::{
    ConversationListing, ConversationRead, ConversationReader, ConversationSource,
    ImportedConversation, ImportedRow, ImportedTurn, ReturnedHistory, StoredConversation,
};
use sidekicks_provider::installation::import_places;
use sidekicks_provider::mcp::tool_name::compose_tool_server_tool_name;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_provider::wsl::{GuestHome, account_guest};
use sidekicks_workspace::wsl::placed_path;

use super::chain::{ActiveChain, active_chain};
use super::record::{ClaudeRecordRows, Positions, is_command, recorded_prompt};
use super::{
    ConversationEntry, find_claude_conversation_file, list_project_folders, read_conversation_lines,
};
use crate::DESCRIPTOR;
use crate::delivery::messages::ClaudeMessageFrame;
use crate::lifecycle::ClaudeDriver;
use crate::plugins::command::guest_plugin_folder;
use crate::run::routes::ClaudeBoundRun;

/// A response can carry usage even when a redacted block produces no transcript row.
pub(super) enum ResponseMatch {
    /// Not an original model response in this conversation.
    Ignored,
    /// At least one row of this response already appears in the desktop record.
    Shared,
    /// No row of this response matched a desktop anchor.
    Unmatched,
}

impl ConversationReader for ClaudeDriver {
    fn transfer(&self) -> &dyn sidekicks_provider::driver::import::transfer::ConversationTransfer {
        self
    }

    fn returned_history(&self) -> Option<&dyn ReturnedHistory> {
        Some(self)
    }

    fn read_terminal_page(
        &self,
        request: TerminalRead,
    ) -> BoxFuture<'_, Result<Option<TerminalPage>, DriverError>> {
        Box::pin(self.terminal_history(request))
    }

    fn read_terminal_invocation(
        &self,
        request: TerminalInvocation,
    ) -> BoxFuture<'_, Result<Option<TerminalInput>, DriverError>> {
        Box::pin(self.terminal_callback(request))
    }

    fn list_conversations(&self) -> BoxFuture<'_, Result<ConversationListing, DriverError>> {
        Box::pin(async {
            let mut listing = ConversationListing::default();
            let sources = &self.sources;
            for place in
                import_places(&sources.spawner, &sources.pool, &DESCRIPTOR.provider_id()).await?
            {
                if let Some(place) = place {
                    let guest = account_guest(
                        &sources.spawner,
                        &sources.command_search,
                        &DESCRIPTOR,
                        &place,
                        None,
                    )
                    .await?;
                    let home = guest.host_path(&guest_plugin_folder(&guest));
                    list_home(&mut listing, &home, Some(&guest)).await?;
                } else {
                    list_home(&mut listing, &sources.plugin_folder(), None).await?;
                }
            }
            Ok(listing)
        })
    }

    fn read_conversation(
        &self,
        request: ConversationRead,
    ) -> BoxFuture<'_, Result<ImportedConversation, DriverError>> {
        Box::pin(async move {
            let (file, home) = match request.source {
                ConversationSource::Local { file, home } => (file, home),
                ConversationSource::Account(account) => {
                    let home = match request.place {
                        Some(Place::Wsl(place)) => {
                            let guest = account_guest(
                                &self.sources.spawner,
                                &self.sources.command_search,
                                &DESCRIPTOR,
                                &place,
                                Some((&account, &self.sources.ports.provider_account_registry)),
                            )
                            .await?;
                            guest.host_path(
                                &guest
                                    .account
                                    .as_ref()
                                    .expect("an account was requested")
                                    .local,
                            )
                        }
                        _ => {
                            self.sources
                                .account_folders(&account)
                                .await?
                                .configuration_folder
                        }
                    };
                    let file = find_claude_conversation_file(&home, &request.provider_session_id)
                        .await
                        .map_err(internal)?
                        .ok_or_else(|| internal(io::Error::from(io::ErrorKind::NotFound)))?;
                    (file, placed_path(&home).map_err(internal)?)
                }
            };
            let active = active_chain(&file, None).await.map_err(internal)?;
            if let Some(source) = active.source() {
                let folder = host_path(home.place.as_ref(), Path::new(home.path.as_str()));
                if super::copy::pending(&folder, source, &request.provider_session_id)
                    .await
                    .map_err(internal)?
                {
                    return Err(internal(io::Error::from(io::ErrorKind::WouldBlock)));
                }
            }
            let turns = mapped_turns(
                &file,
                &request.provider_session_id,
                request.session_id,
                &active,
                None,
                None,
            )
            .await?;
            Ok(ImportedConversation { home, turns })
        })
    }
}

/// Read the requested surviving turn on the machine holding this configuration.
pub(crate) async fn terminal_page(
    folder: &Path,
    session: &str,
    request: &TerminalRead,
) -> Result<Option<TerminalPage>, DriverError> {
    let Some(file) = find_claude_conversation_file(folder, session)
        .await
        .map_err(internal)?
    else {
        return Ok(None);
    };
    let active = active_chain(&file, None).await.map_err(internal)?;
    let Some((first, next)) = active.selected(&request.position) else {
        return Ok(None);
    };
    let mut turns = mapped_turns(
        &file,
        session,
        request.reference,
        &active,
        Some(&first),
        next.as_deref(),
    )
    .await?;
    if turns.len() > 1 {
        return Err(internal(io::Error::from(io::ErrorKind::InvalidData)));
    }
    turns
        .pop()
        .map(|turn| request.page(&first, next.as_deref(), turn))
        .transpose()
}

/// Find one exact tool use and, on an explicit retry, its own successful reply.
/// A repeated id is ambiguous. A damaged or changing record fails the read.
pub(crate) async fn terminal_input(
    folder: &Path,
    request: &TerminalInvocation,
) -> Result<Option<TerminalInput>, DriverError> {
    let file = find_claude_conversation_file(folder, &request.conversation)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal(io::Error::from(io::ErrorKind::NotFound)))?;
    let active = active_chain(&file, None).await.map_err(internal)?;
    let tool = compose_tool_server_tool_name(DAEMON_TOOL_SERVER_NAME, &request.tool);
    let result_row = request
        .include_result
        .then(|| active.result_row(request.call.as_str()))
        .flatten();
    let mut seen = false;
    let mut input: Result<Option<TerminalInput>, DriverError> = Ok(None);
    active
        .visit(&file, |entry, text| {
            if entry.belongs_to_another_session(&request.conversation) {
                input = Err(internal(io::Error::from(io::ErrorKind::InvalidData)));
                return ControlFlow::Break(());
            }
            if entry.links.is_compact_summary == Some(true) {
                return ControlFlow::Continue(());
            }
            if entry.entry_type.as_deref() == Some("user")
                && result_row.is_some()
                && entry.uuid.as_deref() == result_row
                && entry.forked_from.is_none()
                && let Ok(Some(input)) = &mut input
            {
                input.result = terminal_result(text, request.call.as_str());
            }
            if entry.entry_type.as_deref() != Some("assistant") {
                return ControlFlow::Continue(());
            }
            let frame = match serde_json::from_str::<ClaudeMessageFrame>(text) {
                Ok(frame) => frame,
                Err(error) => {
                    input = Err(internal(error));
                    return ControlFlow::Break(());
                }
            };
            if frame.is_synthetic() || frame.is_meta() {
                return ControlFlow::Continue(());
            }
            for (id, name, args) in frame.tool_uses() {
                if id != request.call.as_str() {
                    continue;
                }
                if seen || name != tool || entry.forked_from.is_some() {
                    input = Ok(None);
                    return ControlFlow::Break(());
                }
                seen = true;
                input = Ok(args.map(|args| TerminalInput {
                    arguments: args.to_owned(),
                    name: None,
                    result: None,
                }));
            }
            ControlFlow::Continue(())
        })
        .await
        .map_err(internal)?;
    input
}

// The terminal bridge returns one text value. Require a whole result and a valid
// success flag where present. Display excerpts may tolerate malformed blocks.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResultRow<'a> {
    #[serde(default)]
    is_synthetic: bool,
    #[serde(default)]
    is_meta: bool,
    #[serde(default)]
    is_sidechain: bool,
    #[serde(borrow)]
    message: ResultMessage<'a>,
}

#[derive(Deserialize)]
struct ResultMessage<'a> {
    #[serde(borrow)]
    content: Vec<ResultBlock<'a>>,
}

#[derive(Deserialize)]
struct ResultBlock<'a> {
    #[serde(rename = "type")]
    kind: String,
    tool_use_id: Option<String>,
    #[serde(default)]
    is_error: bool,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

fn terminal_result(text: &str, call: &str) -> Option<String> {
    let row: ResultRow<'_> = serde_json::from_slice(text.as_bytes()).ok()?;
    if row.is_synthetic || row.is_meta || row.is_sidechain {
        return None;
    }
    let result =
        row.message.content.into_iter().find(|block| {
            block.kind == "tool_result" && block.tool_use_id.as_deref() == Some(call)
        })?;
    if result.is_error {
        return None;
    }
    let content = result.content?.get().as_bytes();
    let text = if let Ok(text) = serde_json::from_slice::<String>(content) {
        text
    } else {
        let [block] = serde_json::from_slice::<[super::ContentBlock; 1]>(content).ok()?;
        block
            .text
            .filter(|_| block.block_type.as_deref() == Some("text"))?
    };
    (!text.is_empty()).then_some(text)
}

async fn mapped_turns(
    file: &Path,
    native: &str,
    session_id: SessionId,
    active: &ActiveChain,
    first: Option<&str>,
    next: Option<&str>,
) -> Result<Vec<ImportedTurn>, DriverError> {
    let mut inside = first.is_none();
    let mut turns = Vec::new();
    let mut rows = None;
    let mut failure = None;
    active
        .visit(file, |entry, text| {
            if entry.belongs_to_another_session(native) {
                failure = Some(internal(io::Error::from(io::ErrorKind::InvalidData)));
                return ControlFlow::Break(());
            }
            if let Some(id) = entry.uuid.as_deref() {
                if Some(id) == next {
                    return ControlFlow::Break(());
                }
                inside |= Some(id) == first;
            }
            if !inside {
                return ControlFlow::Continue(());
            }
            let result = append_entry(&entry, text, session_id, &mut turns, &mut rows, None);
            if let Err(error) = result {
                failure = Some(error);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        })
        .await
        .map_err(internal)?;
    match failure {
        Some(error) => Err(error),
        None => Ok(turns),
    }
}

async fn list_home(
    listing: &mut ConversationListing,
    home: &Path,
    guest: Option<&GuestHome>,
) -> Result<(), DriverError> {
    let rules = guest.map_or(PathRules::NATIVE, |_| PathRules::Posix);
    let store = placed_path(home).map_err(internal)?;
    let mut sessions = BTreeMap::<String, Vec<StoredConversation>>::new();
    for project in list_project_folders(home).await.map_err(internal)? {
        let Ok(mut files) = tokio::fs::read_dir(&project).await else {
            listing.unreadable.push(project);
            continue;
        };
        while let Some(entry) = files.next_entry().await.map_err(internal)? {
            let file = entry.path();
            let Some(id) = file.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            if id.contains(".orphaned-")
                || file
                    .extension()
                    .is_none_or(|extension| extension != "jsonl")
                || !entry.file_type().await.map_err(internal)?.is_file()
            {
                continue;
            }
            match read_header(home, &file, id, rules).await {
                Ok(Some((directory, title))) => {
                    sessions
                        .entry(id.to_owned())
                        .or_insert_with(|| Vec::with_capacity(1))
                        .push(StoredConversation {
                            home: store.clone(),
                            provider_session_id: id.to_owned(),
                            file,
                            directory: match guest {
                                Some(guest) => guest.host_path(&directory),
                                None => directory,
                            },
                            title,
                        });
                }
                Ok(None) => continue,
                Err(_) => listing.unreadable.push(file),
            }
        }
    }
    for mut records in sessions.into_values() {
        if let Some(index) = newest_record(&records).await {
            listing.conversations.push(records.swap_remove(index));
        } else {
            listing
                .unreadable
                .extend(records.into_iter().map(|record| record.file));
        }
    }
    Ok(())
}

// Claude's session list keeps the most recently modified copy within one home.
// Only duplicate ids need a comparison. A tie gives no project precedence here.
async fn newest_record(records: &[StoredConversation]) -> Option<usize> {
    if records.len() == 1 {
        return Some(0);
    }
    let mut latest = None;
    let mut selected = None;
    for (index, record) in records.iter().enumerate() {
        let metadata = tokio::fs::symlink_metadata(&record.file).await.ok()?;
        if !metadata.is_file() {
            return None;
        }
        let modified = metadata.modified().ok()?;
        if latest.is_none_or(|time| modified > time) {
            latest = Some(modified);
            selected = Some(index);
        } else if latest == Some(modified) {
            selected = None;
        }
    }
    selected
}

// A fork still owned by a pending publication is neither importable nor an unreadable file.
async fn read_header(
    home: &Path,
    file: &Path,
    native: &str,
    rules: PathRules,
) -> io::Result<Option<(PathBuf, Option<String>)>> {
    let input = tokio::fs::File::open(file).await?;
    let mut source = None;
    let mut directory = None;
    let mut title = None;
    read_conversation_lines::<ConversationEntry>(input, file, 0, |line| {
        if line.entry.belongs_to_another_session(native) {
            directory = None;
            return ControlFlow::Break(());
        }
        if line.entry.entry_type.as_deref() == Some("relocated")
            && line
                .entry
                .session_id
                .as_deref()
                .is_none_or(|id| id == native)
            && let Some(path) = line.entry.relocated_cwd
            && rules.names_complete_location(&path)
        {
            directory = Some(PathBuf::from(path));
        } else if directory.is_none()
            && let Ok(header) = serde_json::from_str::<ProjectSessionHeader>(line.text)
        {
            directory = header
                .cwd
                .filter(|path| rules.names_complete_location(&path.to_string_lossy()));
        }
        if source.is_none() {
            source = line.entry.forked_from.and_then(|fork| fork.session_id);
        }
        if let Some(name) = line.entry.custom_title {
            title = Some(name);
        }
        ControlFlow::Continue(())
    })
    .await?;
    if let Some(source) = source
        && super::copy::pending(home, &source, native).await?
    {
        return Ok(None);
    }
    Ok(Some((directory.ok_or(io::ErrorKind::InvalidData)?, title)))
}

/// Map one entry and identify any original model response for usage accounting.
pub(super) fn append_entry(
    entry: &ConversationEntry,
    text: &str,
    session_id: SessionId,
    turns: &mut Vec<ImportedTurn>,
    mapper: &mut Option<ClaudeRecordRows>,
    mut positions: Option<&mut Positions<'_>>,
) -> Result<ResponseMatch, DriverError> {
    let timestamp = entry.timestamp();
    let at = timestamp.and_then(WireInstant::from_timestamp);
    if entry.links.is_compact_summary == Some(true) {
        return Ok(ResponseMatch::Ignored);
    }
    if entry.is_system_prompt()
        && let Some(positions) = positions.as_deref_mut()
    {
        positions.new_message();
    }
    let prompt = entry.is_person_prompt();
    let command = is_command(entry);
    if prompt || command {
        if let Some(positions) = positions.as_deref_mut()
            && positions.opening(entry).is_some()
        {
            discard_fragments(turns);
            return Ok(ResponseMatch::Ignored);
        }
        let Some(recorded) = recorded_prompt(entry, text)? else {
            return Ok(ResponseMatch::Ignored);
        };
        if let Some(positions) = positions
            && positions.comparison.imported_prompt(&recorded)
        {
            discard_fragments(turns);
            return Ok(ResponseMatch::Ignored);
        }
        if prompt || turns.is_empty() {
            open_turn(session_id, turns, mapper, at);
        }
        turns
            .last_mut()
            .expect("the turn has been opened")
            .rows
            .push(ImportedRow::Prompt(recorded));
        return Ok(ResponseMatch::Ignored);
    }
    if !matches!(entry.entry_type.as_deref(), Some("assistant" | "user")) {
        return Ok(ResponseMatch::Ignored);
    }
    let mut frame: ClaudeMessageFrame = serde_json::from_str(text).map_err(internal)?;
    if frame.is_synthetic() || frame.is_meta() {
        return Ok(ResponseMatch::Ignored);
    }
    if turns.is_empty() {
        open_turn(session_id, turns, mapper, at.clone());
    }
    let rows = mapper.as_mut().expect("the turn has a mapper").read(
        &mut frame,
        entry,
        timestamp,
        positions.as_deref_mut(),
    )?;
    let mut agreement = ResponseMatch::Unmatched;
    for row in rows {
        if row.shared {
            agreement = ResponseMatch::Shared;
            if positions
                .as_ref()
                .is_some_and(|positions| !positions.comparison.diverged())
            {
                discard_fragments(turns);
            }
        } else {
            let turn = turns.last_mut().expect("the turn has been opened");
            if turn.rows.is_empty() {
                turn.occurred_at.clone_from(&at);
            }
            turn.record(row.draft, at.clone());
        }
    }
    if entry.entry_type.as_deref() != Some("assistant")
        || entry.forked_from.is_some()
        || frame.is_written_by_claude_code()
    {
        return Ok(ResponseMatch::Ignored);
    }
    Ok(agreement)
}

// An agreed entry retires only provisional thinking. Never discard
// a newly observed result when a later message also matches.
fn discard_fragments(turns: &mut [ImportedTurn]) {
    if let Some(turn) = turns.last_mut() {
        while matches!(turn.rows.last(), Some(ImportedRow::Event(row))
            if row.event_type() == SessionEventType::AgentThinkingUpdated)
        {
            turn.rows.pop();
        }
    }
}

fn open_turn(
    session_id: SessionId,
    turns: &mut Vec<ImportedTurn>,
    mapper: &mut Option<ClaudeRecordRows>,
    at: Option<WireInstant>,
) {
    let turn = ImportedTurn::new(at);
    let run = ClaudeBoundRun {
        run_id: turn.run_id,
        binding_id: mint_runtime_binding_id(),
    };
    match mapper {
        Some(rows) => rows.continue_on(run),
        None => *mapper = Some(ClaudeRecordRows::new(session_id, run)),
    }
    turns.push(turn);
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> DriverError {
    DriverError::Internal(Box::new(error))
}
