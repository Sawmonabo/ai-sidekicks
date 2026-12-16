//! Import the surviving conversation chain, including the tool results recorded as user frames.

use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use jiff::Timestamp;
use serde::Deserialize;
use sidekicks_contracts::run::queue::MessageText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::{
    ConversationListing, ConversationRead, ConversationReader, ConversationSource, ImportedTurn,
    StoredConversation,
};
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;

use super::record::{ClaudeRecordRows, active_chain};
use super::{
    ConversationEntry, conversation_file_of, list_project_folders, read_conversation_lines,
};
use crate::delivery::messages::ClaudeMessageFrame;
use crate::lifecycle::ClaudeDriver;
use crate::run::routes::ClaudeBoundRun;
use crate::spawn::environment::claude_config_folder;

#[derive(Deserialize)]
struct Header {
    cwd: Option<PathBuf>,
    timestamp: Option<String>,
}

impl ConversationReader for ClaudeDriver {
    fn list_conversations(&self) -> BoxFuture<'_, Result<ConversationListing, DriverError>> {
        Box::pin(async {
            let mut listing = ConversationListing::default();
            let Some(home) =
                claude_config_folder(&self.sources.base_environment.snapshot(), PathRules::NATIVE)
            else {
                return Ok(listing);
            };
            for project in list_project_folders(&home).await.map_err(internal)? {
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
                    match read_header(&file).await {
                        Ok(Some((directory, title))) => {
                            listing.conversations.push(StoredConversation {
                                provider_session_id: id.to_owned(),
                                file,
                                directory,
                                title,
                            });
                        }
                        Ok(None) | Err(_) => listing.unreadable.push(file),
                    }
                }
            }
            Ok(listing)
        })
    }

    fn read_conversation(
        &self,
        request: ConversationRead,
    ) -> BoxFuture<'_, Result<Vec<ImportedTurn>, DriverError>> {
        Box::pin(async move {
            let file = match request.source {
                ConversationSource::Local(file) => file,
                ConversationSource::Account(account) => {
                    let environment = self.sources.account_environment(&account).await?;
                    conversation_file_of(&environment, &request.provider_session_id)
                        .await
                        .map_err(internal)?
                        .ok_or_else(|| internal(io::Error::from(io::ErrorKind::NotFound)))?
                }
            };
            let active = active_chain(&file).await?;
            let mut turns = Vec::new();
            let mut rows = None;
            let mut failure = None;
            let opened = tokio::fs::File::open(&file).await.map_err(internal)?;
            read_conversation_lines::<ConversationEntry>(opened, &file, 0, |line| {
                let entry = line.entry;
                if !entry.uuid.as_ref().is_some_and(|id| active.contains(id)) {
                    return ControlFlow::Continue(());
                }
                let result =
                    append_entry(&entry, line.text, request.session_id, &mut turns, &mut rows);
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
        })
    }
}

async fn read_header(file: &Path) -> io::Result<Option<(PathBuf, Option<String>)>> {
    let input = tokio::fs::File::open(file).await?;
    let mut directory = None;
    let mut title = None;
    read_conversation_lines::<ConversationEntry>(input, file, 0, |line| {
        if directory.is_none()
            && let Ok(header) = serde_json::from_str::<Header>(line.text)
        {
            directory = header.cwd.filter(|path| path.is_absolute());
        }
        if let Some(name) = line.entry.custom_title {
            title = Some(name);
        }
        ControlFlow::Continue(())
    })
    .await?;
    Ok(directory.map(|folder| (folder, title)))
}

fn append_entry(
    entry: &ConversationEntry,
    text: &str,
    session_id: sidekicks_contracts::session::id::SessionId,
    turns: &mut Vec<ImportedTurn>,
    mapper: &mut Option<ClaudeRecordRows>,
) -> Result<(), DriverError> {
    let header: Header = serde_json::from_str(text).map_err(internal)?;
    let timestamp = header
        .timestamp
        .and_then(|time| time.parse::<Timestamp>().ok());
    let at = timestamp.and_then(WireInstant::from_timestamp);
    let assistant = match entry.entry_type.as_deref() {
        Some("assistant") => true,
        Some("user") => false,
        Some("attachment") => {
            if let Some(attachment) = &entry.attachment
                && attachment.attachment_type.as_deref() == Some("queued_command")
                && let Some(prompt) = &attachment.prompt
                && let Some(turn) = turns.last_mut()
            {
                turn.prompt(MessageText::new(prompt.clone()).map_err(internal)?, at);
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    let mut frame: ClaudeMessageFrame = serde_json::from_str(text).map_err(internal)?;
    if frame.is_synthetic() || frame.is_meta() {
        return Ok(());
    }
    let prompt = entry.is_person_prompt();
    if prompt || turns.is_empty() {
        let turn = ImportedTurn::new(at.clone());
        *mapper = Some(ClaudeRecordRows::new(
            session_id,
            ClaudeBoundRun {
                run_id: turn.run_id,
                binding_id: mint_runtime_binding_id(),
            },
        ));
        turns.push(turn);
    }
    let turn = turns.last_mut().expect("the turn has been opened");
    if prompt {
        turn.prompt(MessageText::new(frame.prompt_text()).map_err(internal)?, at);
    } else {
        let rows = mapper.as_mut().expect("the turn has a mapper").read(
            &mut frame,
            assistant,
            timestamp.unwrap_or(Timestamp::UNIX_EPOCH),
        )?;
        for (_, row) in rows {
            turn.record(row, at.clone());
        }
    }
    Ok(())
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> DriverError {
    DriverError::Internal(Box::new(error))
}
