//! Copy the person's active and archived conversations through the app-server's paged reads.

use std::path::PathBuf;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::run::queue::MessageText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::{
    ConversationListing, ConversationRead, ConversationReader, ConversationSource, ImportedTurn,
    StoredConversation,
};
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;

use super::record::recorded_codex_item;
use super::{CODEX_TURNS_PAGE_LIMIT, read_turns_page};
use crate::app_server_protocol::{
    THREAD_LIST_METHOD, THREAD_TURNS_LIST_METHOD, TurnItemsView, USER_MESSAGE_ITEM_TYPE,
};
use crate::delivery::rows::{CodexRowRun, item_type};
use crate::lifecycle::CodexDriver;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::session::errors::CodexError;
use crate::thread::ancestry::{ThreadListing, read_thread_list_page};
use crate::transport::connection::{CodexAppServerConnection, CodexPageCursors};
use crate::turn_evidence::recorded_codex_turn_end;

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
    items: Vec<Map<String, Value>>,
    started_at: Option<i64>,
    status: String,
    error: Option<Value>,
}

impl ConversationReader for CodexDriver {
    fn list_conversations(&self) -> BoxFuture<'_, Result<ConversationListing, DriverError>> {
        Box::pin(async move {
            Ok(self
                .registry
                .read_on_personal_folder(PersonalFolderRead::Config, |service| async move {
                    let connection = service.connection()?;
                    let mut listing = ConversationListing::default();
                    for archived in [false, true] {
                        let mut cursor = None;
                        let mut cursors = CodexPageCursors::default();
                        loop {
                            let page = read_thread_list_page(
                                &connection,
                                cursor,
                                ThreadListing::Interactive { archived },
                            )
                            .await?;
                            for raw in page.data {
                                let thread: ListedConversation =
                                    serde_json::from_str(raw.get()).map_err(internal)?;
                                if let Some(file) = thread.path {
                                    listing.conversations.push(StoredConversation {
                                        provider_session_id: thread.id,
                                        directory: thread.cwd,
                                        title: thread.name,
                                        file,
                                    });
                                }
                            }
                            cursor = cursors.next(THREAD_LIST_METHOD, page.next_cursor)?;
                            if cursor.is_none() {
                                break;
                            }
                        }
                    }
                    if !listing.conversations.is_empty() {
                        let hold = self
                            .registry
                            .hold_service_on_home(service.home().clone())
                            .await?;
                        listing.service_hold = Some(Box::new(hold));
                    }
                    Ok(listing)
                })
                .await?)
        })
    }

    fn read_conversation(
        &self,
        request: ConversationRead,
    ) -> BoxFuture<'_, Result<Vec<ImportedTurn>, DriverError>> {
        Box::pin(async move {
            let request = &request;
            let read = |service: std::sync::Arc<crate::service::supervisor::CodexService>| async move {
                let connection = service.connection()?;
                self.read_import_turns(&connection, request).await
            };
            match &request.source {
                ConversationSource::Local(_) => Ok(self
                    .registry
                    .read_on_personal_folder(PersonalFolderRead::Config, read)
                    .await?),
                ConversationSource::Account(account) => {
                    Ok(self.registry.read_on_account_home(account, read).await?)
                }
            }
        })
    }
}

impl CodexDriver {
    async fn read_import_turns(
        &self,
        connection: &CodexAppServerConnection,
        request: &ConversationRead,
    ) -> Result<Vec<ImportedTurn>, CodexError> {
        let shells = self.shells.snapshot();
        let mut turns = Vec::new();
        let mut cursor = None;
        let mut cursors = CodexPageCursors::default();
        let binding_id = mint_runtime_binding_id();
        while let Some(page) = read_turns_page(
            connection,
            &request.provider_session_id,
            cursor,
            CODEX_TURNS_PAGE_LIMIT,
            TurnItemsView::Full,
        )
        .await?
        {
            for raw in page.data {
                let source: RecordedTurn = serde_json::from_str(raw.get()).map_err(internal)?;
                let at = source
                    .started_at
                    .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
                    .and_then(WireInstant::from_timestamp);
                let mut turn = ImportedTurn::new(at.clone());
                turn.end =
                    recorded_codex_turn_end(turn.run_id, &source.status, source.error.as_ref());
                let run = CodexRowRun {
                    session_id: request.session_id,
                    agent_id: request.agent_id,
                    run_id: turn.run_id,
                    binding_id: binding_id.clone(),
                };
                for item in source.items {
                    if item_type(&item) == Some(USER_MESSAGE_ITEM_TYPE) {
                        if let Some(inputs) = item.get("content").and_then(Value::as_array) {
                            let words = inputs
                                .iter()
                                .filter_map(|input| input.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n");
                            turn.prompt(MessageText::new(words).map_err(internal)?, at.clone());
                        }
                    } else {
                        let rows = recorded_codex_item(&item, &run, &shells.line_shells)
                            .map_err(CodexError::Driver)?;
                        for row in rows {
                            turn.record(row, None);
                        }
                    }
                }
                turns.push(turn);
            }
            cursor = cursors.next(THREAD_TURNS_LIST_METHOD, page.next_cursor)?;
            if cursor.is_none() {
                break;
            }
        }
        turns.reverse();
        Ok(turns)
    }
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> CodexError {
    CodexError::Driver(DriverError::Internal(Box::new(error)))
}
