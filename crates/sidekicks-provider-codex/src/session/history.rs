//! A conversation's turns, and the turn one of the person's messages started, read back from
//! Codex page by page, since a resume asks only for the newest turn.

mod import;
mod receipts;

pub(crate) use receipts::{find_codex_receipts, terminal_receipt};

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::error_code::JsonRpcErrorCode;

use crate::app_server_protocol::{
    AGENT_MESSAGE_ITEM_TYPE, SortDirection, THREAD_ITEMS_LIST_METHOD, THREAD_TURNS_LIST_METHOD,
    ThreadItemOutputDeferral, ThreadItemsListParams, ThreadResumeInitialTurnsPageParams,
    ThreadTurnsListParams, TurnItemsView, USER_MESSAGE_ITEM_TYPE,
};
use crate::delivery::children::background::is_codex_wait_call;
use crate::session::errors::CodexError;
use crate::session::owed_turn_ends::is_codex_turn_in_progress;
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors, read_codex_object};

pub(crate) mod record;

/// The status of an item Codex has started and not yet ended.
const CODEX_ITEM_IN_PROGRESS_STATUS: &str = "inProgress";

/// The largest page `thread/turns/list` returns.
const CODEX_TURNS_PAGE_LIMIT: u32 = 100;

/// Codex's refusal for a conversation no message has reached yet, which holds no turn.
const CODEX_NOT_MATERIALIZED_MESSAGE: &str = "is not materialized yet";

/// The words of Codex's failure to read a conversation whose first message it has taken and not
/// yet written, which holds no turn on record either; its message ends with the second.
const CODEX_UNWRITTEN_ROLLOUT_MESSAGES: [&str; 2] =
    ["failed to read session metadata", " is empty"];

/// The continuation named by a page, or the exclusive anchor within a known turn.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum CodexItemsCursor {
    /// The opaque continuation as the server sent it.
    Page(String),
    /// The last known item of a partially listed turn.
    Anchor(CodexItemAnchor),
}

/// A turn-local anchor whose item is excluded from the next page.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum CodexItemAnchor {
    /// Continue after a specific item.
    Item {
        /// The item the next page starts after.
        item_id: String,
    },
}

/// One turn of a conversation as `thread/turns/list` lists it.
#[derive(Debug)]
pub(crate) struct CodexListedTurn {
    /// The turn's id.
    pub(crate) id: String,
    /// The turn as Codex listed it, its `status` and `error` among its members.
    pub(crate) turn: Box<RawValue>,
}

// Ordinary reads accept a missing cursor at the end. To prove a negative
// receipt the provider must explicitly finish each list.
#[derive(Deserialize)]
#[serde(from = "WirePage")]
struct CodexPage {
    data: Vec<Box<RawValue>>,
    next_cursor: Option<String>,
    has_cursor: bool,
    items_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WirePage {
    data: Vec<Box<RawValue>>,
    #[serde(default)]
    next_cursor: PageCursor,
    items_revision: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(untagged)]
enum PageCursor {
    Present(Option<String>),
    #[default]
    #[serde(skip)]
    Missing,
}

impl From<WirePage> for CodexPage {
    fn from(page: WirePage) -> Self {
        let (next_cursor, has_cursor) = match page.next_cursor {
            PageCursor::Present(cursor) => (cursor, true),
            PageCursor::Missing => (None, false),
        };
        Self {
            data: page.data,
            next_cursor,
            has_cursor,
            items_revision: page.items_revision,
        }
    }
}

#[derive(Deserialize)]
struct ListedTurnId {
    id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedTurnStart {
    id: Option<String>,
    started_at: Option<i64>,
}

#[derive(Deserialize)]
struct ListedTurnSummary {
    id: Option<String>,
    #[serde(default)]
    items: Vec<Box<RawValue>>,
}

#[derive(Deserialize)]
struct ListedItemEntry {
    #[serde(rename = "turnId")]
    turn_id: Option<String>,
    item: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedUserMessage {
    id: Option<String>,
    #[serde(rename = "type")]
    item_type: Option<String>,
    client_id: Option<String>,
}

/// One of the person's messages a search of a conversation's turns looks for the turn of.
#[derive(Clone, Copy, Debug)]
#[expect(
    clippy::struct_field_names,
    reason = "each field is the id of a different thing: a message, its turn's opener, a turn"
)]
pub(crate) struct CodexSoughtMessage<'a> {
    /// The message's id, which Codex keeps on its item as the `clientId` its `turn/start` or
    /// `turn/steer` was sent with; a `UUIDv7` dates its send.
    pub(crate) message_id: &'a str,
    /// The message that opened the turn this one rode in, where it is another: a turn start sends
    /// only its first message's id, so a turn holding the opener's `clientId` holds this one too.
    pub(crate) opener_id: Option<&'a str>,
    /// The turn the message opened or steered, where a record holds it.
    pub(crate) turn_id: Option<&'a str>,
}

/// What a search of a conversation's turns found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexTurnListing {
    /// Codex lists the turn sought, by its id.
    Listed {
        /// The turn's id.
        turn_id: String,
    },
    /// Codex lists turns and none since the message's send, nor the one running at it, nor one
    /// listed with no start time, is the turn sought or holds the message's id or the id of the
    /// message that opened the turn it rode in.
    Unlisted,
    /// Codex holds the conversation and lists no turn of it: one whose history it has not
    /// projected, or one cut to before its first turn, which the listing cannot tell apart.
    Empty,
    /// What Codex lists shows neither the message nor that it is gone: it has no record of the
    /// conversation's turns yet, as for one no message has reached or whose first message it has
    /// not written, or it serves a legacy thread's items only as each turn's first message, which
    /// a steer is not.
    Indeterminate,
}

/// Every turn of `thread_id`, oldest first, with its items not loaded, since each reader reads a
/// turn's own members only; a conversation no message has reached yet, or whose first message
/// Codex has not written, answers none. Fails as the connection's request does, and with
/// `CodexError::Transport` for a reply that is not a page or names the cursor it was sent as the
/// next.
pub(crate) async fn read_codex_turns(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> Result<Vec<CodexListedTurn>, CodexError> {
    let mut newest_first = Vec::new();
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    loop {
        let Some(page) = read_turns_page(
            connection,
            thread_id,
            cursor.clone(),
            CODEX_TURNS_PAGE_LIMIT,
            TurnItemsView::NotLoaded,
        )
        .await?
        else {
            return Ok(Vec::new());
        };
        newest_first.extend(page.data.into_iter().filter_map(read_listed_turn));
        cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            break;
        }
    }
    // Pages come newest first, the default order.
    newest_first.reverse();
    Ok(newest_first)
}

/// Where `thread_id` lists the turn of the message `sought` names. Its turns are read newest
/// first with no items, and the paging stops at the first turn that started before the second
/// the message was sent in, which no turn of the message can follow. A known turn id found among
/// them answers at once; otherwise the message's `clientId`, or that of the opener of the turn it
/// rode in, is looked for in the items of the turns that paging passed, one turn at a time through
/// `thread/items/list`, or, on a legacy thread that list does not serve, in each turn's first
/// message. Fails as [`read_codex_turns`] does, and with `CodexError::Transport` for a page that
/// names the cursor it was sent as the next.
pub(crate) async fn find_codex_turn(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    sought: CodexSoughtMessage<'_>,
) -> Result<CodexTurnListing, CodexError> {
    let sent_second = sent_second_of(sought.message_id);
    // The turns started since the send and those with no start time, each newest first, and the
    // one running when it was sent.
    let mut since_send = Vec::new();
    let mut undated = Vec::new();
    let mut before_send = None;
    let mut is_any_turn_listed = false;
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    'pages: loop {
        let Some(page) = read_turns_page(
            connection,
            thread_id,
            cursor.clone(),
            CODEX_TURNS_PAGE_LIMIT,
            TurnItemsView::NotLoaded,
        )
        .await?
        else {
            return Ok(CodexTurnListing::Indeterminate);
        };
        for turn in &page.data {
            let Some(listed) = read_codex_object::<ListedTurnStart>(turn.get()) else {
                continue;
            };
            let Some(turn_id) = listed.id.filter(|id| !id.is_empty()) else {
                continue;
            };
            is_any_turn_listed = true;
            if sought.turn_id == Some(turn_id.as_str()) {
                return Ok(CodexTurnListing::Listed { turn_id });
            }
            // A steered message joined the turn running when it was sent, so the first turn
            // started before the send is still searched. Codex dates every turn it opens; a turn
            // with no start time cannot be placed before the send, so the paging goes past it.
            match sent_second.zip(listed.started_at.filter(|started| *started > 0)) {
                Some((sent, started)) if started < sent => {
                    before_send = Some(turn_id);
                    break 'pages;
                }
                Some(_) => since_send.push(turn_id),
                None => undated.push(turn_id),
            }
        }
        cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            break;
        }
    }
    if !is_any_turn_listed {
        return Ok(CodexTurnListing::Empty);
    }
    // The message most often opened the oldest turn started since its send, or steered the one
    // running then, so those two are read first, then any later turn oldest first; with no turn
    // dated before the send, the newest undated turn stands for the running one and the rest
    // follow newest first, nearest the send.
    since_send.reverse();
    let mut since_send = since_send.into_iter();
    let mut undated = undated.into_iter();
    let running_at_send = before_send.or_else(|| undated.next());
    let candidates: Vec<String> = since_send
        .next()
        .into_iter()
        .chain(running_at_send)
        .chain(since_send)
        .chain(undated)
        .collect();
    for (index, turn_id) in candidates.iter().enumerate() {
        match find_turn_item(connection, thread_id, turn_id, ItemReading::Full, |item| {
            sought.is_held_by(item)
        })
        .await
        {
            Ok(true) => {
                return Ok(CodexTurnListing::Listed {
                    turn_id: turn_id.clone(),
                });
            }
            Ok(false) => {}
            Err(error) if error.unsupported_method() == Some(THREAD_ITEMS_LIST_METHOD) => {
                let opened =
                    find_opening_turn(connection, thread_id, &candidates[index..], &sought).await?;
                return Ok(match opened {
                    Some(turn_id) => CodexTurnListing::Listed { turn_id },
                    None => CodexTurnListing::Indeterminate,
                });
            }
            Err(error) => return Err(error),
        }
    }
    Ok(CodexTurnListing::Unlisted)
}

/// The item id of the wait on its helpers that `newest_turn` holds in progress, read from its
/// items, which only a resume of the running conversation asking for them returns; `None` where
/// the turn is over or holds no wait in progress.
pub(crate) fn read_codex_open_wait(newest_turn: &CodexListedTurn) -> Option<String> {
    #[derive(Deserialize)]
    struct ListedItems {
        items: Option<Vec<Map<String, Value>>>,
    }
    if !is_codex_turn_in_progress(&newest_turn.turn) {
        return None;
    }
    read_codex_object::<ListedItems>(newest_turn.turn.get())?
        .items?
        .iter()
        .rev()
        .find_map(|item| {
            let is_open = is_codex_wait_call(item)
                && item.get("status").and_then(Value::as_str)
                    == Some(CODEX_ITEM_IN_PROGRESS_STATUS);
            is_open.then(|| item.get("id").and_then(Value::as_str).map(str::to_owned))?
        })
}

/// The newest turn of `thread_id`, its items not loaded, `None` for a conversation no message has
/// reached yet. Fails as [`read_codex_turns`] does.
pub(crate) async fn read_codex_newest_turn(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> Result<Option<CodexListedTurn>, CodexError> {
    let Some(page) =
        read_turns_page(connection, thread_id, None, 1, TurnItemsView::NotLoaded).await?
    else {
        return Ok(None);
    };
    page.data
        .into_iter()
        .next()
        .map(|turn| {
            read_listed_turn(turn).ok_or_else(|| CodexError::Transport {
                detail: "The Codex service listed a turn without an id.".to_owned(),
                cause: None,
            })
        })
        .transpose()
}

/// The turn `turn_id` of `thread_id`, its items not loaded, found by paging the turns newest
/// first; `None` where the conversation holds no such turn. Fails as [`read_codex_turns`] does.
pub(crate) async fn read_codex_turn(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
) -> Result<Option<CodexListedTurn>, CodexError> {
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    loop {
        let Some(page) = read_turns_page(
            connection,
            thread_id,
            cursor.clone(),
            CODEX_TURNS_PAGE_LIMIT,
            TurnItemsView::NotLoaded,
        )
        .await?
        else {
            return Ok(None);
        };
        let mut turns = page.data.into_iter().filter_map(read_listed_turn);
        if let Some(turn) = turns.find(|turn| turn.id == turn_id) {
            return Ok(Some(turn));
        }
        cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            return Ok(None);
        }
    }
}

/// The last reply the turn `turn_id` of `thread_id` wrote, read from its items newest first;
/// `None` where it wrote none. Fails as the connection's request does, and with
/// `CodexError::Transport` for a reply that is not a page or names the cursor it was sent as the
/// next.
pub(crate) async fn read_codex_turn_reply(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
) -> Result<Option<String>, CodexError> {
    #[derive(Deserialize)]
    struct ListedAgentMessage {
        #[serde(rename = "type")]
        item_type: Option<String>,
        text: Option<String>,
        phase: Option<String>,
    }
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    loop {
        let page = read_newest_items(connection, thread_id, Some(turn_id), cursor).await?;
        let newest_reply = page.data.iter().find_map(|entry| {
            let item = read_codex_object::<ListedItemEntry>(entry.get())?.item?;
            read_codex_object::<ListedAgentMessage>(item.get())
                .filter(|item| {
                    item.item_type.as_deref() == Some(AGENT_MESSAGE_ITEM_TYPE)
                        && item.phase.as_deref() != Some("commentary")
                })?
                .text
        });
        if newest_reply.is_some() {
            return Ok(newest_reply);
        }
        cursor = cursors.next(THREAD_ITEMS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            return Ok(None);
        }
    }
}

/// The page a `thread/resume` asks for: the conversation's newest turn, the live one where a turn
/// runs, with its items as `items_view` asks.
pub(crate) fn compose_codex_newest_turn_page(
    items_view: TurnItemsView,
) -> ThreadResumeInitialTurnsPageParams {
    ThreadResumeInitialTurnsPageParams {
        items_view: Some(items_view),
        limit: Some(1),
        sort_direction: Some(SortDirection::Desc),
    }
}

/// The newest turn a `thread/resume` reply's page holds; `None` where the reply carries no page,
/// as an older Codex answers, or the page holds no turn with an id.
pub(crate) fn read_codex_resumed_newest_turn(reply: &RawValue) -> Option<CodexListedTurn> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ResumeReply {
        initial_turns_page: Option<CodexPage>,
    }
    read_codex_object::<ResumeReply>(reply.get())?
        .initial_turns_page?
        .data
        .into_iter()
        .next()
        .and_then(read_listed_turn)
}

impl CodexSoughtMessage<'_> {
    // Whether a listed item is the person's message sought, or the opener of the turn it rode in.
    fn is_held_by(&self, item: &RawValue) -> bool {
        read_codex_object::<ListedUserMessage>(item.get()).is_some_and(|message| {
            message.item_type.as_deref() == Some(USER_MESSAGE_ITEM_TYPE)
                && message.client_id.as_deref().is_some_and(|client_id| {
                    client_id == self.message_id || self.opener_id == Some(client_id)
                })
        })
    }
}

// The second a message whose id is a UUIDv7 was sent in, from the id's time; `None` for an id of
// another form, whose search then reads every page.
fn sent_second_of(message_id: &str) -> Option<i64> {
    let (seconds, _) = uuid::Uuid::parse_str(message_id)
        .ok()?
        .get_timestamp()?
        .to_unix();
    i64::try_from(seconds).ok()
}

// The turn among `candidates` whose first user message, as Codex's summary of each turn shows it,
// is the message `sought` or the opener of the turn it rode in, the turns of `thread_id` paged
// newest first until every candidate was read; `None` where none opened with either.
async fn find_opening_turn(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    candidates: &[String],
    sought: &CodexSoughtMessage<'_>,
) -> Result<Option<String>, CodexError> {
    let mut unread: HashSet<&str> = candidates.iter().map(String::as_str).collect();
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    while !unread.is_empty() {
        let Some(page) = read_turns_page(
            connection,
            thread_id,
            cursor.clone(),
            CODEX_TURNS_PAGE_LIMIT,
            TurnItemsView::Summary,
        )
        .await?
        else {
            return Ok(None);
        };
        for turn in &page.data {
            let Some(ListedTurnSummary {
                id: Some(turn_id),
                items,
            }) = read_codex_object::<ListedTurnSummary>(turn.get())
            else {
                continue;
            };
            if !unread.remove(turn_id.as_str()) {
                continue;
            }
            if items.iter().any(|item| sought.is_held_by(item)) {
                return Ok(Some(turn_id));
            }
        }
        cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            break;
        }
    }
    Ok(None)
}

/// The contents needed for one turn read.
#[derive(Clone, Copy)]
pub(crate) enum ItemReading {
    /// Read the original items for import or receipt verification.
    Full,
    /// Read command identities without fetching successful output or images.
    Commands {
        /// Maximum pages to inspect before leaving unmatched commands alone.
        max_pages: usize,
    },
}

/// Reads one turn's items until `found` recognizes a match or all pages have been read.
/// Fails on an unreadable page, a repeated cursor or an exhausted cleanup budget.
pub(crate) async fn find_turn_item(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
    reading: ItemReading,
    mut found: impl FnMut(&RawValue) -> bool,
) -> Result<bool, CodexError> {
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    let mut pages = 0;
    loop {
        if let ItemReading::Commands { max_pages } = reading
            && pages == max_pages
        {
            return Err(CodexError::Transport {
                detail: format!("Command lookup reached its limit of {max_pages} pages."),
                cause: None,
            });
        }
        pages += 1;
        let page = read_items_page(
            connection,
            thread_id,
            turn_id,
            cursor.map(CodexItemsCursor::Page),
            reading,
        )
        .await?;
        let is_held = page.data.iter().any(|entry| {
            read_codex_object::<ListedItemEntry>(entry.get())
                .filter(|entry| match reading {
                    ItemReading::Commands { .. } => entry.turn_id.as_deref() == Some(turn_id),
                    ItemReading::Full => entry.turn_id.as_deref().is_none_or(|id| id == turn_id),
                })
                .and_then(|entry| entry.item)
                .is_some_and(|item| found(&item))
        });
        if is_held {
            return Ok(true);
        }
        cursor = cursors.next(THREAD_ITEMS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            return Ok(false);
        }
    }
}

// Newest first, across the conversation for receipts or in one turn for its reply.
async fn read_newest_items(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: Option<&str>,
    cursor: Option<String>,
) -> Result<CodexPage, CodexError> {
    let params = ThreadItemsListParams {
        cursor: cursor.map(CodexItemsCursor::Page),
        defer_images: None,
        defer_output: None,
        limit: None,
        sort_direction: Some(SortDirection::Desc),
        thread_id: thread_id.to_owned(),
        turn_id: turn_id.map(str::to_owned),
    };
    let reply = connection
        .request(THREAD_ITEMS_LIST_METHOD, &params)
        .await?;
    read_page(THREAD_ITEMS_LIST_METHOD, &reply, "items")
}

// One turn's items from the given cursor, in order from oldest to newest.
async fn read_items_page(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
    cursor: Option<CodexItemsCursor>,
    reading: ItemReading,
) -> Result<CodexPage, CodexError> {
    let commands = matches!(reading, ItemReading::Commands { .. });
    let params = ThreadItemsListParams {
        cursor,
        defer_images: commands.then_some(true),
        defer_output: commands.then_some(ThreadItemOutputDeferral {
            command_execution: Some(true),
            mcp_tool_call: Some(true),
        }),
        limit: Some(CODEX_TURNS_PAGE_LIMIT),
        sort_direction: None,
        thread_id: thread_id.to_owned(),
        turn_id: Some(turn_id.to_owned()),
    };
    let reply = connection
        .request(THREAD_ITEMS_LIST_METHOD, &params)
        .await?;
    read_page(THREAD_ITEMS_LIST_METHOD, &reply, "items")
}

// One page of `thread_id`'s turns, newest first, from `cursor`, each turn's items as `items_view`
// asks; `None` for a conversation no message has reached yet, or whose first message Codex has not
// written yet.
async fn read_turns_page(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    cursor: Option<String>,
    limit: u32,
    items_view: TurnItemsView,
) -> Result<Option<CodexPage>, CodexError> {
    let params = ThreadTurnsListParams {
        cursor,
        defer_images: None,
        items_view: Some(items_view),
        limit: Some(limit),
        sort_direction: None,
        thread_id: thread_id.to_owned(),
    };
    let reply = match connection.request(THREAD_TURNS_LIST_METHOD, &params).await {
        Ok(reply) => reply,
        Err(CodexError::ProviderRequest { message, .. })
            if message.contains(CODEX_NOT_MATERIALIZED_MESSAGE) =>
        {
            return Ok(None);
        }
        Err(error) if is_rollout_unwritten(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    read_page(THREAD_TURNS_LIST_METHOD, &reply, "turns").map(Some)
}

// Whether `error` is Codex's internal failure to read a conversation whose record file it has
// made and not yet written to, as right after the first message's `turn/start`.
fn is_rollout_unwritten(error: &CodexError) -> bool {
    let [read_failed, empty] = CODEX_UNWRITTEN_ROLLOUT_MESSAGES;
    matches!(
        error,
        CodexError::ProviderRequest { code, message, .. }
            if *code == i64::from(JsonRpcErrorCode::InternalError.code())
                && message.contains(read_failed)
                && message.ends_with(empty)
    )
}

// A listed turn with its id; an entry with no id is skipped, since a placeholder would shift every
// later position.
fn read_listed_turn(turn: Box<RawValue>) -> Option<CodexListedTurn> {
    let id = read_codex_object::<ListedTurnId>(turn.get())
        .and_then(|listed| listed.id)
        .filter(|id| !id.trim().is_empty())?;
    Some(CodexListedTurn { id, turn })
}

// A reply read as a page, or the transport failure that names what it lacked.
fn read_page(method: &str, reply: &RawValue, entries: &str) -> Result<CodexPage, CodexError> {
    read_codex_object::<CodexPage>(reply.get()).ok_or_else(|| CodexError::Transport {
        detail: format!("The Codex app-server \"{method}\" reply carried no page of {entries}."),
        cause: None,
    })
}
