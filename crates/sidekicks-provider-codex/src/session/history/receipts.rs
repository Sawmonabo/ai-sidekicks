//! Check a set of actual client ids in one pass. A matching item is evidence
//! on its own. Absence needs a complete, settled and stable provider record.

use std::collections::HashSet;

use sidekicks_provider::driver::ports::MessageDispatch;
use sidekicks_provider::driver::run_control::TakenMessages;

use super::{
    CODEX_TURNS_PAGE_LIMIT, ListedItemEntry, ListedTurnId, ListedUserMessage, read_newest_items,
    read_turns_page,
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

/// Keep every positive match, even when the remaining input is unreadable.
/// Fails on a provider read that found no receipts before the error.
pub(crate) async fn find_codex_receipts(
    connection: &CodexAppServerConnection,
    thread: &str,
    writes: &[MessageDispatch],
) -> Result<TakenMessages, CodexError> {
    let mut missing: HashSet<_> = writes
        .iter()
        .map(|write| write.provider_id.to_string())
        .collect();
    let asked = missing.len();
    let read = tokio::time::timeout(
        CODEX_REQUEST_TIMEOUT,
        check_record(connection, thread, &mut missing),
    )
    .await;
    let complete = match read {
        Ok(Ok(complete)) => complete,
        Ok(Err(error)) if missing.len() == asked => return Err(error),
        Ok(Err(error)) => {
            tracing::warn!(%error, "Codex could not finish reading message receipts");
            false
        }
        Err(_) => false,
    };
    Ok(TakenMessages::from_record(
        writes,
        |id| !missing.contains(id),
        complete,
    ))
}

async fn check_record(
    connection: &CodexAppServerConnection,
    thread: &str,
    missing: &mut HashSet<String>,
) -> Result<bool, CodexError> {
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
            visited.insert(turn);
            let Some(item) = entry
                .item
                .and_then(|item| read_codex_object::<ListedUserMessage>(item.get()))
            else {
                complete = false;
                continue;
            };
            complete &= item.id.is_some_and(|id| !id.is_empty());
            match item.item_type.as_deref() {
                Some(USER_MESSAGE_ITEM_TYPE) => {
                    if let Some(id) = item.client_id.filter(|id| !id.is_empty()) {
                        saw_user = true;
                        missing.remove(&id);
                    } else {
                        complete = false;
                    }
                }
                Some("") | None => complete = false,
                Some(_) => {}
            }
            if missing.is_empty() {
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
    let current = read_turns_page(connection, thread, None, 1, TurnItemsView::NotLoaded)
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
