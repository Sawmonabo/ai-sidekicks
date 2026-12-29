//! Check a set of actual client ids in one pass. A matching item is evidence
//! on its own. Absence needs a complete, settled and stable provider record.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::value::RawValue;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::MessageDispatch;
use sidekicks_provider::driver::run_control::TakenMessages;
use sidekicks_provider::port::session_message_reading_publisher::{
    NoteProof, NoteReceipt, NoteReceipts,
};

use super::{
    CODEX_TURNS_PAGE_LIMIT, ItemReading, ListedItemEntry, ListedTurnId, ListedUserMessage,
    read_items_page, read_newest_items, read_turns_page,
};
use crate::app_server_protocol::{
    THREAD_ITEMS_LIST_METHOD, THREAD_TURNS_LIST_METHOD, TurnItemsView, USER_MESSAGE_ITEM_TYPE,
};
use crate::session::errors::CodexError;
use crate::session::owed_turn_ends::read_codex_listed_turn;
use crate::thread::view::{CodexThreadStatus, request_thread_reading};
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexPageCursors, read_codex_object,
};
use crate::turn_evidence::CodexTurnStatus;

impl NoteReceipts for CodexAppServerConnection {
    fn check<'a>(
        &'a self,
        conversation: &'a str,
        notes: Vec<NoteProof>,
    ) -> BoxFuture<'a, Result<Vec<NoteReceipt>, DriverError>> {
        Box::pin(async move {
            let mut sought = notes
                .iter()
                .map(|note| (note.input.clone(), None))
                .collect();
            let mut observed = HashMap::new();
            // This check shares the opening prompt's deadline. Keep partial matches and
            // defer unfinished checks to a later prompt.
            let complete = read_record(
                self,
                conversation,
                &mut sought,
                Duration::from_secs(2),
                |id, item| {
                    // A model retry may carry the original client id without the first text block.
                    let digest = note_digest(item);
                    let matched = notes
                        .iter()
                        .any(|note| note.input == id && digest.as_ref() == Some(&note.digest));
                    observed.insert(id.to_owned(), digest);
                    matched
                },
            )
            .await?;
            Ok(notes
                .into_iter()
                .map(|note| match observed.get(&note.input) {
                    Some(Some(digest)) if digest == &note.digest => NoteReceipt::Accepted,
                    None if complete => NoteReceipt::Refused,
                    _ => NoteReceipt::Unconfirmed,
                })
                .collect())
        })
    }
}

fn note_digest(item: &RawValue) -> Option<String> {
    let message = read_codex_object::<serde_json::Value>(item.get())?;
    let first = message.get("content")?.get(0)?;
    (first.get("type")?.as_str()? == "text").then_some(())?;
    Some(NoteProof::digest(first.get("text")?.as_str()?))
}

/// Keep every positive match, even when the remaining input is unreadable.
/// Fails on a provider read that found no receipts before the error.
pub(crate) async fn find_codex_receipts(
    connection: &CodexAppServerConnection,
    lead: &str,
    helper: Option<&SubagentId>,
    writes: &[MessageDispatch],
) -> Result<TakenMessages, CodexError> {
    let thread = helper.map_or(lead, SubagentId::as_str);
    if helper.is_some() && thread == lead {
        return Ok(TakenMessages::from_record(writes, |_| false, false));
    }
    let mut sought: HashMap<_, _> = writes
        .iter()
        .map(|write| (write.provider_id.to_string(), None))
        .collect();
    let complete = read_record(
        connection,
        thread,
        &mut sought,
        CODEX_REQUEST_TIMEOUT,
        |_, _| true,
    )
    .await?;
    Ok(TakenMessages::from_record(
        writes,
        |id| sought.get(id).is_some_and(Option::is_some),
        // A direct input may have reached the helper before its client id
        // was recorded. Even a complete history cannot authorize replay.
        complete && helper.is_none(),
    ))
}

/// A terminal reply belongs only to the opening user item. A steer has a receipt,
/// too, but no claim on that turn's answer.
pub(crate) async fn terminal_receipt(
    connection: &CodexAppServerConnection,
    thread: &str,
    reference: sidekicks_contracts::session::id::SessionId,
    message: &str,
    sent: Option<(&str, bool)>,
    observed: Option<&str>,
) -> Result<sidekicks_provider::driver::session_messages::SessionMessageReceipt, CodexError> {
    use sidekicks_provider::driver::session_messages::{SessionMessageReceipt, TerminalTurn};
    let mut sought = HashMap::from([(message.to_owned(), None)]);
    let complete = read_record(
        connection,
        thread,
        &mut sought,
        CODEX_REQUEST_TIMEOUT,
        |_, _| true,
    )
    .await?;
    let Some(turn) = sought.remove(message).flatten() else {
        return Ok(if complete && observed.is_none() {
            SessionMessageReceipt::Absent
        } else {
            SessionMessageReceipt::Unconfirmed
        });
    };
    // A later run may reuse the client id. It cannot inherit a wait
    // already bound to a different turn, even as an absorbed message.
    if observed.is_some_and(|expected| expected != turn) {
        return Ok(SessionMessageReceipt::Unconfirmed);
    }
    let record = || TerminalTurn::record(crate::DESCRIPTOR.provider_id(), reference, thread, &turn);
    if let Some((expected, opened)) = sent {
        if expected != turn {
            return Ok(SessionMessageReceipt::Unconfirmed);
        }
        return Ok(SessionMessageReceipt::Delivered {
            turn_record: opened.then(record),
        });
    }
    let page = read_items_page(connection, thread, &turn, None, ItemReading::Full).await;
    let opened = page
        .inspect_err(|error| {
            tracing::warn!(
                error = &RedactedError::new(error) as &(dyn Error + 'static),
                "Codex could not verify the opening of a delivered turn"
            );
        })
        .ok()
        .and_then(|page| {
            let first = page.data.first()?;
            let entry = read_codex_object::<ListedItemEntry>(first.get())?;
            if entry.turn_id.as_deref() != Some(turn.as_str()) {
                return None;
            }
            let item = read_codex_object::<ListedUserMessage>(entry.item?.get())?;
            if item.item_type.as_deref() != Some(USER_MESSAGE_ITEM_TYPE) {
                return None;
            }
            Some(item.client_id.filter(|id| !id.is_empty())? == message)
        });
    Ok(match opened {
        Some(opened) => SessionMessageReceipt::Delivered {
            turn_record: opened.then(record),
        },
        None => SessionMessageReceipt::OpeningUnconfirmed {
            turn_record: record(),
        },
    })
}

async fn read_record(
    connection: &CodexAppServerConnection,
    thread: &str,
    sought: &mut HashMap<String, Option<String>>,
    timeout: Duration,
    confirms: impl FnMut(&str, &RawValue) -> bool,
) -> Result<bool, CodexError> {
    let read =
        tokio::time::timeout(timeout, check_record(connection, thread, sought, confirms)).await;
    let complete = match read {
        Ok(Ok(complete)) => complete,
        Ok(Err(error)) if sought.values().all(Option::is_none) => return Err(error),
        Ok(Err(error)) => {
            tracing::warn!(
                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                "Codex could not finish reading message receipts"
            );
            false
        }
        Err(_) => false,
    };
    Ok(complete)
}

async fn check_record(
    connection: &CodexAppServerConnection,
    thread: &str,
    sought: &mut HashMap<String, Option<String>>,
    mut confirms: impl FnMut(&str, &RawValue) -> bool,
) -> Result<bool, CodexError> {
    let mut remaining = sought.len();
    let mut complete = true;
    let mut revision = None;
    let mut turns = HashSet::new();
    let mut newest = None;
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    loop {
        let page = read_turns_page(
            connection,
            thread,
            cursor,
            CODEX_TURNS_PAGE_LIMIT,
            TurnItemsView::NotLoaded,
            None,
        )
        .await?
        .ok_or_else(incomplete_record)?;
        complete &=
            page.has_cursor && !page.data.is_empty() && page.next_cursor.as_deref() != Some("");
        if let Some(current) = page.items_revision.filter(|value| !value.is_empty()) {
            complete &= revision.get_or_insert(current.clone()) == &current;
        } else {
            complete = false;
        }
        for turn in page.data {
            let Some(id) = read_codex_object::<ListedTurnId>(turn.get())
                .and_then(|listed| listed.id)
                .filter(|id| !id.is_empty())
            else {
                complete = false;
                continue;
            };
            newest.get_or_insert_with(|| id.clone());
            if !turns.insert(id) {
                complete = false;
                continue;
            }
            complete &= matches!(
                read_codex_listed_turn(&turn).status,
                Some(
                    CodexTurnStatus::Completed
                        | CodexTurnStatus::Interrupted
                        | CodexTurnStatus::Failed
                )
            );
        }
        cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            break;
        }
    }
    // A page for each turn would make a long conversation require thousands
    // of requests. Read one descending list and check coverage against the headers.
    let mut visited = HashSet::new();
    let mut saw_user = false;
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    loop {
        let page = read_newest_items(connection, thread, None, cursor).await?;
        complete &=
            page.has_cursor && !page.data.is_empty() && page.next_cursor.as_deref() != Some("");
        for raw in page.data {
            let Some(entry) = read_codex_object::<ListedItemEntry>(raw.get()) else {
                complete = false;
                continue;
            };
            let Some(turn) = entry.turn_id.filter(|turn| turns.contains(turn)) else {
                complete = false;
                continue;
            };
            visited.insert(turn.clone());
            let Some(raw_item) = entry.item else {
                complete = false;
                continue;
            };
            let Some(item) = read_codex_object::<ListedUserMessage>(raw_item.get()) else {
                complete = false;
                continue;
            };
            complete &= item.id.is_some_and(|id| !id.is_empty());
            match item.item_type.as_deref() {
                Some(USER_MESSAGE_ITEM_TYPE) => {
                    if let Some(id) = item.client_id.filter(|id| !id.is_empty()) {
                        saw_user = true;
                        if let Some(found) = sought.get_mut(&id)
                            && found.is_none()
                            && confirms(&id, &raw_item)
                        {
                            *found = Some(turn);
                            remaining -= 1;
                        }
                    } else {
                        complete = false;
                    }
                }
                Some("") | None => complete = false,
                Some(_) => {}
            }
            if remaining == 0 {
                return Ok(true);
            }
        }
        cursor = cursors.next(THREAD_ITEMS_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            break;
        }
    }
    if !complete || !saw_user || visited != turns {
        return Ok(false);
    }
    let reading = request_thread_reading(connection, thread, CODEX_REQUEST_TIMEOUT)
        .await?
        .ok_or_else(incomplete_record)?;
    if reading.id.as_deref() != Some(thread)
        || !matches!(
            reading.status,
            Some(CodexThreadStatus::NotLoaded | CodexThreadStatus::Idle)
        )
    {
        return Ok(false);
    }
    let current = read_turns_page(connection, thread, None, 1, TurnItemsView::NotLoaded, None)
        .await?
        .ok_or_else(incomplete_record)?;
    let [head] = current.data.as_slice() else {
        return Ok(false);
    };
    Ok(current.items_revision == revision
        && current.has_cursor
        && current.next_cursor.as_deref() != Some("")
        && read_codex_object::<ListedTurnId>(head.get()).and_then(|turn| turn.id) == newest
        && matches!(
            read_codex_listed_turn(head).status,
            Some(
                CodexTurnStatus::Completed | CodexTurnStatus::Interrupted | CodexTurnStatus::Failed
            )
        ))
}

fn incomplete_record() -> CodexError {
    CodexError::Transport {
        detail: "Codex could not confirm whether the conversation took the message.".to_owned(),
        cause: None,
    }
}
