//! The seed original belongs to the artifact store. Its private transcript belongs
//! to the receiving session, never to a restored path or the public manifest.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sidekicks_contracts::artifacts::manifest::{ArtifactType, Extensible};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::hand_over::PLANNING_TRANSCRIPT_FILE_NAME;
use sidekicks_session::checkpoints::copies::COPIES_LOCK;
use sidekicks_session::create::transfer::{
    AdmittedSeed, AttachmentSelection, TranscriptCopy, TransferError, TransferIds,
    read_admitted_seed, write_transfer_file,
};
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_store::data_folder::removal::{RemovalRoot, StoredTree};
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::history::HISTORY_BYTES;
use tokio_util::sync::CancellationToken;

use super::{
    Attachment, ContentHash, PayloadStore, changed, check_cancel, hash, staged, too_large,
};
use crate::manifest_write::MEDIA_TYPE_MEMBER;
use crate::payload_store::copy_checked;
use crate::plans::service::PLAN_MEDIA_TYPE;
use crate::plans::text::SeedManifest;

type Hold = KeyReadHold<'static, SessionId>;

pub(super) struct Selected {
    pub(super) receipt: AdmittedSeed,
    file: File,
    folder: StoredTree,
    _hold: Hold,
}

/// Only the daemon's original hand-off publication has this precise shape.
pub(super) fn planning_session(row: &Attachment) -> Option<SessionId> {
    let manifest = &row.manifest;
    let fields = manifest.metadata.as_map();
    let source = fields.get("sourceSessionId")?.0.as_str()?;
    let planning = SessionId::new(source).ok()?;
    if manifest.artifact_type != Extensible::Known(ArtifactType::Summary)
        || manifest.created_by.is_some()
        || manifest.run_id.is_some()
        || row.media_type != PLAN_MEDIA_TYPE
        || fields.len() != 2
        || fields
            .get(MEDIA_TYPE_MEMBER)
            .and_then(|value| value.0.as_str())
            != Some(PLAN_MEDIA_TYPE)
        || row.workspace_path.is_some()
        || row.preview_of.is_some()
        || row.size.is_some()
        || row.version != 1
        || !manifest.rest.is_empty()
        || planning == manifest.session_id
        || source != planning.text().as_str()
    {
        return None;
    }
    Some(planning)
}

// A hand-off can end after publication but before its first send. Only the
// original birth used the fresh session's own id for its creation key.
pub(super) fn withdrawn(
    reader: &Connection,
    row: &Attachment,
    files: &AttachmentSelection,
) -> Result<bool, TransferError> {
    let Some(plan) = row.plan else {
        return Ok(false);
    };
    let manifest = &row.manifest;
    if files.required.contains(&manifest.id)
        || !files.published.contains(&manifest.id)
        || planning_session(row).is_none()
    {
        return Ok(false);
    }
    Ok(reader
        .prepare(
            "SELECT 1 FROM session_create_requests WHERE session_id=?1
            AND client_idempotency_key=session_id
            AND NOT EXISTS (SELECT 1 FROM session_hand_offs WHERE session_id=?1)
            AND NOT EXISTS (SELECT 1 FROM session_admitted_seeds WHERE session_id=?1)
            AND NOT EXISTS (SELECT 1 FROM queue_items WHERE session_id=?1
                AND (json_extract(payload,'$.planMessage.seedArtifactId')=?2
                    OR json_extract(payload,'$.planMessage.planId')=?3))
            AND NOT EXISTS (SELECT 1 FROM plans WHERE session_id=?1 AND (artifact_id=?2 OR id=?3))",
        )?
        .exists([
            manifest.session_id.to_string(),
            manifest.id.to_string(),
            plan.to_string(),
        ])?)
}

fn hold(session: SessionId) -> Result<Hold, TransferError> {
    COPIES_LOCK
        .try_read(session)
        .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock).into())
}

pub(super) fn transcript_hash(seed: &AdmittedSeed) -> Result<ContentHash, TransferError> {
    ContentHash::from_stored(format!("sha256:{}", seed.digest.as_str())).map_err(|_| changed())
}

// Only the original receiver can consult a live hand-off. Later owners have
// an immutable receipt tied to the remapped queue item instead.
enum Admission {
    Original(SeedManifest, QueueItemId, [u8; 32]),
    Retained(AdmittedSeed),
}

impl Admission {
    fn read(
        reader: &Connection,
        session: SessionId,
        allow_archived: bool,
    ) -> Result<Option<Self>, TransferError> {
        if let Some(seed) = read_admitted_seed(reader, session)? {
            return Ok(Some(Self::Retained(seed)));
        }
        let Some((manifest, queued)) =
            SeedManifest::read_for_history(reader, session, allow_archived)?
        else {
            // Historical attempts can also survive withdrawal.
            return Ok(None);
        };
        if !queued {
            return Err(changed());
        }
        let Some((item, words)) = manifest
            .queued_markdown(reader, session)
            .map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        Ok(Some(Self::Original(
            manifest,
            item,
            AdmittedSeed::prompt_digest(&words),
        )))
    }

    fn item(&self) -> QueueItemId {
        match self {
            Self::Original(_, item, _) => *item,
            Self::Retained(seed) => seed.item,
        }
    }

    fn receipt(self, size: SafeInt<0>, digest: Sha256Hex) -> Result<AdmittedSeed, TransferError> {
        match self {
            Self::Original(manifest, item, prompt_digest) => Ok(AdmittedSeed {
                artifact: manifest.artifact,
                plan: manifest.plan,
                source: manifest.source,
                item,
                provider: manifest.provider,
                title: manifest.title,
                prompt_digest,
                size,
                digest,
            }),
            Self::Retained(seed) if seed.size == size && seed.digest == digest => Ok(seed),
            Self::Retained(_) => Err(changed()),
        }
    }
}

impl PayloadStore {
    /// Select only the effective attempt. A local fork may end at an earlier retry.
    pub(super) fn select_seed(
        &self,
        reader: &Connection,
        session: SessionId,
        files: &AttachmentSelection,
        rows: &[Attachment],
        prefix: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<Selected>, TransferError> {
        if files.seeds.is_empty() {
            return Ok(None);
        }
        let Some(admission) = Admission::read(reader, session, prefix)? else {
            return Ok(None);
        };
        if prefix && !files.contains_seed_item(admission.item()) {
            return Ok(None);
        }
        let hold = hold(session)?;
        let folder = self
            .data
            .select(&session_storage_folder(self.data.path(), &session))?;
        let held = folder.held()?;
        let name = Path::new(PLANNING_TRANSCRIPT_FILE_NAME);
        let (file, facts) = held
            .open_isolated_file(folder.path(), name)?
            .ok_or_else(changed)?;
        held.verify_private_file(folder.path(), &file)?;
        let size = SafeInt::new(facts.size).ok_or_else(too_large)?;
        let (file, digest) =
            ContentHash::scan(file, facts.size, &mut io::sink(), || cancel.is_cancelled())?;
        if held
            .open_isolated_file(folder.path(), name)?
            .is_none_or(|(_, now)| now != facts)
        {
            return Err(changed());
        }
        folder.verify()?;
        let receipt = admission.receipt(
            size,
            Sha256Hex::new(base16ct::lower::encode_string(&digest)).expect("a SHA-256 digest"),
        )?;
        check_plan(&receipt, files, rows, cancel, |hash, size| {
            self.open(hash, Some(size))
        })?;
        Ok(Some(Selected {
            receipt,
            file,
            folder,
            _hold: hold,
        }))
    }
}

pub(super) fn check_plan(
    seed: &AdmittedSeed,
    files: &AttachmentSelection,
    rows: &[Attachment],
    cancel: &CancellationToken,
    open: impl FnOnce(&ContentHash, u64) -> io::Result<File>,
) -> Result<(), TransferError> {
    let row = rows
        .iter()
        .find(|row| row.manifest.id == seed.artifact)
        .ok_or_else(changed)?;
    let size = row.manifest.size.get();
    if size > HISTORY_BYTES as u64 {
        return Err(too_large());
    }
    let hash = hash(row)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size as usize)
        .map_err(|_| too_large())?;
    copy_checked(open(&hash, size)?, &hash, size, &mut bytes, || {
        cancel.is_cancelled()
    })?;
    let original = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
    seed.check(files, original)
}

impl Selected {
    pub(super) fn capture(
        &self,
        root: &StoredTree,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, TransferError> {
        let hash = transcript_hash(&self.receipt)?;
        write_transfer_file(root, hash.hex(), |output| {
            copy_checked(&self.file, &hash, self.receipt.size.get(), output, || {
                cancel.is_cancelled()
            })?;
            self.folder.verify()?;
            Ok(())
        })?;
        Ok(root.path().join(hash.hex()))
    }

    pub(super) fn inherit(
        self,
        data: &RemovalRoot,
        ids: &mut TransferIds,
        statements: &mut Vec<WriteStatement>,
    ) -> Result<TranscriptCopy, TransferError> {
        statements.push(self.receipt.statement(ids));
        let hash = transcript_hash(&self.receipt)?;
        let size = self.receipt.size.get();
        let source = ids.source;
        let original = sidekicks_platforms::file_facts_of(&self.file)?;
        // Checkpoint inheritance takes the parent lock again. Do not keep a
        // reader queued ahead of a purge while waiting for that second hold.
        drop((self._hold, self.file));
        Ok(TranscriptCopy::new(
            data,
            self.receipt,
            CancellationToken::new(),
            move |mut output| {
                let _hold = hold(source).map_err(io::Error::other)?;
                let held = self.folder.held()?;
                let (file, facts) = held
                    .open_isolated_file(
                        self.folder.path(),
                        Path::new(PLANNING_TRANSCRIPT_FILE_NAME),
                    )?
                    .ok_or(io::ErrorKind::NotFound)?;
                if facts != original {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                held.verify_private_file(self.folder.path(), &file)?;
                copy_checked(file, &hash, size, &mut output, || false)?;
                self.folder.verify()
            },
        ))
    }
}

impl PayloadStore {
    /// Preflight examines both copies. Activation may only create a missing private file.
    pub(super) fn restore_seed(
        &self,
        reader: &Connection,
        root: &StoredTree,
        ids: &mut TransferIds,
        seed: Option<&AdmittedSeed>,
        activate: bool,
        statements: &mut Vec<WriteStatement>,
        cancel: &CancellationToken,
    ) -> Result<Option<TranscriptCopy>, TransferError> {
        let prior = Admission::read(reader, ids.destination, false)?;
        let Some(seed) = seed else {
            if prior.is_some() {
                return Err(changed());
            }
            return Ok(None);
        };
        let hash = transcript_hash(seed)?;
        let input = hash.verified(staged(root, &hash)?, seed.size.get(), || {
            cancel.is_cancelled()
        })?;
        root.verify()?;
        let retained = matches!(prior, Some(Admission::Retained(_)));
        if let Some(prior) = prior {
            if ids.destination != ids.source
                || prior.receipt(seed.size, seed.digest.clone())? != *seed
            {
                return Err(changed());
            }
        } else if reader
            .prepare("SELECT 1 FROM sessions WHERE id=?")?
            .exists([ids.destination.to_string()])?
        {
            return Err(changed());
        }
        if !retained {
            statements.push(seed.statement(ids));
        }
        if !activate {
            let _hold = hold(ids.destination)?;
            seed.existing_transcript(&self.data, ids.destination, || {
                check_cancel(cancel).map_err(io::Error::other)
            })?;
            return Ok(None);
        }
        let size = seed.size.get();
        let stop = cancel.clone();
        let source = root.clone();
        Ok(Some(TranscriptCopy::new(
            &self.data,
            seed.clone(),
            cancel.clone(),
            move |mut output| {
                copy_checked(input, &hash, size, &mut output, || stop.is_cancelled())?;
                source.verify()
            },
        )))
    }
}
