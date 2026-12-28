//! Read, publish and recover a definition on its owning disk. A changed selection
//! returns none. Only a journaled publication may replace an existing source.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::AgentDefinitionId;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_platforms::{
    ConditionalWrite, EntryIdentity, HeldFolder, file_facts_of, open_file_identity,
};
use sidekicks_std::file::atomic_write::write_failure;
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::missing_entry::is_missing_entry;

use super::recovery::{Backup, Evidence, Receipt, Staged, access, backup_path, private_copy};
use crate::definition::file::NEW_AGENT_FILE_MODE;

/// One definition on its owning disk, under the registry's selected root.
#[derive(Serialize, Deserialize)]
pub(crate) struct Read(
    pub(in crate::definition) PathBuf,
    pub(in crate::definition) PathBuf,
    pub(in crate::definition) PathBuf,
);

/// A selected source retains its revision even if its bytes are not UTF-8.
pub(crate) struct Source {
    /// Fingerprint of the selected entry, parent, access and exact bytes.
    pub(crate) revision: String,
    /// Decoded contents, absent only when the bytes are invalid UTF-8.
    pub(crate) text: Option<String>,
}

impl Read {
    /// Return no source for a changed selection and propagate disk failures.
    pub(crate) async fn run(self) -> io::Result<Option<Source>> {
        tokio::task::spawn_blocking(move || {
            let Self(base, folder, path) = self;
            let Ok(relative) = path.strip_prefix(&folder) else {
                return Ok(None);
            };
            let Some((parent, file)) = select(&base, &path)? else {
                return Ok(None);
            };
            // Require the spelling the open entry actually has below its root,
            // including the leaf. A short name or a different case is not a new source.
            if !sidekicks_platforms::read_descriptor_path(file.file())?.ends_with(relative) {
                return Ok(None);
            }
            Ok(Some(Source {
                revision: fingerprint(&parent, &file)?,
                text: String::from_utf8(file.bytes).ok(),
            }))
        })
        .await?
    }
}

pub(super) fn read_selected(parent: &HeldFolder, path: &Path) -> io::Result<Option<FileSnapshot>> {
    FileSnapshot::read_isolated(parent, path, MAX_MESSAGE_BYTES)
}

fn select(base: &Path, path: &Path) -> io::Result<Option<(HeldFolder, FileSnapshot)>> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let result = HeldFolder::open_stored(base, folder)
        .and_then(|parent| Ok(read_selected(&parent, path)?.map(|file| (parent, file))));
    match result {
        Err(error) if is_missing_entry(&error) || error.kind() == io::ErrorKind::InvalidData => {
            Ok(None)
        }
        other => other,
    }
}

/// The checked edit control frame. A publication always requires a binary body.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum Edit {
    /// Create a file or replace the exact revision selected by the editor.
    Publish {
        /// Root that must still contain the selected folder.
        base: PathBuf,
        /// Destination on the disk that owns the file.
        path: PathBuf,
        /// Source bytes sent separately from the control frame.
        #[serde(skip)]
        text: String,
        /// Required revision for replacement, absent for creation.
        expected: Option<String>,
        /// Journal id used to identify the private backup.
        id: String,
    },
    /// Remove only the selected file after recording its revision and definition id.
    Remove(PathBuf, PathBuf, String, AgentDefinitionId),
    /// Settle a journaled operation according to the host database commit.
    Recover(PathBuf, PathBuf, String, Evidence, bool),
}

impl Edit {
    /// Apply the selected change, returning no receipt if selection or approval fails
    /// before publication. Propagate disk and recovery failures for reconciliation.
    pub(crate) fn apply(
        self,
        mut ready: impl FnMut(Option<Evidence>) -> bool,
    ) -> io::Result<Option<Receipt>> {
        match self {
            Self::Publish {
                base,
                path,
                text,
                expected,
                id,
            } => {
                let (parent, previous) = if let Some(expected) = expected {
                    let Some((parent, file)) = select(&base, &path)? else {
                        return Ok(None);
                    };
                    if fingerprint(&parent, &file)? != expected {
                        return Ok(None);
                    }
                    (parent, Some(file))
                } else {
                    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
                    let Some(parent) = create_parent(&base, folder, || ready(None))? else {
                        return Ok(None);
                    };
                    (parent, None)
                };
                publish(&base, &path, &parent, &text, previous.as_ref(), &id, ready)
                    .map(|result| result.map(Receipt::Published))
            }
            Self::Remove(base, path, revision, definition_id) => {
                let Some((parent, file)) = select(&base, &path)? else {
                    return Ok(None);
                };
                if fingerprint(&parent, &file)? != revision {
                    return Ok(None);
                }
                let evidence = Evidence::Delete {
                    parent: parent.identity()?,
                    revision,
                    definition_id,
                };
                let removed =
                    remove_selected(&base, &path, &parent, &file, || ready(Some(evidence)))?;
                Ok(removed.then_some(Receipt::Removed))
            }
            Self::Recover(base, path, id, evidence, committed) => evidence
                .settle(&base, &path, &id, committed, || ready(None))
                .map(Some),
        }
    }
}

pub(super) fn still_selected(
    base: &Path,
    path: &Path,
    parent: &HeldFolder,
    selected: &FileSnapshot,
) -> io::Result<bool> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let checked = HeldFolder::open_stored(base, folder)?;
    Ok(checked.identity()? == parent.identity()? && selected.matches_isolated(parent, path)?)
}

pub(super) fn remove_selected(
    base: &Path,
    path: &Path,
    parent: &HeldFolder,
    selected: &FileSnapshot,
    ready: impl FnOnce() -> bool,
) -> io::Result<bool> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let removed = parent.remove_regular_file_while(folder, name, selected.file(), || {
        Ok(ready() && still_selected(base, path, parent, selected)?)
    })?;
    if removed {
        parent.flush(folder)?;
    }
    Ok(removed)
}

pub(super) fn fingerprint(parent: &HeldFolder, selected: &FileSnapshot) -> io::Result<String> {
    let facts = file_facts_of(selected.file())?;
    let mut hash = blake3::Hasher::new();
    let access = parent.replacement_access(selected.file())?;
    serde_json::to_writer(&mut hash, &(parent.identity()?, facts, access))?;
    hash.update(&selected.bytes);
    Ok(hash.finalize().to_hex().to_string())
}

fn publish(
    base: &Path,
    path: &Path,
    parent: &HeldFolder,
    text: &str,
    previous: Option<&FileSnapshot>,
    id: &str,
    mut ready: impl FnMut(Option<Evidence>) -> bool,
) -> io::Result<Option<String>> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let original_access = previous.map(|file| access(parent, file)).transpose()?;
    let current = || match previous {
        Some(file) => Ok(still_selected(base, path, parent, file)?
            && Some(access(parent, file)?) == original_access),
        None => Ok(HeldFolder::open_stored(base, folder)?.identity()? == parent.identity()?),
    };
    let publication = previous.map_or(ConditionalWrite::Create(NEW_AGENT_FILE_MODE), |file| {
        ConditionalWrite::ReplacePreservingAccess(file.file())
    });
    let mut checked = Ok(false);
    let parent_id = parent.identity()?;
    let published = sidekicks_platforms::write_file_atomically_while(
        path,
        text.as_bytes(),
        parent,
        publication,
        current,
        |identity| {
            let target = Staged::new(identity, text.as_bytes());
            checked = (|| -> io::Result<bool> {
                if let Some(original) = previous {
                    // Journal both staged identities before either name becomes visible.
                    let backup = backup_path(folder, id, None);
                    if !ready(None) || !current()? {
                        return Ok(false);
                    }
                    let held = parent.create_held_private_child(
                        folder,
                        backup.file_name().ok_or(io::ErrorKind::InvalidInput)?,
                    )?;
                    let copied = (|| -> io::Result<Option<EntryIdentity>> {
                        held.verify_private_run_folder(&backup)?;
                        let folder_id = held.identity()?;
                        let destination = backup.join("original");
                        sidekicks_platforms::write_file_atomically_while(
                            &destination,
                            &original.bytes,
                            &held,
                            ConditionalWrite::CreatePrivateRecord,
                            current,
                            |backup_id| {
                                ready(Some(Evidence::Replace {
                                    parent: parent_id,
                                    backup: Backup {
                                        target,
                                        folder: folder_id,
                                        file: Staged::new(backup_id, &original.bytes),
                                        access: original_access
                                            .clone()
                                            .expect("a selected original"),
                                    },
                                })) && current().unwrap_or(false)
                                    && ready(None)
                                    && held.verify_private_run_folder(&backup).is_ok()
                            },
                        )
                        .map_err(|error| io::Error::other(write_failure(&destination, error)))
                    })();
                    let backup_id = match copied {
                        Ok(Some(backup_id)) => backup_id,
                        other => {
                            // Only remove an empty child. An uncertain publication
                            // must be recovered using its journaled identity.
                            match held.remove_empty(&backup) {
                                Err(error) if error.kind() != io::ErrorKind::DirectoryNotEmpty => {
                                    return Err(error);
                                }
                                _ => {}
                            }
                            other?;
                            return Ok(false);
                        }
                    };
                    held.flush(&backup)?;
                    parent.flush(folder)?;
                    let saved = private_copy(&held, &backup)?.ok_or(io::ErrorKind::NotFound)?;
                    if open_file_identity(saved.file())? != backup_id
                        || saved.bytes != original.bytes
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    return Ok(current()?
                        && ready(None)
                        && held.verify_private_file(&backup, saved.file()).is_ok()
                        && saved.matches_isolated(&held, &backup.join("original"))?
                        && current()?);
                }
                Ok(ready(Some(Evidence::Create {
                    parent: parent_id,
                    target,
                })) && current()?
                    && ready(None)
                    && current()?)
            })();
            matches!(checked, Ok(true))
        },
    )
    .map_err(|error| io::Error::other(write_failure(path, error)))?;
    checked?;
    let Some(identity) = published else {
        return Ok(None);
    };
    parent.flush(folder)?;
    let written = read_selected(parent, path)?.ok_or(io::ErrorKind::NotFound)?;
    if open_file_identity(written.file())? != identity || written.bytes != text.as_bytes() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(fingerprint(parent, &written)?))
}

fn create_parent(
    base: &Path,
    folder: &Path,
    mut ready: impl FnMut() -> bool,
) -> io::Result<Option<HeldFolder>> {
    let mut current = base.to_owned();
    let mut held = HeldFolder::open_stored(base, base)?;
    for component in folder
        .strip_prefix(base)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
        .components()
    {
        let child = current.join(component);
        held = match HeldFolder::open_stored(base, &child) {
            Ok(existing) => existing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !ready() {
                    return Ok(None);
                }
                let created = held.create_held_private_child(&current, component.as_os_str())?;
                held.flush(&current)?;
                created
            }
            Err(error) => return Err(error),
        };
        current = child;
    }
    Ok(Some(held))
}
