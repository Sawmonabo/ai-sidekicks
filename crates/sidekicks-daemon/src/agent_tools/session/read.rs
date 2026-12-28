//! `session_read`'s handler: another session's last answer, its latest turns or the turns around
//! a search hit, read through the session's transcript windows, or one output or message by line
//! range or by the lines that match a search. A result stops at a page's size and ends with the
//! shared `more_trailer`, whose cursor the next call hands back; a row longer than a page ends with
//! a line naming the id and the cursor its rest reads on under.

use std::collections::HashSet;
use std::ops::ControlFlow;

use rusqlite::params;
use serde_json::{Map, Value};
use sidekicks_agent::tools::session::more_trailer;
use sidekicks_agent::tools::session::read::{
    Include, SessionReadArguments, nothing_yet, position_unknown, rest_of_changed_files,
    rest_of_row, terminal_history_unavailable,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::event_cursor::{EventCursor, encode_event_cursor};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_contracts::transcript::content::{TranscriptBodyReadResponse, TranscriptRowContent};
use sidekicks_contracts::transcript::operations::{TranscriptReadRequest, TranscriptReadResponse};
use sidekicks_contracts::transcript::row::TranscriptReadRow;
use sidekicks_contracts::wire::text::FreeFormText;
pub(super) use sidekicks_provider::driver::import::terminal::READ_PAGE_MAX_BYTES;
use sidekicks_provider::driver::import::terminal::TerminalRow;
use sidekicks_session::service::SessionService;
use sidekicks_session::transcript::tool::{NestedToolText, imported_heading, session_text};
use sidekicks_session::transcript::window::TranscriptReadError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::SESSION_EVENTS_TABLE;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_store::transcript::whole_patch::{
    PATCH_OUTPUT_PAYLOAD_KEY, has_patch_files, named_patches,
};

use super::transcript::SessionReply;
use crate::agent_tools::AgentToolError;
use crate::agent_tools::session::read::output::{LineCursor, LineCursorKey, LinePlace};
use crate::orchestration::session_directory::{CallerReference, SessionDirectory};

pub(crate) mod output;
mod terminal;

// One session being read: the directory and store it is read through, the key its line cursors
// are drawn under, its id and the name a result uses.
struct SessionReading<'read> {
    directory: &'read SessionDirectory,
    sessions: &'read SessionService,
    cursor_key: &'read LineCursorKey,
    session_id: SessionId,
    name: String,
    terminal: bool,
    terminal_output: Option<TerminalRow>,
}

/// The owner knows whether a refusal contains a protocol address. The
/// title it saw may differ from the one the caller saw during selection.
pub(super) enum ReadError {
    /// Keep the original words for the model alone.
    Position(String),
    /// All other failures keep their ordinary treatment.
    Tool(AgentToolError),
}

impl From<AgentToolError> for ReadError {
    fn from(error: AgentToolError) -> Self {
        Self::Tool(error)
    }
}

impl SessionReply {
    fn empty(name: &str) -> Self {
        Self {
            words: nothing_yet(name),
            display: "No messages yet".into(),
        }
    }

    fn plain(text: String) -> Self {
        Self {
            display: text.clone(),
            words: text,
        }
    }

    fn with_cursor(display: String, cursor: &str) -> Self {
        Self {
            words: format!("{display}\n{}", more_trailer(cursor)),
            display,
        }
    }
}

// Which rows a read shows: the answers alone, or the messages and what `include` names.
struct ShownRows {
    is_answer_only: bool,
    include: HashSet<Include>,
}

// One transcript window's rows, oldest first, and where the read continues.
struct Window {
    rows: Vec<TranscriptReadRow>,
    has_more: bool,
    next_cursor: Option<EventCursor>,
}

// One row's text, and the part of it a read by the row's id serves on past a page's cut.
struct RowPiece {
    text: String,
    display: Option<String>,
    served: Option<ServedPart>,
}

// The tail of a row's text that a read by the row's id serves, from `start`, a byte offset in
// the row's text.
struct ServedPart {
    start: usize,
    text: ServedText,
}

// What a read by a row's id serves: the text's lines, or the list of the files a tool call
// changed.
#[derive(Clone, Copy)]
enum ServedText {
    Lines,
    ChangedFiles,
}

// The members a read takes from a row of either arm.
struct RowParts<'row> {
    id: &'row str,
    event_type: &'row str,
    payload: &'row Map<String, Value>,
    content: RowContent<'row>,
}

enum RowContent<'row> {
    Available(&'row str),
    Large(u64),
    Unavailable,
}

/// A hosted or terminal tool call supplies the live standing for a peer and a
/// transcript opening where the caller has one.
pub(in crate::agent_tools) struct ReadCall<'a> {
    /// Publishes the selected title before reading the other session.
    pub(in crate::agent_tools) executor: &'a super::SessionToolExecutor,
    /// The original approved call.
    pub(in crate::agent_tools) call: &'a super::CallbackToolInvocation,
    /// Only a hosted invocation records the call.
    pub(in crate::agent_tools) row: Option<&'a mut SessionToolUpdatedPayload>,
}

/// `session_read` for a call `caller` makes, its line cursors drawn under `cursor_key`. Refuses,
/// in the text the model reads, a name the directory does not resolve to one session, or an
/// output, hit or cursor the session does not hold. Provider records remain read-only.
pub(in crate::agent_tools) async fn read_session(
    directory: &SessionDirectory,
    sessions: &SessionService,
    cursor_key: &LineCursorKey,
    caller: &SessionId,
    peers: super::remote::Reports,
    mut activity: Option<ReadCall<'_>>,
    arguments: SessionReadArguments,
) -> Result<String, AgentToolError> {
    let listing = directory
        .read_entries()
        .await
        .map_err(AgentToolError::failed)?;
    let selected = listing.select(
        &peers,
        caller,
        &arguments.session,
        CallerReference::Refused(|name| {
            format!("{name} is this session. Choose another session to read.")
        }),
    )?;
    let standing = if let Some(activity) = &mut activity {
        activity
            .executor
            .address_row(
                activity.call,
                activity.row.as_deref_mut(),
                &listing.labels(&peers).label(selected.title()),
            )
            .await?;
        activity.call.standing.as_ref()
    } else {
        None
    };
    let result = match selected {
        super::Selected::Peer(choice) => choice.read(arguments, standing).await,
        super::Selected::Local(target) => {
            read_selected(directory, sessions, cursor_key, target, arguments).await
        }
    };
    let row = activity.and_then(|activity| activity.row);
    match result {
        Ok(page) => {
            if let Some(row) = row {
                super::transcript::record_result(row, &page.display);
            }
            Ok(page.words)
        }
        Err(ReadError::Position(words)) => {
            if let Some(row) = row {
                row.failed = true;
                super::transcript::record_result(row, "Couldn't read this part of the session");
            }
            Err(AgentToolError::Refused(words))
        }
        Err(ReadError::Tool(error)) => Err(error),
    }
}

/// Read only the conversation resolved on its owning machine.
pub(super) async fn read_selected(
    directory: &SessionDirectory,
    sessions: &SessionService,
    cursor_key: &LineCursorKey,
    target: &super::SessionDirectoryEntry,
    arguments: SessionReadArguments,
) -> Result<SessionReply, ReadError> {
    let name = target.label().to_owned();
    let include = arguments
        .include
        .iter()
        .flatten()
        .copied()
        .collect::<HashSet<_>>();
    let shown = ShownRows {
        is_answer_only: arguments.turns.is_none()
            && arguments.around.is_none()
            && include.is_empty(),
        include,
    };
    let terminal = !target.has_record
        || (target.origin.is_typed_in_terminal() && terminal::reads_provider(&arguments));
    let session_id = if terminal {
        target
            .recipient()
            .ok_or_else(|| AgentToolError::Refused(terminal_history_unavailable(&name)))?
    } else {
        SessionId::new(&target.id).map_err(AgentToolError::failed)?
    };
    let reading = SessionReading {
        directory,
        sessions,
        cursor_key,
        session_id,
        name,
        terminal,
        terminal_output: None,
    };
    if terminal {
        let driver = directory
            .providers
            .lookup(&target.provider)
            .map_err(AgentToolError::failed)?;
        let reader = driver
            .conversation_reader()
            .ok_or_else(|| AgentToolError::Refused(terminal_history_unavailable(&reading.name)))?;
        return reading.read_terminal(reader, arguments, shown).await;
    }
    if let Some(output) = &arguments.output {
        let search = arguments.search.as_ref().map(FreeFormText::as_str);
        return reading
            .read_output(
                output.as_str(),
                arguments.lines,
                search,
                arguments.cursor.as_ref(),
            )
            .await;
    }
    let (rows, continues_after) = if let Some(cursor) = &arguments.cursor {
        let after = reading.event_cursor(cursor.as_str())?;
        let window = reading
            .read_window(Some(after), None, None, cursor.as_str())
            .await?;
        let continues_after = window.has_more.then_some(window.next_cursor).flatten();
        (window.rows, continues_after)
    } else if let Some(around) = &arguments.around {
        let anchor = reading.event_cursor(around.as_str())?;
        let window = reading
            .read_window(None, None, Some(anchor), around.as_str())
            .await?;
        (window.rows, None)
    } else {
        let turns = arguments.turns.map_or(1, |turns| {
            usize::try_from(turns.get()).unwrap_or(usize::MAX)
        });
        (reading.read_latest_turns(turns).await?, None)
    };
    if rows.is_empty() {
        return Ok(SessionReply::empty(&reading.name));
    }
    let mut entries = rows.iter();
    let rows = std::iter::from_fn(move || {
        let row = entries.next()?;
        Some((parts_of(row), row_cursor(row).as_str().to_owned()))
    });
    let next = continues_after.map(|cursor| cursor.as_str().to_owned());
    reading
        .render(rows, &shown, next)
        .await
        .map_err(ReadError::from)
}

impl SessionReading<'_> {
    // A cursor or hit id the model handed back, refused when it is no position at all.
    fn event_cursor(&self, text: &str) -> Result<EventCursor, ReadError> {
        EventCursor::new(text.to_owned())
            .ok_or_else(|| ReadError::Position(position_unknown(text, &self.name)))
    }

    // A position the session does not hold is refused naming the text the model passed.
    async fn read_window(
        &self,
        after_cursor: Option<EventCursor>,
        before_cursor: Option<EventCursor>,
        around_cursor: Option<EventCursor>,
        position: &str,
    ) -> Result<Window, ReadError> {
        let request = TranscriptReadRequest {
            session_id: self.session_id,
            after_cursor,
            before_cursor,
            around_cursor,
            limit: None,
        };
        let response = self
            .sessions
            .read_transcript_window(request)
            .await
            .map_err(|error| {
                if matches!(
                    error,
                    TranscriptReadError::CursorUnresolvable(_) | TranscriptReadError::Refused(_)
                ) {
                    ReadError::Position(position_unknown(position, &self.name))
                } else {
                    ReadError::from(AgentToolError::failed(error))
                }
            })?;
        Ok(match response {
            TranscriptReadResponse::Continuing(page) => Window {
                rows: page.entries.into_vec(),
                has_more: true,
                next_cursor: Some(page.next_cursor),
            },
            TranscriptReadResponse::Terminal(page) => Window {
                rows: page.entries.into_vec(),
                has_more: false,
                next_cursor: page.next_cursor,
            },
        })
    }

    // The rows of the session's latest `turns` turns, each turn starting at a message the session
    // took, read backward from its newest readable event one window at a time.
    async fn read_latest_turns(&self, turns: usize) -> Result<Vec<TranscriptReadRow>, ReadError> {
        let directory = self.directory;
        let bound = session_read_bound(
            |session_id: &SessionId| (directory.read_damaged_from_sequence)(session_id),
            &self.session_id,
            None,
        );
        let session_id = self.session_id.to_string();
        let head: Option<i64> = directory
            .pool
            .read(ReadLength::Short, move |reader| {
                reader
                    .query_row(
                        &format!(
                            "SELECT MAX(sequence) FROM {SESSION_EVENTS_TABLE}
                              WHERE session_id = ?1 AND sequence < ?2"
                        ),
                        params![session_id, bound],
                        |row| row.get(0),
                    )
                    .map_err(AgentToolError::from)
            })
            .await?;
        let Some(head) = head else {
            return Ok(Vec::new());
        };
        let mut before = Some(encode_event_cursor(head).map_err(AgentToolError::failed)?);
        let mut rows: Vec<TranscriptReadRow> = Vec::new();
        while let Some(cursor) = before.take() {
            let position = cursor.as_str().to_owned();
            let window = self
                .read_window(None, Some(cursor), None, &position)
                .await?;
            let mut older = window.rows;
            older.append(&mut rows);
            rows = older;
            if rows.iter().filter(|row| is_user_message(row)).count() >= turns {
                break;
            }
            if window.has_more {
                before = window.next_cursor;
            }
        }
        let starts: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| is_user_message(row))
            .map(|(index, _)| index)
            .collect();
        let first = starts
            .len()
            .checked_sub(turns)
            .map_or(0, |start| starts[start]);
        Ok(rows.split_off(first))
    }

    // The rows `shown` keeps as text, cut at a page's size with the cursor of the last row taken;
    // `continues_after` names where a window that holds more goes on.
    async fn render<'row>(
        &self,
        rows: impl IntoIterator<Item = (Option<RowParts<'row>>, String)>,
        shown: &ShownRows,
        continues_after: Option<String>,
    ) -> Result<SessionReply, AgentToolError> {
        let mut pieces: Vec<String> = Vec::new();
        let mut display = String::new();
        let mut length = 0;
        let mut taken: Option<String> = None;
        let mut next = continues_after;
        for (parts, cursor) in rows {
            let Some(parts) = parts else {
                taken = Some(cursor);
                continue;
            };
            if let Some(mut piece) = self.piece_of(&parts, shown).await? {
                if !pieces.is_empty() && length + piece.text.len() > READ_PAGE_MAX_BYTES {
                    next = taken;
                    break;
                }
                length += piece.text.len();
                let mut rest = None;
                if piece.text.len() > READ_PAGE_MAX_BYTES {
                    let cut = page_cut(&piece.text, READ_PAGE_MAX_BYTES);
                    rest = self.rest_of_cut_row(parts.id, &piece, cut);
                    piece.text.truncate(cut);
                }
                // The protocol page alone determines which rows and bytes were read.
                // A nested display can be longer than its protocol reply.
                if display.len() < READ_PAGE_MAX_BYTES {
                    let inline = match parts.content {
                        RowContent::Available(text) => Some(text),
                        RowContent::Large(_) | RowContent::Unavailable => None,
                    };
                    // The turn describes an omitted output only by its size. A subsequent
                    // explicit output read owns the contents, including list entries.
                    let projection = if inline.is_some()
                        || parts.event_type == SessionEventType::AgentToolCallInvoked.as_str()
                    {
                        self.visible_session_tool(parts.id, parts.event_type, parts.payload, inline)
                            .await?
                    } else {
                        None
                    };
                    let session_tool = match projection {
                        Some(
                            NestedToolText::Display(text)
                            | NestedToolText::Answer {
                                display: Some(text),
                                ..
                            },
                        ) => Some(text),
                        Some(NestedToolText::Items { summary, body, .. }) => {
                            Some(format!("{summary}\n{body}"))
                        }
                        // A large reply contributes only its size to this turn.
                        // Its answer is selected by the subsequent output read.
                        Some(NestedToolText::Answer {
                            start,
                            display: None,
                        }) => inline.map(|body| {
                            usize::try_from(start)
                                .ok()
                                .and_then(|offset| body.get(offset..))
                                .unwrap_or("Output unavailable")
                                .to_owned()
                        }),
                        None => None,
                    };
                    let visible = session_tool
                        .as_ref()
                        .or(piece.display.as_ref())
                        .unwrap_or(&piece.text);
                    if !display.is_empty() {
                        display.push('\n');
                    }
                    let room = READ_PAGE_MAX_BYTES - display.len();
                    display.push_str(&visible[..visible.floor_char_boundary(room)]);
                }
                pieces.push(piece.text);
                pieces.extend(rest);
            }
            taken = Some(cursor);
        }
        if let Some(cursor) = next {
            pieces.push(more_trailer(cursor.as_str()));
        }
        if pieces.is_empty() {
            return Ok(SessionReply::empty(&self.name));
        }
        Ok(SessionReply {
            words: pieces.join("\n"),
            display,
        })
    }

    // Resolve by the stored opening, even when a read starts at the result or a
    // later handoff supplied the verified session family. Never inspect user text.
    async fn visible_session_tool(
        &self,
        id: &str,
        kind: &str,
        payload: &Map<String, Value>,
        inline: Option<&str>,
    ) -> Result<Option<NestedToolText>, AgentToolError> {
        if !matches!(
            SessionEventType::from_wire_name(kind),
            Some(
                SessionEventType::AgentToolCallInvoked
                    | SessionEventType::AgentToolCallCompleted
                    | SessionEventType::AgentToolCallFailed
            )
        ) {
            return Ok(None);
        }
        if !self.terminal {
            let session = self.session_id;
            let bound =
                session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
            let id = id.to_owned();
            let call = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    session_text(reader, session, &id, bound).map_err(AgentToolError::from)
                })
                .await?;
            if call.is_some() {
                return Ok(call);
            }
        }
        let family = payload
            .get("action")
            .and_then(|action| action.get("appToolFamily"));
        if family.and_then(Value::as_str) != Some("session") {
            return Ok(None);
        }
        let word = payload
            .get("toolWord")
            .and_then(Value::as_str)
            .unwrap_or("Tool");
        let display = match inline {
            Some(input) if kind == SessionEventType::AgentToolCallInvoked.as_str() => {
                imported_heading(word, input)
            }
            _ => word.to_owned(),
        };
        Ok(Some(NestedToolText::Display(display)))
    }

    // The line that ends `piece`, the row `output`'s text cut at its byte `cut`: the id and the
    // cursor its served part reads on under. `None` for a row with no served part, which no row
    // longer than a page is, since the parts it shows inline stay under a page.
    fn rest_of_cut_row(&self, output: &str, piece: &RowPiece, cut: usize) -> Option<String> {
        let served = piece.served.as_ref()?;
        let text = &piece.text[served.start..];
        // A cut before the served part reads it from its start.
        let offset = cut.saturating_sub(served.start);
        let byte_offset = |offset: usize| u64::try_from(offset).expect("an offset fits 64 bits");
        Some(match served.text {
            ServedText::ChangedFiles => rest_of_changed_files(
                output,
                &self.line_cursor(
                    output,
                    &LineCursor {
                        line: 1,
                        offset: byte_offset(offset),
                        place: LinePlace::ChangedFiles,
                    },
                ),
            ),
            ServedText::Lines => {
                let line = 1 + byte_offset(text[..offset].matches('\n').count());
                let is_at_line_start = offset == 0 || text[..offset].ends_with('\n');
                // A cut at a line's end goes on at the next line's start; `page_cut` never cuts
                // inside a line ending's `\r\n`.
                let next = if text[offset..].starts_with('\n') {
                    LineCursor {
                        line: line + 1,
                        offset: byte_offset(offset + 1),
                        place: LinePlace::Start,
                    }
                } else {
                    LineCursor {
                        line,
                        offset: byte_offset(offset),
                        place: if is_at_line_start {
                            LinePlace::Start
                        } else {
                            LinePlace::Inside
                        },
                    }
                };
                rest_of_row(output, line, &self.line_cursor(output, &next))
            }
        })
    }

    // One row's text, or `None` for a row the read does not show.
    async fn piece_of(
        &self,
        parts: &RowParts<'_>,
        shown: &ShownRows,
    ) -> Result<Option<RowPiece>, AgentToolError> {
        let event_type = parts.event_type;
        let includes = |include| shown.include.contains(&include);
        // A text that opens with `label`, its rest served by its lines.
        let lines_after = |label: &str, rest: &str| RowPiece {
            text: format!("{label}{rest}"),
            display: None,
            served: Some(ServedPart {
                start: label.len(),
                text: ServedText::Lines,
            }),
        };
        if event_type == SessionEventType::AgentMessageSent.as_str() {
            let body = self.body_of(parts).await?;
            return Ok(Some(lines_after("answer: ", &body.unwrap_or_default())));
        }
        if shown.is_answer_only {
            return Ok(None);
        }
        if event_type == SessionEventType::UserMessageSent.as_str() {
            let RowContent::Available(message) = parts.content else {
                return Ok(None);
            };
            return Ok(Some(lines_after("message: ", message)));
        }
        if event_type == SessionEventType::AgentToolCallInvoked.as_str() && includes(Include::Tools)
        {
            let tool = parts
                .payload
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let piece = match parts.content {
                RowContent::Available(body) => lines_after(&format!("tool {tool}: "), body),
                RowContent::Large(_) | RowContent::Unavailable => RowPiece {
                    text: format!("tool {tool}"),
                    display: None,
                    served: None,
                },
            };
            return Ok(Some(piece));
        }
        let is_tool_end = event_type == SessionEventType::AgentToolCallCompleted.as_str()
            || event_type == SessionEventType::AgentToolCallFailed.as_str();
        if !is_tool_end {
            return Ok(None);
        }
        // The output address and continuation instructions are for the model only.
        let (mut text, mut display) = if includes(Include::Outputs) && !is_patch_body(parts.payload)
        {
            let id = parts.id;
            let (text, display) = match parts.content {
                RowContent::Available(body) => {
                    (format!("output {id}: {body}"), format!("output: {body}"))
                }
                RowContent::Large(bytes) => (
                    format!("output {id}: {bytes} bytes, read it with output \"{id}\""),
                    format!("output: {bytes} bytes"),
                ),
                RowContent::Unavailable => (format!("output {id}"), "Output unavailable".into()),
            };
            (text, Some(display))
        } else {
            (String::new(), None)
        };
        let mut served = None;
        if includes(Include::Changes)
            && let Some(changed) = changed_files_text(event_type, parts.payload)?
        {
            if let Some(visible) = &mut display {
                visible.push_str("\nchanged: ");
                visible.push_str(&changed);
                text.push('\n');
            }
            text.push_str("changed: ");
            served = Some(ServedPart {
                start: text.len(),
                text: ServedText::ChangedFiles,
            });
            text.push_str(&changed);
        }
        Ok((!text.is_empty()).then_some(RowPiece {
            text,
            display,
            served,
        }))
    }

    // A row's body as far as a page shows it: the one its row carries, or a large one read part
    // by part until it runs past a page.
    async fn body_of(&self, parts: &RowParts<'_>) -> Result<Option<String>, AgentToolError> {
        match parts.content {
            RowContent::Available(body) => Ok(Some(body.to_owned())),
            RowContent::Unavailable => Ok(None),
            RowContent::Large(_) => {
                let mut body = String::new();
                let read = self
                    .read_body_parts(parts.id, 0, |part| {
                        body.push_str(part);
                        if body.len() > READ_PAGE_MAX_BYTES {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    })
                    .await?;
                Ok(read.map(|_| body))
            }
        }
    }

    // Hands a row's body from its byte `offset` to `each` part by part until `each` breaks,
    // answering how the read ended; `None` for a row the session does not hold or one with no
    // body.
    async fn read_body_parts(
        &self,
        row_id: &str,
        mut offset: u64,
        mut each: impl FnMut(&str) -> ControlFlow<()>,
    ) -> Result<Option<ControlFlow<()>>, AgentToolError> {
        loop {
            let part = self
                .sessions
                .read_row_body(self.session_id, row_id.to_owned(), offset)
                .await
                .map_err(AgentToolError::failed)?;
            match part {
                None | Some(TranscriptBodyReadResponse::Unavailable { .. }) => return Ok(None),
                Some(TranscriptBodyReadResponse::Available {
                    body: part,
                    next_offset,
                    ..
                }) => {
                    let flow = each(part.as_str());
                    match (flow, next_offset) {
                        (ControlFlow::Continue(()), Some(next)) => offset = next.get(),
                        (flow, _) => return Ok(Some(flow)),
                    }
                }
            }
        }
    }
}

fn parts_of(row: &TranscriptReadRow) -> Option<RowParts<'_>> {
    let (id, event_type, payload, content) = match row {
        TranscriptReadRow::RollbackBoundary(_) => return None,
        TranscriptReadRow::Run(entry) => (
            entry.id.as_str(),
            entry.event_type.as_str(),
            &entry.payload,
            &entry.content,
        ),
        TranscriptReadRow::General(entry) => (
            entry.id.as_str(),
            entry.event_type.as_str(),
            &entry.payload,
            &entry.content,
        ),
    };
    let content = if event_type == SessionEventType::UserMessageSent.as_str() {
        RowContent::Available(message_text_of(payload))
    } else {
        match content {
            TranscriptRowContent::Available { body, .. } => RowContent::Available(body.as_str()),
            TranscriptRowContent::Unavailable { .. } => RowContent::Unavailable,
            TranscriptRowContent::Large { content_length } => {
                RowContent::Large(content_length.get())
            }
        }
    };
    Some(RowParts {
        id,
        event_type,
        payload,
        content,
    })
}

fn row_cursor(row: &TranscriptReadRow) -> &EventCursor {
    match row {
        TranscriptReadRow::RollbackBoundary(boundary) => &boundary.cursor,
        TranscriptReadRow::Run(entry) => &entry.cursor,
        TranscriptReadRow::General(entry) => &entry.cursor,
    }
}

fn is_user_message(row: &TranscriptReadRow) -> bool {
    parts_of(row)
        .is_some_and(|parts| parts.event_type == SessionEventType::UserMessageSent.as_str())
}

// Where a page with `room` bytes cuts `text`, which runs past it: on a character's boundary, and
// before the character ahead of a carriage return the cut would fall at or just after, so a line
// ending's `\r\n` stays whole on the next page and that page never opens on an empty rest.
fn page_cut(text: &str, room: usize) -> usize {
    let mut cut = text.floor_char_boundary(room);
    if text[..cut].ends_with('\r') && text[cut..].starts_with('\n') {
        cut -= 1;
    }
    if text[cut..].starts_with('\r') {
        cut = text.floor_char_boundary(cut.saturating_sub(1));
    }
    cut
}

// The text of a message the session took, from its event's payload.
fn message_text_of(payload: &Map<String, Value>) -> &str {
    payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

// Patch-only bodies are storage envelopes, never printed tool output.
fn is_patch_body(payload: &Map<String, Value>) -> bool {
    has_patch_files(payload) && !payload.contains_key(PATCH_OUTPUT_PAYLOAD_KEY)
}

// Use the completion's declared paths for both inline and paged results. A tool can
// print arbitrary JSON, including an unrelated object with a list called "files".
fn changed_files_text(
    event_type: &str,
    payload: &Map<String, Value>,
) -> Result<Option<String>, AgentToolError> {
    if event_type != SessionEventType::AgentToolCallCompleted.as_str() {
        return Ok(None);
    }
    let files = named_patches(payload).map_err(AgentToolError::failed)?;
    Ok(files.map(|patches| {
        patches
            .as_slice()
            .iter()
            .map(|patch| patch.path.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }))
}

#[cfg(test)]
mod tests;
