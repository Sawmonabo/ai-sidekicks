//! The file and its receipt become visible together. No path read from a receipt
//! selects a file: the payload is always the isolated sibling named "data".

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Weak;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::preview::page::PreviewPageId;
use sidekicks_contracts::preview::screencast::{PreviewInputMessageId, PreviewSavePart};
use sidekicks_contracts::preview::staging::{PREVIEW_FILE_PART_MAX_BYTES, PreviewFileName};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::{HeldFolder, PathRules, create_missing_private_folders};

use super::delivery::Save;
use super::{Area, check_id, clean_name};
use crate::cdp::Result;
use crate::pages::Refusal;
use crate::screencast::{DeviceInput, Watching};

const RECEIPT: &str = "receipt.json";
const DATA: &str = "data";
const PREFIX: &str = "held-";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub(super) session: Option<SessionId>,
    pub(super) page: PreviewPageId,
    pub(super) peer: PeerId,
    pub(super) channel_key: [u8; 32],
    pub(super) message_id: Option<PreviewInputMessageId>,
    pub(super) name: PreviewFileName,
    pub(super) folder: Option<FilesystemPath>,
    pub(super) size: SafeInt<0>,
    pub(super) order: u64,
}

pub(super) enum Source {
    Download {
        id: String,
        name: String,
    },
    Picker {
        path: PathBuf,
        relative: Option<PathBuf>,
    },
}

/// Build a complete immutable snapshot on the blocking pool.
pub(super) fn stage(area: &Area, device: &DeviceInput, source: Source, order: u64) -> Result<Save> {
    let scratch = area.scratch()?;
    let target = scratch.path.join(DATA);
    let (name, message_id, folder, handle, size) = match source {
        Source::Download { id, name } => {
            check_id(&id)?;
            let incoming = area.staging.folder();
            let folder = HeldFolder::open_stored(incoming, incoming)?;
            let (_file, facts) = folder
                .open_isolated_file(incoming, id.as_ref())?
                .ok_or(Refusal::FilePath)?;
            scratch.room(0)?;
            fs::rename(incoming.join(id), &target)?;
            let held = HeldFolder::open_stored(incoming, &scratch.path)?;
            let (_, current) = held
                .open_isolated_file(&scratch.path, DATA.as_ref())?
                .ok_or(Refusal::FilePath)?;
            if facts.identity != current.identity || current.size != facts.size {
                return Err(Refusal::FilePath.into());
            }
            (
                name,
                Some(device.message_id.clone()),
                None,
                None,
                facts.size,
            )
        }
        Source::Picker { path, relative } => {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or(Refusal::FilePath)?;
            let folder = relative
                .map(|path| FilesystemPath::new(PathRules::NATIVE.posix_form(&path)))
                .transpose()?;
            let size = scratch.copy(&area.folder(), &path, &target, None)?;
            (clean_name(name), None, folder, Some(path), size)
        }
    };
    if !leaf(&name)
        || folder
            .as_ref()
            .is_some_and(|value| !crate::choosers::relative(value.as_str()))
    {
        return Err(Refusal::FilePath.into());
    }
    let receipt = Receipt {
        session: area.session,
        page: area.page.clone(),
        peer: device.viewer.peer.clone(),
        channel_key: device.viewer.channel_key,
        message_id,
        name: PreviewFileName::new(name).ok_or(Refusal::FilePath)?,
        folder,
        size: SafeInt::new(size).ok_or(Refusal::FilePath)?,
        order,
    };
    let mut path = scratch.path.clone();
    if let Some(id) = area.session {
        let root = area.staging.folder().parent().ok_or(Refusal::FilePath)?;
        let parent = root.join(format!("{PREFIX}{}", id.text().as_str()));
        create_missing_private_folders(&parent)?;
        let held = HeldFolder::open_stored(root, &parent)?;
        let mut record = File::create_new(path.join(RECEIPT))?;
        record.write_all(&serde_json::to_vec(&receipt)?)?;
        record.sync_all()?;
        drop(record);
        held.require_named_entry(&parent)?;
        let destination = parent.join(path.file_name().ok_or(Refusal::FilePath)?);
        fs::rename(&path, &destination)?;
        path = destination;
    }
    scratch.keep();
    Ok(Save {
        path,
        receipt,
        handle,
        original: device.watching.clone(),
        transfer: None,
    })
}

/// Restore prior committed receipts before accepting new downloads.
pub(super) fn restore(root: &Path) -> Result<VecDeque<Save>> {
    let mut saved = VecDeque::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(session) = name
            .to_str()
            .and_then(|s| s.strip_prefix(PREFIX))
            .and_then(|id| SessionId::new(id).ok())
        else {
            continue;
        };
        for child in fs::read_dir(entry.path())? {
            let child = child?;
            if !child.file_type()?.is_dir()
                || child
                    .file_name()
                    .to_str()
                    .is_none_or(|s| check_id(s).is_err())
            {
                continue;
            }
            match read_record(root, child.path(), session) {
                Ok(Some(save)) => saved.push_back(save),
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    error = error.as_ref(),
                    "Couldn't reopen a held Preview save"
                ),
            }
        }
    }
    saved
        .make_contiguous()
        .sort_by_key(|save| save.receipt.order);
    Ok(saved)
}

fn leaf(name: &str) -> bool {
    !name.contains('/') && crate::choosers::relative(name)
}

fn read_record(root: &Path, path: PathBuf, id: SessionId) -> Result<Option<Save>> {
    let held = HeldFolder::open_stored(root, &path)?;
    let Some((record, _)) = held.open_isolated_file(&path, RECEIPT.as_ref())? else {
        return Ok(None);
    };
    let receipt: Receipt = serde_json::from_reader(record.take(256 * 1024))?;
    if receipt.session != Some(id)
        || !leaf(receipt.name.as_str())
        || receipt
            .folder
            .as_ref()
            .is_some_and(|folder| !crate::choosers::relative(folder.as_str()))
    {
        return Err(Refusal::FilePath.into());
    }
    let (_, facts) = held
        .open_isolated_file(&path, DATA.as_ref())?
        .ok_or(Refusal::FilePath)?;
    if facts.size != receipt.size.get() {
        return Err(Refusal::FilePath.into());
    }
    Ok(Some(Save {
        path,
        receipt,
        handle: None,
        original: Weak::<Watching>::new(),
        transfer: None,
    }))
}

pub(super) fn part(root: &Path, path: &Path, size: u64, offset: u64) -> Result<PreviewSavePart> {
    let held = HeldFolder::open_stored(root, path)?;
    let (mut file, facts) = held
        .open_isolated_file(path, DATA.as_ref())?
        .ok_or(Refusal::FilePath)?;
    if facts.size != size || offset >= size {
        return Err(Refusal::FilePath.into());
    }
    let amount = usize::try_from((size - offset).min(PREVIEW_FILE_PART_MAX_BYTES as u64))?;
    let mut bytes = vec![0; amount];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut bytes)?;
    PreviewSavePart::new(bytes.into()).ok_or_else(|| Refusal::FilePath.into())
}

pub(super) fn remove(root: &Path, path: &Path) -> std::io::Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    HeldFolder::open_stored(root, path)?.remove_tree(path, None)?;
    if let Some(parent) = path.parent().filter(|parent| parent.parent() == Some(root))
        && let Err(error) = HeldFolder::open_stored(root, parent)?.remove_empty(parent)
        && !matches!(
            error.kind(),
            std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound
        )
    {
        tracing::debug!(
            error = &error as &dyn std::error::Error,
            "Couldn't release an empty Preview save folder"
        );
    }
    Ok(())
}
