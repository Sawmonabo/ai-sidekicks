//! The delivered plan is historical data. Neither its original hand-off key nor a
//! later retry key grants a copied session permission to send it.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::queue::{PlanMessage, PlanMessageKind, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::FileFacts;
use sidekicks_provider::hand_over::PLANNING_TRANSCRIPT_FILE_NAME;
use sidekicks_std::file::checked_file_digest_while;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{closed_word, safe_int_column, text_column};

use super::{AttachmentSelection, TransferError, TransferIds, changed};
use crate::queue_store::plan_message::{PlanPrompt, SeedMarkdown};
use crate::queue_store::{QueueItemBody, QueueItemReader, RecordedQueueItemState};

/// One admitted seed, scoped to its recipient and exact effective queue item.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmittedSeed {
    /// Original plan artifact, rekeyed only for an independent copy.
    pub artifact: ArtifactId,
    /// Plan as named in this recipient's history.
    pub plan: PlanId,
    /// Stable planning session, even after its purge.
    pub source: SessionId,
    /// The admitted attempt, never inferred from copied queue ordering.
    pub item: QueueItemId,
    /// The planning title before any later session rename.
    pub title: String,
    /// The provider that took the prepared message.
    pub provider: ProviderId,
    /// Binds the exact prepared words and the original or crossing variant.
    pub prompt_digest: [u8; 32],
    /// Exact length of the private transcript in bytes.
    pub size: SafeInt<0>,
    /// Content identity independent of the original machine's storage location.
    pub digest: Sha256Hex,
}

pub(super) type Attempts = HashMap<QueueItemId, SeedAttempt>;

pub(super) struct SeedAttempt {
    artifact: ArtifactId,
    prompt: [u8; 32],
    crossing: bool,
}

fn digest(crossing: bool, words: &str) -> [u8; 32] {
    Sha256::new()
        .chain_update([u8::from(crossing)])
        .chain_update(words.as_bytes())
        .finalize()
        .into()
}

impl AdmittedSeed {
    /// Hash the private Markdown with its variant. The receiving path is never part of it.
    pub fn prompt_digest(markdown: &SeedMarkdown) -> [u8; 32] {
        match markdown {
            SeedMarkdown::Original(words) => digest(false, words.as_str()),
            SeedMarkdown::Crossing(words) => digest(true, words.as_str()),
        }
    }

    /// Reject a receipt for another plan, another prompt or an attempt outside the selection.
    pub fn check(&self, files: &AttachmentSelection, original: &str) -> Result<(), TransferError> {
        let attempt = files.attempts.get(&self.item).ok_or_else(changed)?;
        if files.seeds.len() != 1
            || files.seeds.get(&self.artifact) != Some(&(self.plan, self.source))
            || attempt.artifact != self.artifact
            || attempt.prompt != self.prompt_digest
            || (!attempt.crossing && digest(false, original.trim_end()) != attempt.prompt)
            || self.title.contains('\0')
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Store only the remapped identities and the immutable receipt with the birth.
    pub fn statement(&self, ids: &mut TransferIds) -> WriteStatement {
        WriteStatement {
            sql: "INSERT INTO session_admitted_seeds
                  (session_id,artifact_id,plan_id,planning_session_id,queue_item_id,title,
                   provider_name,prompt_digest,transcript_size,transcript_digest)
                  VALUES (?,?,?,?,?,?,?,?,?,?)"
                .into(),
            bindings: StatementBindings::Positional(vec![
                ids.destination.to_string().into(),
                ids.map(&self.artifact).into(),
                ids.map(&self.plan).into(),
                self.source.to_string().into(),
                ids.map(&self.item).into(),
                self.title.clone().into(),
                self.provider.as_str().to_owned().into(),
                self.prompt_digest.to_vec().into(),
                i64::from(self.size).into(),
                self.digest.as_str().to_owned().into(),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// Read only the recorded lead attempt and verify the original prepared prompt.
    /// A different item with the same plan id is never a substitute.
    pub fn markdown(
        &self,
        reader: &Connection,
        session: SessionId,
    ) -> rusqlite::Result<SeedMarkdown> {
        let item = QueueItemReader::new(reader)
            .get(&self.item)?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        if let QueueItemBody::PlanMessage {
            plan_message,
            text: PlanPrompt::Seed { markdown },
            ..
        } = item.body
            && item.session_id == session
            && item.state == RecordedQueueItemState::Admitted
            && item.child_handle.is_none()
            && plan_message.kind == PlanMessageKind::Seed
            && plan_message.plan_id == self.plan
            && plan_message.seed_artifact_id == Some(self.artifact)
            && plan_message.source_session_id == Some(self.source)
            && Self::prompt_digest(&markdown) == self.prompt_digest
        {
            return Ok(markdown);
        }
        Err(rusqlite::Error::InvalidQuery)
    }

    /// Verify the receiving session's local private file before resolving a provider path.
    /// Blocks on disk and rejects missing, redirected, shared or changed files.
    pub fn transcript(&self, root: &RemovalRoot, session: SessionId) -> io::Result<PathBuf> {
        self.existing_transcript(root, session, || Ok(()))?
            .ok_or(io::ErrorKind::NotFound)?;
        Ok(session_storage_folder(root.path(), &session).join(PLANNING_TRANSCRIPT_FILE_NAME))
    }

    /// Only absence permits publication. Never replace a changed receiving copy.
    pub fn existing_transcript(
        &self,
        root: &RemovalRoot,
        session: SessionId,
        check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<Option<FileFacts>> {
        let folder = root.select(&session_storage_folder(root.path(), &session))?;
        if !folder.is_present() {
            return Ok(None);
        }
        let held = folder.held()?;
        let name = Path::new(PLANNING_TRANSCRIPT_FILE_NAME);
        let Some((file, facts)) = held.open_isolated_file(folder.path(), name)? else {
            return Ok(None);
        };
        held.verify_private_file(folder.path(), &file)?;
        if facts.size != self.size.get()
            || checked_file_digest_while(
                &file,
                facts,
                sidekicks_platforms::file_mode_of(&file)?,
                check,
            )?
            .as_deref()
                != Some(self.digest.as_str())
            || held
                .open_isolated_file(folder.path(), name)?
                .is_none_or(|(_, now)| now != facts)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        folder.verify()?;
        Ok(Some(facts))
    }
}

/// Read a transferred or forked seed, failing if its own admitted queue item changed.
/// A pending or withdrawn hand-off supplies no receipt.
pub fn read_admitted_seed(
    reader: &Connection,
    session: SessionId,
) -> rusqlite::Result<Option<AdmittedSeed>> {
    let seed = reader
        .prepare_cached(
            "SELECT artifact_id,plan_id,planning_session_id,queue_item_id,title,provider_name,
                prompt_digest,transcript_size,transcript_digest
           FROM session_admitted_seeds WHERE session_id=?",
        )?
        .query_row([session.to_string()], |row| {
            Ok(AdmittedSeed {
                artifact: text_column(row, 0, |text| ArtifactId::new(&text))?,
                plan: text_column(row, 1, |text| PlanId::new(&text))?,
                source: text_column(row, 2, |text| SessionId::new(&text))?,
                item: text_column(row, 3, |text| QueueItemId::new(&text))?,
                title: row.get(4)?,
                provider: text_column(row, 5, closed_word)?,
                prompt_digest: row.get(6)?,
                size: safe_int_column(row, 7)?,
                digest: text_column(row, 8, closed_word)?,
            })
        })
        .optional()?;
    if let Some(seed) = &seed {
        seed.markdown(reader, session)?;
    }
    Ok(seed)
}

impl AttachmentSelection {
    /// Did this prefix reach the admitted attempt, including a retry?
    pub fn contains_seed_item(&self, item: QueueItemId) -> bool {
        self.attempts.contains_key(&item)
    }

    pub(in crate::create) fn include_seed(
        &mut self,
        item: QueueItemId,
        sent: Option<&PlanMessage>,
        body: &QueueItemBody,
        is_child: bool,
    ) -> Result<(), TransferError> {
        let Some(plan) = sent.filter(|plan| plan.kind == PlanMessageKind::Seed) else {
            return if body.is_hand_off_seed() {
                Err(changed())
            } else {
                Ok(())
            };
        };
        let QueueItemBody::PlanMessage {
            plan_message,
            text: PlanPrompt::Seed { markdown },
            ..
        } = body
        else {
            return Err(changed());
        };
        let artifact = plan.seed_artifact_id.ok_or_else(changed)?;
        let source = plan.source_session_id.ok_or_else(changed)?;
        let attempt = SeedAttempt {
            artifact,
            prompt: AdmittedSeed::prompt_digest(markdown),
            crossing: matches!(markdown, SeedMarkdown::Crossing(_)),
        };
        if is_child
            || plan != plan_message
            || self
                .seeds
                .insert(artifact, (plan.plan_id, source))
                .is_some_and(|prior| prior != (plan.plan_id, source))
            || self.attempts.insert(item, attempt).is_some()
        {
            return Err(changed());
        }
        Ok(())
    }
}
