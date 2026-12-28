//! A bounded read of the same prompt and event rows the provider already maps for import.
//! Only conversation text, tools, outputs and declared changes cross the read boundary.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::transcript::whole_patch::{
    OMITTED_PATCHES_PAYLOAD_KEY, PATCH_OUTPUT_PAYLOAD_KEY,
};

use super::{ImportedRow, ImportedTurn};
use crate::driver::contract::error::DriverError;

/// Maximum text a session read serves at once. An individual larger row is
/// returned alone for the line reader to slice and search.
pub const READ_PAGE_MAX_BYTES: usize = 64 * 1024;

/// A private pointer to one admitted callback. Never accepted from a session read or cursor.
#[derive(Serialize, Deserialize)]
pub struct TerminalInvocation {
    /// Qualified by provider, execution place, home and native conversation.
    pub reference: SessionId,
    /// Native id to verify against that reference, even after the terminal closes.
    pub conversation: String,
    /// Exact id supplied to the callback by the provider.
    pub call: ToolCallId,
    /// The registered tool's name, before provider-specific spelling.
    pub tool: String,
    /// Only a repeat of an admitted wait can request the result.
    pub include_result: bool,
}

/// One matched tool input, with the caller's display label when still registered.
#[derive(Serialize, Deserialize)]
pub struct TerminalInput {
    /// Only for presentation, never for resolving an address.
    pub name: Option<String>,
    /// The original JSON arguments. No surrounding transcript or shell history.
    pub arguments: Box<serde_json::value::RawValue>,
    /// The exact successful tool reply, when requested and uniquely attributable.
    pub result: Option<String>,
}

/// One read of a previously resolved terminal conversation.
#[derive(Serialize, Deserialize)]
pub struct TerminalRead {
    /// The qualified conversation, never the provider's bare id.
    pub reference: SessionId,
    /// Which turn to read, newest first for the initial lookup.
    pub position: TurnPosition,
    /// First mapped row in the turn.
    pub start: usize,
    /// Only the answer, as in a read with no options.
    pub answer_only: bool,
    /// Include tool invocations.
    pub tools: bool,
    /// Include tool completions for outputs or file changes.
    pub completions: bool,
}

/// A continuation binds to a provider turn even if a later question was asked.
#[derive(Serialize, Deserialize)]
pub enum TurnPosition {
    /// Start this many turns from the end, or at the earliest available turn.
    Latest(u64),
    /// The non-disclosing turn reference from a previous page.
    Named(String),
}

impl TurnPosition {
    /// Decide while scanning native turn identifiers from newest to oldest.
    pub fn matches(&self, native: &str, ordinal: u64) -> bool {
        match self {
            Self::Latest(count) => *count == ordinal,
            Self::Named(reference) => turn_key(native) == *reference,
        }
    }
}

/// Non-disclosing continuation used by terminal pages and waits on the same turn.
pub fn turn_key(native: &str) -> String {
    blake3::hash(native.as_bytes()).to_hex().to_string()
}

/// A page in a single turn. Adjacent turns are read from the same live owner.
#[derive(Serialize, Deserialize)]
pub struct TerminalPage {
    /// The selected turn.
    pub turn: String,
    /// Mapped rows in the provider's order.
    pub rows: Vec<TerminalRow>,
    /// The next unread row in this turn, or the following turn's first row.
    pub next: Option<(String, usize)>,
}

/// A visible part of one mapped row. Transient run and binding ids stay out of cursors.
#[derive(Serialize, Deserialize)]
pub struct TerminalRow {
    /// Absolute position in the turn, independent of include options.
    pub index: usize,
    /// The same event type as a saved transcript.
    pub kind: SessionEventType,
    /// Only fields used to display a row or read its declared files.
    pub payload: Map<String, Value>,
    /// Plain message, tool argument or output text.
    pub body: Option<String>,
}

impl TerminalRead {
    /// Reduce one mapped turn, dropping unrelated provider data including reasoning.
    /// Fails when a completion with patches has a malformed body.
    pub fn page(
        &self,
        native: &str,
        following: Option<&str>,
        turn: ImportedTurn,
    ) -> Result<TerminalPage, DriverError> {
        let mut page = TerminalPage {
            turn: turn_key(native),
            rows: Vec::new(),
            next: following.map(|id| (turn_key(id), 0)),
        };
        let mut length = 0;
        for (index, row) in turn.rows.into_iter().enumerate().skip(self.start) {
            let (kind, mut payload, body) = match row {
                ImportedRow::Prompt(prompt) if !self.answer_only => (
                    SessionEventType::UserMessageSent,
                    Map::new(),
                    Some(prompt.message.into_string()),
                ),
                ImportedRow::Prompt(..) => continue,
                ImportedRow::Spoken(spoken, _) => {
                    let kind = if spoken.answer_id.is_some() {
                        SessionEventType::AgentMessageSent
                    } else if self.answer_only {
                        continue;
                    } else {
                        SessionEventType::UserMessageSent
                    };
                    (kind, Map::new(), Some(spoken.text.into_string()))
                }
                ImportedRow::Event(event) => {
                    let kind = event.event_type();
                    let include = kind == SessionEventType::AgentMessageSent
                        || self.tools && kind == SessionEventType::AgentToolCallInvoked
                        || self.completions
                            && matches!(
                                kind,
                                SessionEventType::AgentToolCallCompleted
                                    | SessionEventType::AgentToolCallFailed
                            );
                    if !include {
                        continue;
                    }
                    let (payload, body) = event
                        .into_read_content()
                        .map_err(|error| DriverError::Internal(Box::new(error)))?;
                    (kind, payload, body)
                }
            };
            // Only the verified family and word can distinguish a session tool from
            // an ordinary tool with the same name. Never copy its action subject.
            payload.retain(|name, value| match name.as_str() {
                "action" => value.as_object_mut().is_some_and(|action| {
                    action.retain(|key, _| key == "appToolFamily");
                    !action.is_empty()
                }),
                "toolName"
                | "toolWord"
                | OMITTED_PATCHES_PAYLOAD_KEY
                | PATCH_OUTPUT_PAYLOAD_KEY => true,
                _ => false,
            });
            length += 1
                + body.as_ref().map_or(0, String::len)
                + serde_json::to_vec(&payload)
                    .map_err(|error| DriverError::Internal(Box::new(error)))?
                    .len();
            if length > READ_PAGE_MAX_BYTES && !page.rows.is_empty() {
                page.next = Some((page.turn.clone(), index));
                break;
            }
            page.rows.push(TerminalRow {
                index,
                kind,
                payload,
                body,
            });
        }
        Ok(page)
    }
}
