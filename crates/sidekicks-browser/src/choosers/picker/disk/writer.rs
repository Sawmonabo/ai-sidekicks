//! A headless writer owns a disposable stream until close. Aborting or losing its
//! execution context cannot truncate a previously saved file.

use std::fs::File;
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use sidekicks_contracts::preview::staging::{
    PREVIEW_FILE_PART_MAX_BYTES, PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES,
};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{RegularFileChange, ReplacementMode, volume_free_bytes};
use tokio_util::sync::CancellationToken;

use super::Entry;
use crate::cdp::Result;
use crate::pages::Refusal;

pub(super) struct Writer {
    pub(super) path: PathBuf,
    pub(super) cancel: CancellationToken,
    file: File,
}

impl Writer {
    pub(super) fn begin(entry: &Entry, keep: bool, cancel: CancellationToken) -> Result<Self> {
        let mut original = entry.file()?;
        let name = mint_uuid_v7().to_string();
        let file = entry
            .parent
            .temporary_file(entry.parent()?, Path::new(&name))?;
        let mut writer = Self {
            path: entry.path.clone(),
            cancel,
            file,
        };
        if keep {
            writer.reserve(original.metadata()?.len())?;
            io::copy(&mut original, &mut writer.file)?;
        }
        Ok(writer)
    }

    pub(super) fn write(&mut self, position: u64, data: &str) -> Result<()> {
        let part = STANDARD.decode(data)?;
        if part.len() > PREVIEW_FILE_PART_MAX_BYTES {
            return Err(Refusal::FilePath.into());
        }
        let end = position
            .checked_add(part.len() as u64)
            .ok_or(Refusal::FilePath)?;
        self.reserve(end.saturating_sub(self.file.metadata()?.len()))?;
        self.file.seek(SeekFrom::Start(position))?;
        self.file.write_all(&part)?;
        Ok(())
    }

    pub(super) fn truncate(&self, size: u64) -> Result<()> {
        self.reserve(size.saturating_sub(self.file.metadata()?.len()))?;
        self.file.set_len(size)?;
        Ok(())
    }

    pub(super) fn publish(mut self, entry: &Entry) -> Result<()> {
        let original = entry.file()?;
        let identity = sidekicks_platforms::file_facts_of(&original)?.identity;
        let parent = entry.parent()?;
        let name = entry.name()?;
        self.reserve(self.file.metadata()?.len())?;
        self.file.rewind()?;
        let published = entry.parent.write_regular_file_while(
            parent,
            name,
            ReplacementMode::Create(0o600),
            |output| io::copy(&mut self.file, output).map(|_| ()),
            || {
                if volume_free_bytes(parent)? < PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                if self.cancel.is_cancelled()
                    || !entry
                        .parent
                        .open_isolated_file(parent, name)?
                        .is_some_and(|(_, facts)| facts.identity == identity)
                {
                    return Ok(RegularFileChange::Skip);
                }
                Ok(RegularFileChange::Replace)
            },
        )?;
        if !published {
            return Err(Refusal::FilePath.into());
        }
        Ok(())
    }

    fn reserve(&self, additional: u64) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(Refusal::NoPage.into());
        }
        let folder = self.path.parent().ok_or(Refusal::FilePath)?;
        if volume_free_bytes(folder)?.saturating_sub(additional)
            < PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES
        {
            return Err(io::Error::from(io::ErrorKind::StorageFull).into());
        }
        Ok(())
    }
}
