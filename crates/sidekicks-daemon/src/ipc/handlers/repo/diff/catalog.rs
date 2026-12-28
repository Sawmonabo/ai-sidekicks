//! Build an immutable file and history selection in bounded batches. An abandoned read
//! stops its SQL worker even when the underlying pool outlives the subscription.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, params};
use sha2::{Digest as _, Sha256};
use sidekicks_artifact::picture_size::picture_name;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::local::pages::{DiffBand, DiffBlock, DiffCatalogFile};
use sidekicks_contracts::git::local::summary::GitDiffSummaryResponse;
use sidekicks_contracts::git::local::{DiffCommit, DiffCommitAgent, DiffFile};
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::{PAGE_MAX_BYTES, count_entries_fitting_one_frame};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{ProjectFileSide, ReviewCheckout, ReviewFileOffer};
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_session::agent_tree::store::read_node;
use sidekicks_session::checkpoints::command_windows::versions::checkout_path;
use sidekicks_session::run::agent::{RunAgentReadError, RunAgentReader};
use sidekicks_session::run::checkout::{RunCheckout, checkout_owner};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::optional_safe_int_column;
use sidekicks_workflow::runs::files::read_step_files;
use sidekicks_workspace::git::diff::Patch;
use sidekicks_workspace::git::diff::branch::{
    History, HistoryEntry, Subjects, is_current, offer_tip,
};
use sidekicks_workspace::git::diff::catalog::{
    BandCatalog, Catalog as Index, CatalogLink, CatalogWriter, FileStream, FileWriter, LayoutIndex,
    SelectedFile,
};
use sidekicks_workspace::git::diff::editor::offer_paths;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::service::run_refs::WorkflowDiff;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::git::worktree::watch::WatchTarget;
use tokio_util::sync::CancellationToken;

use super::gap::GapAuthority;
use super::{Project, Review, ReviewError, label};

/// Selection-owned file facts, layout and history. Dropping it releases all source handles.
pub(super) struct Catalog {
    files: Index<SelectedFile>,
    pub(super) totals: GitDiffSummaryResponse,
    blocks: LayoutIndex,
    layout: BandCatalog,
    commits: Option<Index<HistoryEntry>>,
    subjects: Option<Subjects>,
    editor: Option<ReviewCheckout>,
}

impl Catalog {
    pub(super) fn band_count(&self) -> SafeInt<0> {
        SafeInt::from_usize(self.layout.bands.count())
    }

    pub(super) fn commit_count(&self) -> Option<SafeInt<0>> {
        self.commits
            .as_ref()
            .map(|index| SafeInt::from_usize(index.count()))
    }

    pub(super) async fn files(
        &self,
        start: usize,
        count: usize,
    ) -> Result<Vec<DiffCatalogFile>, ReviewError> {
        let files = self.files.window(start, count).await?;
        if files.is_empty() {
            return Err(ReviewError::Unavailable);
        }
        let spans = self.layout.spans(start, files.len()).await?;
        let mut entries = files
            .into_iter()
            .zip(spans)
            .map(|(entry, span)| DiffCatalogFile {
                picture: offers_picture(&entry.file),
                file: entry.file,
                editor: self.editor.is_some() && entry.offer.is_some(),
                first_band: SafeInt::from_usize(span.start),
                band_count: SafeInt::from_usize(span.len()),
            })
            .collect::<Vec<_>>();
        // The serialized metadata includes span addresses absent on disk.
        entries.truncate(count_entries_fitting_one_frame(
            &entries,
            count,
            PAGE_MAX_BYTES,
            json_utf8_byte_length,
        )?);
        Ok(entries)
    }

    pub(super) async fn picture(&self, file: usize) -> Result<SelectedFile, ReviewError> {
        let selected = self.files.entry(file).await?;
        if !offers_picture(&selected.file) {
            return Err(ReviewError::Unavailable);
        }
        Ok(selected)
    }

    pub(super) async fn editor(
        &self,
        file: usize,
    ) -> Result<(ReviewCheckout, ReviewFileOffer), ReviewError> {
        let checkout = self.editor.as_ref().ok_or(ReviewError::Unavailable)?;
        let offer = self
            .files
            .entry(file)
            .await?
            .offer
            .ok_or(ReviewError::Unavailable)?;
        Ok((checkout.clone(), offer))
    }

    // Unreadable entries are merged with the Git stream. Do not assume lexical ordering.
    pub(super) async fn find(
        &self,
        path: &FilesystemPath,
    ) -> Result<Option<SafeInt<0>>, ReviewError> {
        let mut start = 0;
        while start < self.files.count() {
            let page = self.files.page(start).await?;
            if let Some(found) = page.iter().position(|entry| entry.file.path() == path) {
                return Ok(Some(SafeInt::from_usize(start + found)));
            }
            start += page.len();
        }
        Ok(None)
    }

    pub(super) async fn patch(&self, file: usize) -> Result<Patch, ReviewError> {
        Ok(self.files.patch(file).await?)
    }

    pub(super) async fn bands(&self, start: usize) -> Result<Vec<DiffBand>, ReviewError> {
        Ok(self.layout.bands.page(start).await?)
    }

    pub(super) async fn blocks(
        &self,
        start: usize,
        count: usize,
    ) -> Result<Vec<DiffBlock>, ReviewError> {
        Ok(self.blocks.blocks(start, count).await?)
    }

    pub(super) async fn commits(
        &self,
        start: usize,
    ) -> Result<(Vec<DiffCommit>, Option<SafeInt<1>>), ReviewError> {
        let entries = self
            .commits
            .as_ref()
            .ok_or(ReviewError::Unavailable)?
            .page(start)
            .await?;
        if entries.is_empty() {
            return Err(ReviewError::Unavailable);
        }
        let bytes = entries.last().and_then(HistoryEntry::continuation);
        Ok((
            entries.into_iter().map(|entry| entry.commit).collect(),
            bytes,
        ))
    }

    pub(super) async fn subject(
        &self,
        commit: usize,
        offset: usize,
        length: usize,
    ) -> Result<Vec<u8>, ReviewError> {
        let subjects = self.subjects.as_ref().ok_or(ReviewError::Unavailable)?;
        let entry = self
            .commits
            .as_ref()
            .ok_or(ReviewError::Unavailable)?
            .entry(commit)
            .await?;
        if entry.continuation().is_none() {
            return Err(ReviewError::Unavailable);
        }
        Ok(subjects.read(entry.subject, offset, length).await?)
    }

    async fn finish(
        git: &GitRunner,
        files: FileWriter,
        patches: FileStream,
        editor: Option<ReviewCheckout>,
    ) -> Result<Catalog, ReviewError> {
        let blocks = patches.finish().await?;
        let (files, totals) = files.finish().await?;
        Ok(Catalog {
            layout: blocks.bands(git, files.count()).await?,
            files,
            totals,
            blocks,
            commits: None,
            subjects: None,
            editor,
        })
    }
}

fn offers_picture(file: &DiffFile) -> bool {
    (file.blob(false).is_some() || file.blob(true).is_some())
        && (picture_name(file.path().as_str())
            || matches!(file, DiffFile::Renamed { old_path, .. } if picture_name(old_path.as_str())))
}

impl Review {
    pub(super) async fn project_catalog(
        &self,
        project: &Project<'_>,
        session: SessionId,
        checkout: &ReviewCheckout,
        gaps: &GapAuthority,
        mut patches: FileStream,
        history: Option<History>,
    ) -> Result<(Catalog, Sha256Hex), ReviewError> {
        let mut writer = FileWriter::new(&self.git).await?;
        let mut content = Sha256::new();
        let place = project.place.as_ref();
        let root = &project.root;
        let post_image = history.as_ref().map(|history| &history.post_image);
        // An editor offer must never treat another repository's path as a session file.
        let tip = history
            .as_ref()
            .filter(|_| gaps.linked.is_none())
            .and_then(History::checked_out_tip)
            .cloned();
        loop {
            let mut batch = patches.next_batch().await?;
            if batch.is_empty() {
                break;
            }
            if let Some(tip) = &tip {
                offer_tip(&self.git, place, root, tip, &mut batch).await?;
            } else if post_image.is_none() {
                offer_paths(&self.git, place, root, &mut batch).await?;
            }
            let paths = batch
                .iter()
                .map(|file| checkout_path(place, root, Path::new(&file.path)))
                .collect::<Vec<_>>();
            let turns = self
                .attribution(move |reader, _| {
                    let mut newest = reader.prepare_cached(
                        "SELECT (
                         SELECT checkpoint.turn_number
                           FROM checkpoint_versions v
                           JOIN session_checkpoints checkpoint
                             ON checkpoint.checkpoint_id=v.checkpoint_id
                          WHERE checkpoint.session_id=?1 AND v.path=item.value
                            AND v.move_origin IS NULL
                            AND checkpoint.run_id<>checkpoint.checkpoint_id
                          ORDER BY v.recorded_at DESC, checkpoint.message_sequence DESC LIMIT 1
                     ) AS turn FROM json_each(?2) item ORDER BY item.key",
                    )?;
                    let turns = newest
                        .query_map(
                            params![session.text().as_str(), serde_json::to_string(&paths)?],
                            |row| optional_safe_int_column(row, 0),
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    if turns.len() != paths.len() {
                        return Err(ReviewError::Unavailable);
                    }
                    Ok(turns)
                })
                .await?;
            for (file, turn) in batch.into_iter().zip(turns) {
                // Fold fixed-width digests in catalog order before issuing session-specific grants.
                content.update(file.content_digest(turn)?.as_str().as_bytes());
                let side = file.gap_side(post_image);
                writer
                    .push(file.into_file(turn, None, |path, blob| {
                        side.map(|source| gaps.offer(path, blob, source))
                            .transpose()
                    })?)
                    .await?;
            }
        }
        let mut catalog =
            Catalog::finish(&self.git, writer, patches, Some(checkout.clone())).await?;
        if let Some(mut history) = history {
            let mut commits = CatalogWriter::new(&self.git).await?;
            let lineage = project.lineage_id;
            loop {
                let batch = history.next_batch().await?;
                if batch.is_empty() {
                    break;
                }
                let entries = if gaps.linked.is_none() && batch.iter().any(|(_, run)| run.is_some())
                {
                    self.attribution(move |reader, stop| {
                        attribute_commits(reader, stop, session, lineage, batch)
                    })
                    .await?
                } else {
                    batch.into_iter().map(|(entry, _)| entry).collect()
                };
                for entry in entries {
                    // A zero byte separates commit ids from file hashes and each other.
                    content.update([0]);
                    content.update(entry.commit.commit_id.as_str().as_bytes());
                    let link = if entry.continuation().is_some() {
                        CatalogLink::Continued
                    } else {
                        CatalogLink::Complete
                    };
                    commits.push(&entry, link).await?;
                }
            }
            catalog.commits = Some(commits.finish().await?);
            catalog.subjects = history.subjects();
        }
        if let Some(tip) = tip
            && !is_current(&self.git, place, root, &tip).await?
        {
            catalog.editor = None;
        }
        let digest = Sha256Hex::new(base16ct::lower::encode_string(&content.finalize()))
            .expect("a SHA-256 digest in lowercase hex");
        Ok((catalog, digest))
    }

    pub(super) async fn workflow_catalog(
        &self,
        run: WorkflowRunId,
        checkout: &RunCheckout,
        mut editor: Option<ReviewCheckout>,
        gaps: &GapAuthority,
        side: ProjectFileSide,
        mut compared: WorkflowDiff,
    ) -> Result<Catalog, ReviewError> {
        let mut writer = FileWriter::new(&self.git).await?;
        loop {
            let mut batch = compared.patches.next_batch().await?;
            if batch.is_empty() {
                return Catalog::finish(&self.git, writer, compared.patches, editor).await;
            }
            // Keep the immutable comparison readable even if the live disk
            // disappears partway through. Suppress earlier offers as well.
            if editor.is_some()
                && let Err(error) = offer_paths(
                    &self.git,
                    checkout.place.as_ref(),
                    &checkout.source.checkout_root,
                    &mut batch,
                )
                .await
            {
                tracing::debug!(%run, %error, "Could not check the workflow's live files");
                editor = None;
            }
            let paths = batch
                .iter()
                .map(|file| {
                    sidekicks_workspace::trust_envelope::checkout_path(
                        checkout.place.as_ref(),
                        &checkout.source.checkout_root,
                        Path::new(&file.path),
                    )
                })
                .collect::<Vec<_>>();
            let from = compared.from.clone();
            let through = compared.through.clone();
            let steps = self
                .attribution(move |reader, _| {
                    let mut steps = read_step_files(reader, run, &from, &through, &paths)?;
                    Ok(paths
                        .into_iter()
                        .map(|path| path.and_then(|path| steps.remove(path.as_os_str())))
                        .collect::<Vec<_>>())
                })
                .await?;
            for (file, step) in batch.into_iter().zip(steps) {
                writer
                    .push(file.into_file(None, step, |path, blob| {
                        gaps.offer(path, blob, side.clone()).map(Some)
                    })?)
                    .await?;
            }
        }
    }

    async fn attribution<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection, &CancellationToken) -> Result<T, ReviewError> + Send + 'static,
    ) -> Result<T, ReviewError> {
        let stop = CancellationToken::new();
        let _cancel = stop.clone().drop_guard();
        self.reads
            .read(ReadLength::Long, move |reader| {
                if stop.is_cancelled() {
                    return Err(ReviewError::Unavailable);
                }
                let interrupt = stop.clone();
                reader.progress_handler(1000, Some(move || interrupt.is_cancelled()))?;
                let result = read(reader, &stop);
                reader.progress_handler(0, None::<fn() -> bool>)?;
                result
            })
            .await
    }
}

fn attribute_commits(
    reader: &Connection,
    stop: &CancellationToken,
    session: SessionId,
    lineage: RepoMountId,
    rows: Vec<(HistoryEntry, Option<RunId>)>,
) -> Result<Vec<HistoryEntry>, ReviewError> {
    let mut makers = HashMap::new();
    let mut commits = Vec::with_capacity(rows.len());
    for (mut record, run) in rows {
        if stop.is_cancelled() {
            return Err(ReviewError::Unavailable);
        }
        if let Some(run) = run {
            if let std::collections::hash_map::Entry::Vacant(entry) = makers.entry(run) {
                entry.insert(
                    commit_maker(reader, Some(session), Some(lineage), run)?
                        .map(|maker| maker.agent),
                );
            }
            record.commit.agent = makers.get(&run).cloned().flatten();
        }
        commits.push(record);
    }
    Ok(commits)
}

struct Maker {
    session: SessionId,
    checkout: RunCheckout,
    agent: DiffCommitAgent,
}

/// A history view can span worktrees. A new commit may publish only to its own checkout.
pub(crate) fn commit_session(
    reader: &Connection,
    run: RunId,
    target: &WatchTarget,
) -> Result<Option<(SessionId, CheckoutSource)>, Box<dyn std::error::Error + Send + Sync>> {
    let Some(maker) = commit_maker(reader, None, None, run)? else {
        return Ok(None);
    };
    let checkout = maker.checkout;
    Ok((checkout.repo_mount_id == target.repo_mount_id
        && checkout.place == target.place
        && checkout.source.checkout_root == target.folder)
        .then_some((maker.session, checkout.source)))
}

fn commit_maker(
    reader: &Connection,
    session: Option<SessionId>,
    lineage: Option<RepoMountId>,
    run: RunId,
) -> Result<Option<Maker>, ReviewError> {
    // Trailer text is untrusted. A sibling worktree can share this repository, but
    // a chat or a run admitted on a different lineage cannot name a maker here.
    let Some((checkout_run, Some(checkout))) = checkout_owner(reader, run, None)? else {
        return Ok(None);
    };
    if lineage.is_some_and(|id| checkout.lineage_id != id) {
        return Ok(None);
    }
    let runs = RunStateReader::new(reader);
    let Some(owner) = runs.read_run_parentage(&run)? else {
        return Ok(None);
    };
    if checkout_run != run
        && runs
            .read_run_parentage(&checkout_run)?
            .is_none_or(|parent| parent.session_id != owner.session_id)
    {
        return Ok(None);
    }
    let (agent, helper) = match RunAgentReader::new(reader)
        .read_conversation_binding(&owner.session_id, &run)
    {
        Ok(binding) => binding,
        Err(RunAgentReadError::NoRunAgent { .. } | RunAgentReadError::NoAgentBinding { .. }) => {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    if helper.is_some() != (owner.reached_by == Some(ChildRunProvenance::ProviderSubagent)) {
        return Ok(None);
    }
    let maker = |agent| {
        Some(Maker {
            session: owner.session_id,
            checkout,
            agent,
        })
    };
    if let Some(handle) = helper {
        let Some(node) =
            read_node(reader, &handle)?.filter(|node| node.session_id == owner.session_id)
        else {
            return Ok(None);
        };
        return Ok(maker(DiffCommitAgent::ProviderChild {
            provider_name: node.provider_name,
            name: node.role.and_then(NonEmptyText::new),
            child_handle: (Some(owner.session_id) == session).then_some(handle),
        }));
    }
    let saved = agent.resolved_configuration;
    Ok(maker(DiffCommitAgent::Run {
        agent_id: agent.agent_id,
        name: label(agent.name.into_string())?,
        definition_id: saved
            .as_ref()
            .and_then(|binding| binding.resolved_from_definition_id),
        accent_hue: saved.and_then(|binding| binding.accent_hue),
    }))
}
