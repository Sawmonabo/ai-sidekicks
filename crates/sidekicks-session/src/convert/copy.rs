//! Copy a chat in bounded batches. The writer records the exact temporary files before the
//! first byte is copied, and commits the outcomes together with retirement of their claims.
//! After interruption the same owner settles the batch before choosing any new files.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::types::Value;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::session::convert::SessionConvertSkipReason;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, entry_identity, os_text_stable_bytes, real_path,
};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::database::schema::session_directory::ConvertedFileOutcome;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::is_checkout_path;

use super::SessionConversionError;
use super::staging::{Preparation, PreparedCopy, Stage};

// Each copy pins the source file, temporary file and destination directory until settlement.
const BATCH_SIZE: usize = 32;

const RECORD_FILE_SQL: &str = "INSERT INTO session_convert_files
  (session_id, path_key, path, outcome) VALUES (@session_id, @path_key, @path, @outcome)";

const RESERVE_SQL: &str = "UPDATE session_convert_requests SET pending_copies = @copies
  WHERE session_id = @session_id AND pending_copies IS NULL";

const SETTLE_SQL: &str = "UPDATE session_convert_requests SET pending_copies = NULL
  WHERE session_id = @session_id";

/// The resolved paths on the machine that owns the chat.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ConversionFolders {
    pub(super) session_id: SessionId,
    pub(super) workspace_root: PathBuf,
    pub(super) working_tree: PathBuf,
}

/// The two directory generations a retry must still name.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct FolderIdentities {
    pub(super) workspace: DirectoryIdentity,
    pub(super) project: DirectoryIdentity,
}

/// Both directories and their original identities.
#[derive(Clone)]
pub(super) struct SelectedFolders {
    pub(super) paths: ConversionFolders,
    pub(super) identities: FolderIdentities,
}

/// A path and the result the skipped-file list reads back.
#[derive(Serialize, Deserialize)]
pub(super) struct Outcome {
    key: Vec<u8>,
    shown: String,
    skipped: Option<SessionConvertSkipReason>,
}

/// The pending names are serialized on the owning disk. Windows never interprets the
/// distribution's native file names, including names with non-Unicode bytes.
#[derive(Serialize, Deserialize)]
pub(super) enum Update {
    Reserved(String),
    Settled(Vec<Outcome>),
}

/// Commit locally or send the same update to the daemon hosting the database.
pub(super) enum Recorder<'a> {
    Native(&'a DatabaseWriter),
    Distribution(&'a mut sidekicks_platforms::wsl::WslStream),
}

impl ConversionFolders {
    /// Read the folder identities on their own disk. Refuse an unresolved or displaced name.
    pub(super) async fn select(self) -> Result<SelectedFolders, SessionConversionError> {
        on_blocking_thread(move || {
            let identities = FolderIdentities {
                workspace: DirectoryIdentity::read(&self.workspace_root)?,
                project: DirectoryIdentity::read(&self.working_tree)?,
            };
            let selected = SelectedFolders {
                paths: self,
                identities,
            };
            selected.verify()?;
            Ok(selected)
        })
        .await
    }
}

impl SelectedFolders {
    /// Require both canonical paths and the original directories at those paths.
    pub(super) fn verify(&self) -> io::Result<()> {
        for (path, expected) in [
            (&self.paths.workspace_root, self.identities.workspace),
            (&self.paths.working_tree, self.identities.project),
        ] {
            if real_path(path)? != *path || DirectoryIdentity::read(path)? != expected {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(())
    }

    /// Settle any interrupted batch and optionally continue the copy. Stop on a failed
    /// claim, publication or durable write, keeping unresolved claims for recovery.
    pub(super) async fn copy_workspace_files(
        &self,
        pending: Option<String>,
        dealt_with: Option<HashSet<Vec<u8>>>,
        mut writer: Recorder<'_>,
    ) -> Result<(), SessionConversionError> {
        let session = self.paths.session_id;
        let mut recovered = HashSet::new();
        if let Some(pending) = pending {
            let outcomes = self.recover(pending).await?;
            recovered.extend(outcomes.iter().map(|outcome| outcome.key.clone()));
            writer.record(session, Update::Settled(outcomes)).await?;
        }
        let Some(dealt_with) = dealt_with else {
            return Ok(());
        };
        let folders = self.clone();
        let entries = on_blocking_thread(move || {
            let mut entries = folders.list_workspace_entries()?;
            entries.retain(|(_, key)| !dealt_with.contains(key) && !recovered.contains(key));
            Ok(entries)
        })
        .await?;

        for batch in entries.chunks(BATCH_SIZE) {
            let paths = batch.to_owned();
            let folders = self.clone();
            let (copies, pending, mut outcomes) = on_blocking_thread(move || {
                let mut copies = Vec::new();
                let mut outcomes = Vec::new();
                for (path, key) in paths {
                    match PreparedCopy::prepare(&folders, &path)? {
                        Preparation::Copy(copy) => copies.push(copy),
                        Preparation::Skip(reason) => {
                            outcomes.push(Outcome::new(&path, key, Some(reason)))
                        }
                        Preparation::Gone => {}
                    }
                }
                let pending = if copies.is_empty() {
                    None
                } else {
                    let stages: Vec<_> = copies.iter().map(|copy| &copy.stage).collect();
                    Some(serde_json::to_string(&stages)?)
                };
                Ok((copies, pending, outcomes))
            })
            .await?;
            if let Some(pending) = pending {
                if let Err(error) = writer
                    .record(session, Update::Reserved(pending.clone()))
                    .await
                {
                    // No copy has started. Retire the held empty reservations on
                    // the blocking pool, even when the guest lost the acknowledgement.
                    on_blocking_thread(move || {
                        drop(copies);
                        Ok(())
                    })
                    .await?;
                    return Err(error);
                }
                let folders = self.clone();
                let published = on_blocking_thread(move || {
                    for copy in copies {
                        let relative = copy.stage.relative();
                        let skipped = copy.publish(&folders)?;
                        outcomes.push(Outcome::new(&relative, record_key(&relative), skipped));
                    }
                    Ok(outcomes)
                })
                .await;
                outcomes = match published {
                    Ok(outcomes) => outcomes,
                    Err(error) => {
                        // A later file failed. Count the files already published, and leave
                        // the pending claim in place if cleanup itself could not finish.
                        let landed = self.recover(pending).await?;
                        writer.record(session, Update::Settled(landed)).await?;
                        return Err(error);
                    }
                };
            }
            writer.record(session, Update::Settled(outcomes)).await?;
        }
        let folders = self.clone();
        on_blocking_thread(move || folders.verify()).await
    }

    async fn recover(&self, pending: String) -> Result<Vec<Outcome>, SessionConversionError> {
        let folders = self.clone();
        on_blocking_thread(move || {
            let stages: Vec<Stage> = serde_json::from_str(&pending)?;
            let mut landed = Vec::new();
            for stage in stages {
                if stage.settle(&folders)? {
                    let relative = stage.relative();
                    landed.push(Outcome::new(&relative, record_key(&relative), None));
                }
            }
            Ok(landed)
        })
        .await
    }

    // Read through the directory selected without links. Leave the managed repository
    // metadata and a nested destination out of the walk.
    fn list_workspace_entries(&self) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
        let root = &self.paths.workspace_root;
        let mut entries = Vec::new();
        let mut folders = vec![PathBuf::new()];
        while let Some(folder) = folders.pop() {
            let path = root.join(&folder);
            let Some(held) = HeldFolder::open_stored(root, &path).none_if_missing()? else {
                continue;
            };
            held.require_named_entry(&path)?;
            for name in held.entry_names()? {
                let relative = folder.join(name?);
                if !is_checkout_path(&relative) {
                    continue;
                }
                let Some(entry) = entry_identity(&root.join(&relative)).none_if_missing()? else {
                    continue;
                };
                if entry.is_folder {
                    if entry.identity != self.identities.project.identity {
                        folders.push(relative);
                    }
                } else {
                    let key = record_key(&relative);
                    entries.push((relative, key));
                }
            }
        }
        entries.sort_by(|left, right| left.1.cmp(&right.1));
        Ok(entries)
    }
}

impl Outcome {
    fn new(relative: &Path, key: Vec<u8>, skipped: Option<SessionConvertSkipReason>) -> Self {
        let shown = relative
            .iter()
            .map(OsStr::to_string_lossy)
            .collect::<Vec<_>>()
            .join("/");
        Self {
            key,
            shown,
            skipped,
        }
    }

    fn into_statement(self, session_id: SessionId) -> WriteStatement {
        let outcome: &'static str = match self.skipped {
            Some(reason) => reason.into(),
            None => ConvertedFileOutcome::Copied.into(),
        };
        WriteStatement {
            sql: RECORD_FILE_SQL.into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@session_id", session_id.text().as_str()),
                (Cow::Borrowed("@path_key"), Value::Blob(self.key)),
                text_binding("@path", &self.shown),
                text_binding("@outcome", outcome),
            ]),
            expected_row_count: Some(1),
        }
    }
}

// Use the native bytes for each component, with a stable slash even on Windows.
fn record_key(relative: &Path) -> Vec<u8> {
    let mut key = Vec::new();
    for name in relative.iter() {
        if !key.is_empty() {
            key.extend_from_slice(&os_text_stable_bytes(OsStr::new("/")));
        }
        key.extend_from_slice(&os_text_stable_bytes(name));
    }
    key
}

impl Recorder<'_> {
    /// Apply one batch transaction or fail without acknowledging it to the guest.
    pub(super) async fn record(
        &mut self,
        session_id: SessionId,
        update: Update,
    ) -> Result<(), SessionConversionError> {
        let writer = match self {
            Self::Native(writer) => writer,
            Self::Distribution(stream) => {
                stream
                    .reply(&Some(update))
                    .await
                    .map_err(SessionConversionError::File)?;
                return stream
                    .read_reply::<()>()
                    .await
                    .map_err(SessionConversionError::File);
            }
        };
        let mut statements = Vec::new();
        let mut bindings = vec![text_binding("@session_id", session_id.text().as_str())];
        let sql = match update {
            Update::Reserved(copies) => {
                bindings.push(text_binding("@copies", &copies));
                RESERVE_SQL
            }
            Update::Settled(outcomes) => {
                statements.extend(
                    outcomes
                        .into_iter()
                        .map(|item| item.into_statement(session_id)),
                );
                SETTLE_SQL
            }
        };
        statements.push(WriteStatement {
            sql: sql.into(),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        });
        writer.write(statements).await?;
        Ok(())
    }
}

async fn on_blocking_thread<Output: Send + 'static>(
    work: impl FnOnce() -> io::Result<Output> + Send + 'static,
) -> Result<Output, SessionConversionError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)
        .and_then(std::convert::identity)
        .map_err(SessionConversionError::File)
}
