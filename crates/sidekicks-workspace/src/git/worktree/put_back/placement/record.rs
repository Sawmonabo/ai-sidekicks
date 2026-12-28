//! Recognize a sealed record, an interrupted write or a surviving
//! removal prefix before retiring any payload from a put-back.

use std::io;
use std::path::Path;

use sha2::{Digest as _, Sha256};
use sidekicks_std::missing_entry::MissingEntry as _;

use super::super::record::COMMONDIR_TEXT;
use super::super::unmarked_names::{NameClaims, changed};
use super::{Child, Contents, Payload, Placement};
use crate::git::turn_snapshot::capture_steps::index_lock_path;
use crate::git::worktree::kept_copy::identity::ChildFolderIdentity;
use crate::git::worktree::kept_copy::original::{EntryStamp, compare_entry};
use crate::git::worktree::kept_copy::{KEPT_RECORD_ENTRY, KEPT_REF_STORE_ENTRY};
use crate::git::worktree::reads::{
    RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME, RECORD_LOCK_FILE_NAME,
};
use crate::git::worktree::tree_records::INDEX_FILE_NAME;
use crate::git::worktree::tree_records::links::read_link;

impl Placement {
    fn removing(self, refs: bool, digest: [u8; 32]) -> io::Result<bool> {
        let Some(progress) = self.retiring.filter(|state| state.refs == refs) else {
            return Ok(false);
        };
        if progress.before != digest && progress.after != digest {
            return Err(changed());
        }
        Ok(true)
    }

    /// Verify the original selection or the exact surviving prefix.
    /// An interrupted initial copy may contain only verified saved entries
    /// and this reservation's links and lock.
    pub(in super::super) fn check_record(
        self,
        kept: &Path,
        record: &Path,
        names: &NameClaims,
    ) -> io::Result<Payload> {
        let mut payload =
            Payload::read(record, self.record, Contents::BeforeRemoval(self.temporary))?;
        let removing = self.removing(false, payload.digest)?;
        if let Some(expected) = self.payload {
            if !removing && payload.digest != expected {
                return Err(changed());
            }
            self.links.ok_or_else(changed)?.check(record, !removing)?;
            match (payload.index, self.index) {
                (None, None) => (),
                (None, Some(_)) if removing => (),
                (Some((locked, found)), Some(index)) if self.ready => {
                    if locked || found != index {
                        return Err(changed());
                    }
                }
                (Some((true, found)), Some(index)) if found == index => (),
                (Some((false, found)), Some(index)) if found.published_from(index) => (),
                _ => return Err(changed()),
            }
        } else {
            if !removing {
                names.require_lock(record)?;
            }
            let saved = kept.join(KEPT_RECORD_ENTRY);
            let index_lock = index_lock_path(Path::new(INDEX_FILE_NAME));
            for child in &payload.entries {
                let name = &child.relative;
                if name == &index_lock {
                    if payload.locked_index()? != self.index {
                        return Err(changed());
                    }
                } else if name == Path::new(RECORD_COMMONDIR_FILE_NAME) {
                    if read_link(record, RECORD_COMMONDIR_FILE_NAME)?.1 != COMMONDIR_TEXT {
                        return Err(changed());
                    }
                } else if name == Path::new(RECORD_GITDIR_FILE_NAME) {
                    self.links.ok_or_else(changed)?.check(record, !removing)?;
                } else if name == Path::new(INDEX_FILE_NAME) {
                    return Err(changed());
                } else if !self.writes.published(record, name, child.stamp)? {
                    compare_entry(record, &saved, name)?;
                }
            }
        }
        if self.temporary
            && let Some(stamp) =
                EntryStamp::regular(&record.join(RECORD_LOCK_FILE_NAME)).none_if_missing()?
        {
            names.require_lock(record)?;
            payload.entries.insert(
                0,
                Child {
                    relative: RECORD_LOCK_FILE_NAME.into(),
                    stamp,
                    prefix: Sha256::digest([]).into(),
                    bytes: None,
                },
            );
        }
        Ok(payload)
    }

    /// Refuse a changed separate Git refs store, including a new child.
    pub(in super::super) fn check_refs(self, kept: &Path, path: &Path) -> io::Result<Payload> {
        let expected = self.refs.ok_or_else(changed)?;
        if expected.folder.is_ambiguous() || ChildFolderIdentity::read(path)? != expected {
            return Err(changed());
        }
        let payload = Payload::read(path, expected.folder, Contents::Refs)?;
        if self.retiring.is_some_and(|state| !state.refs) {
            return Err(changed());
        }
        if !self.removing(true, payload.digest)? {
            if let Some(digest) = self.refs_payload {
                if payload.digest != digest {
                    return Err(changed());
                }
            } else {
                let saved = kept.join(KEPT_REF_STORE_ENTRY);
                for child in &payload.entries {
                    compare_entry(path, &saved, &child.relative)?;
                }
            }
        }
        Ok(payload)
    }
}
