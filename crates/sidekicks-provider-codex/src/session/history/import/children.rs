//! Read completed helper turns on the same service. A child can inherit an entire
//! prefix from its parent. Never copy that prefix or guess from a matching prompt.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentLifecyclePayload;
use sidekicks_provider::driver::import::transfer::MAX_NATIVE_FILES;
use sidekicks_provider::driver::import::{ConversationRead, ImportedTurn};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::RunSettings;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;

use super::{RecordedTurn, internal, map_item};
use crate::app_server_protocol::{
    SUB_AGENT_ACTIVITY_ITEM_TYPE, SortDirection, THREAD_TURNS_LIST_METHOD, TurnItemsView,
};
use crate::delivery::children::activity::helper_endings;
use crate::delivery::rows::{
    CODEX_INTERACTED_ACTIVITY_KIND, CODEX_SPAWNED_ACTIVITY_KIND, CodexRowRun, item_type,
};
use crate::session::errors::CodexError;
use crate::session::history::record::activity::Activity;
use crate::session::history::{CODEX_TURNS_PAGE_LIMIT, read_turns_page};
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors};
use crate::turn_evidence::CodexTurnStatus;

struct Child {
    thread: String,
    root: String,
    source: RecordedTurn,
    turn: ImportedTurn,
}

/// Process verified launches iteratively. No address or execution binding is created.
#[derive(Default)]
pub(in crate::session::history) struct Children {
    visited: HashSet<(String, String)>,
    waiting: VecDeque<Child>,
    pending: HashMap<(String, String), Option<(String, bool)>>,
    completed: HashMap<(String, String), String>,
    named: HashSet<(String, String)>,
    headers: HashMap<(String, String), RecordedTurn>,
}

impl Children {
    /// A completion names the exact child turn. A send while a launch is
    /// outstanding can instead be queued, so it never takes that launch's turn.
    pub(super) fn note(&mut self, sender: &str, item: &Map<String, Value>) {
        if item_type(item) != Some(SUB_AGENT_ACTIVITY_ITEM_TYPE)
            || read_non_empty_string(item, "senderThreadId").is_some_and(|id| id != sender)
        {
            return;
        }
        let (Some(thread), Some(call)) = (
            read_non_empty_string(item, "agentThreadId"),
            read_non_empty_string(item, "id"),
        ) else {
            return;
        };
        let key = (sender.to_owned(), thread.to_owned());
        match read_non_empty_string(item, "kind") {
            Some(CODEX_SPAWNED_ACTIVITY_KIND) => {
                self.pending.insert(key, Some((call.to_owned(), true)));
            }
            Some(CODEX_INTERACTED_ACTIVITY_KIND) => {
                self.pending
                    .entry(key)
                    .and_modify(|prior| {
                        if matches!(prior, Some((id, false)) if id.as_str() != call) {
                            // No signal distinguishes two outstanding sends.
                            *prior = None;
                        }
                    })
                    .or_insert_with(|| Some((call.to_owned(), false)));
            }
            _ => {
                for end in helper_endings(item) {
                    let Some(turn) = end.turn else {
                        self.pending.remove(&key);
                        continue;
                    };
                    if self.named.len() < MAX_NATIVE_FILES
                        && self.named.insert((thread.to_owned(), turn.to_owned()))
                        && let Some(Some((opening, _))) = self.pending.remove(&key)
                    {
                        self.completed
                            .insert((thread.to_owned(), opening), turn.to_owned());
                    }
                }
            }
        }
    }

    /// Only read a follow-up whose completion named the recipient turn.
    pub(in crate::session::history) fn has_completion(&self, thread: &str, call: &str) -> bool {
        self.completed
            .contains_key(&(thread.to_owned(), call.to_owned()))
    }

    /// Find an unambiguous terminal turn, propagating native read failures.
    pub(in crate::session::history) async fn queue(
        &mut self,
        connection: &CodexAppServerConnection,
        launch: &SubagentLifecyclePayload,
        settings: Option<RunSettings>,
        turn: &str,
        root: &str,
    ) -> Result<Option<RunId>, CodexError> {
        if self.visited.len() >= MAX_NATIVE_FILES {
            return Ok(None);
        }
        let thread = launch.subagent_id.as_str();
        let Some(call) = launch.parent_tool_call_id.as_ref() else {
            return Ok(None);
        };
        let named = self
            .completed
            .remove(&(thread.to_owned(), call.as_str().to_owned()));
        if named.is_none() && !launch.is_launch {
            return Ok(None);
        }
        let mut found = named
            .as_ref()
            .and_then(|id| self.headers.remove(&(thread.to_owned(), id.clone())));
        if found.is_none() {
            let mut cursor = None;
            let mut cursors = CodexPageCursors::default();
            loop {
                let Some(page) = read_turns_page(
                    connection,
                    thread,
                    cursor,
                    CODEX_TURNS_PAGE_LIMIT,
                    TurnItemsView::NotLoaded,
                    Some(SortDirection::Asc),
                )
                .await?
                else {
                    return Ok(None);
                };
                for raw in page.data {
                    let source: RecordedTurn = serde_json::from_str(raw.get()).map_err(internal)?;
                    let id = &source.recorded.id;
                    if id == root || id == turn || id.is_empty() {
                        continue;
                    }
                    let key = (thread.to_owned(), id.clone());
                    if self.visited.contains(&key) {
                        continue;
                    }
                    if named.as_ref() == Some(id)
                        || (named.is_none() && source.root_turn_id.as_deref() == Some(root))
                    {
                        if found.is_some() {
                            return Ok(None);
                        }
                        found = Some(source);
                    } else if self.named.contains(&key) && self.headers.len() < MAX_NATIVE_FILES {
                        // Later calls to the same helper reuse this listing.
                        self.headers.insert(key, source);
                    }
                }
                cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
                if cursor.is_none() {
                    break;
                }
            }
        }
        let Some(source) = found else { return Ok(None) };
        let id = &source.recorded.id;
        if id == turn || id == root || !self.visited.insert((thread.to_owned(), id.clone())) {
            return Ok(None);
        }
        if !CodexTurnStatus::read(&source.status).is_some_and(CodexTurnStatus::is_terminal) {
            return Ok(None);
        }
        let mut child = source.turn();
        child.parent_run_id = Some(launch.run_id);
        child.launch_settings = settings;
        let id = child.run_id;
        self.waiting.push_back(Child {
            thread: thread.to_owned(),
            root: source
                .root_turn_id
                .clone()
                .unwrap_or_else(|| root.to_owned()),
            source,
            turn: child,
        });
        Ok(Some(id))
    }

    /// Read each selected turn in full. Fail if any selected history is incomplete.
    pub(super) async fn append(
        mut self,
        connection: &CodexAppServerConnection,
        request: &ConversationRead,
        shells: &Arc<[PathBuf]>,
        turns: &mut Vec<ImportedTurn>,
    ) -> Result<(), CodexError> {
        while let Some(Child {
            thread,
            root,
            mut source,
            mut turn,
        }) = self.waiting.pop_front()
        {
            source
                .recorded
                .load_items(connection, &thread, None)
                .await
                .map_err(CodexError::Driver)?;
            let run = CodexRowRun {
                session_id: request.session_id,
                run_id: turn.run_id,
                agent_id: request.agent_id,
                binding_id: mint_runtime_binding_id(),
            };
            for item in &source.recorded.items {
                self.note(&thread, item);
            }
            let mut activity = Activity::new(connection, &thread, None);
            activity.begin_turn(&source.recorded.id);
            activity.descendants(&mut self, Some(&root));
            for item in &source.recorded.items {
                map_item(&mut turn, item, &run, shells, &mut activity).await?;
            }
            turns.push(turn);
        }
        Ok(())
    }
}
