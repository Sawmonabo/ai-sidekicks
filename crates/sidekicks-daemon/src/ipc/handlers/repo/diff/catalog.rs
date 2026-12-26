//! Build an immutable file and history selection in bounded batches. An abandoned read
//! stops its SQL worker even when the underlying pool outlives the subscription.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension as _, params};
use sidekicks_contracts::git::local::pages::{DiffBand, DiffBlock};
use sidekicks_contracts::git::local::{DiffCommit, DiffCommitAgent, DiffFile};
use sidekicks_contracts::repo::git_reads::ProjectFileSide;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_session::checkpoints::command_windows::versions::checkout_path;
use sidekicks_session::run::agent::{RunAgentReadError, RunAgentReader};
use sidekicks_session::run::checkout::RunCheckout;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{optional_safe_int_column, text_column};
use sidekicks_workflow::runs::files::read_step_files;
use sidekicks_workspace::git::diff::Patch;
use sidekicks_workspace::git::diff::branch::{
    History, HistoryEntry, Subjects, is_current, offer_tip,
};
use sidekicks_workspace::git::diff::catalog::{
    Catalog as Index, CatalogLink, CatalogWriter, FileStream, LayoutIndex,
};
use sidekicks_workspace::git::diff::editor::offer_paths;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::service::run_refs::WorkflowDiff;
use tokio_util::sync::CancellationToken;

use super::gap::GapAuthority;
use super::{Project, Review, ReviewError, label};

/// Selection-owned file facts, layout and history. Dropping it releases all source handles.
pub(super) struct Catalog {
    files: Index<DiffFile>,
    blocks: LayoutIndex,
    bands: Index<DiffBand>,
    commits: Option<Index<HistoryEntry>>,
    subjects: Option<Subjects>,
    moved: bool,
}

impl Catalog {
    pub(super) fn file_count(&self) -> SafeInt<0> {
        SafeInt::from_usize(self.files.count())
    }

    pub(super) fn commit_count(&self) -> Option<SafeInt<0>> {
        self.commits
            .as_ref()
            .map(|index| SafeInt::from_usize(index.count()))
    }

    pub(super) async fn files(&self, start: usize) -> Result<Vec<DiffFile>, ReviewError> {
        let mut files = self.files.page(start).await?;
        if files.is_empty() {
            return Err(ReviewError::Unavailable);
        }
        if self.moved {
            for file in &mut files {
                match file {
                    DiffFile::Added { open_file, .. }
                    | DiffFile::Deleted { open_file, .. }
                    | DiffFile::Modified { open_file, .. }
                    | DiffFile::Renamed { open_file, .. } => *open_file = None,
                }
            }
        }
        Ok(files)
    }

    pub(super) async fn patch(&self, file: usize) -> Result<Patch, ReviewError> {
        Ok(self.files.patch(file).await?)
    }

    pub(super) async fn bands(&self, start: usize) -> Result<Vec<DiffBand>, ReviewError> {
        Ok(self.bands.page(start).await?)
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
    async fn push(
        files: &mut CatalogWriter<DiffFile>,
        (file, patch): (DiffFile, Option<Patch>),
    ) -> Result<(), ReviewError> {
        files
            .push(
                &file,
                patch
                    .as_ref()
                    .map_or(CatalogLink::Complete, CatalogLink::Patch),
            )
            .await?;
        Ok(())
    }

    async fn finish(
        git: &GitRunner,
        files: CatalogWriter<DiffFile>,
        patches: FileStream,
    ) -> Result<Catalog, ReviewError> {
        let blocks = patches.finish().await?;
        Ok(Catalog {
            files: files.finish().await?,
            bands: blocks.bands(git).await?,
            blocks,
            commits: None,
            subjects: None,
            moved: false,
        })
    }
}

impl Review {
    pub(super) async fn project_catalog(
        &self,
        project: &Project<'_>,
        session: SessionId,
        gaps: &GapAuthority,
        mut patches: FileStream,
        history: Option<History>,
    ) -> Result<Catalog, ReviewError> {
        let mut writer = CatalogWriter::new(&self.git).await?;
        let place = project.place.as_ref();
        let root = &project.root;
        let post_image = history.as_ref().map(|history| &history.post_image);
        let tip = history.as_ref().and_then(History::checked_out_tip).cloned();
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
                let side = file.gap_side(post_image);
                Catalog::push(
                    &mut writer,
                    file.into_file(turn, None, |path, blob| {
                        side.map(|source| gaps.offer(path, blob, source))
                            .transpose()
                    })?,
                )
                .await?;
            }
        }
        let mut catalog = Catalog::finish(&self.git, writer, patches).await?;
        if let Some(mut history) = history {
            let mut commits = CatalogWriter::new(&self.git).await?;
            loop {
                let batch = history.next_batch().await?;
                if batch.is_empty() {
                    break;
                }
                let entries = if batch.iter().any(|(_, run)| run.is_some()) {
                    self.attribution(move |reader, stop| attribute_commits(reader, stop, batch))
                        .await?
                } else {
                    batch.into_iter().map(|(entry, _)| entry).collect()
                };
                for entry in entries {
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
        if let Some(tip) = tip {
            catalog.moved = !is_current(&self.git, place, root, &tip).await?;
        }
        Ok(catalog)
    }

    pub(super) async fn workflow_catalog(
        &self,
        run: WorkflowRunId,
        checkout: &RunCheckout,
        gaps: &GapAuthority,
        side: ProjectFileSide,
        mut compared: WorkflowDiff,
    ) -> Result<Catalog, ReviewError> {
        let mut writer = CatalogWriter::new(&self.git).await?;
        loop {
            let batch = compared.patches.next_batch().await?;
            if batch.is_empty() {
                return Catalog::finish(&self.git, writer, compared.patches).await;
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
                Catalog::push(
                    &mut writer,
                    file.into_file(None, step, |path, blob| {
                        gaps.offer(path, blob, side.clone()).map(Some)
                    })?,
                )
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
    rows: Vec<(HistoryEntry, Option<RunId>)>,
) -> Result<Vec<HistoryEntry>, ReviewError> {
    let mut names = HashMap::new();
    let mut session = reader.prepare_cached("SELECT session_id FROM runs WHERE run_id=?")?;
    let agents = RunAgentReader::new(reader);
    let mut commits = Vec::with_capacity(rows.len());
    for (mut record, run) in rows {
        if stop.is_cancelled() {
            return Err(ReviewError::Unavailable);
        }
        if let Some(run) = run {
            if let std::collections::hash_map::Entry::Vacant(entry) = names.entry(run) {
                let owner = session
                    .query_row([run.text().as_str()], |row| {
                        text_column(row, 0, |text| SessionId::new(&text))
                    })
                    .optional()?;
                let agent = if let Some(owner) = owner {
                    match agents.read_agent_binding(&owner, &run) {
                        Ok(agent) => Some(DiffCommitAgent {
                            agent_id: agent.agent_id,
                            name: label(agent.name.as_str().to_owned())?,
                        }),
                        Err(
                            RunAgentReadError::NoRunAgent { .. }
                            | RunAgentReadError::NoAgentBinding { .. },
                        ) => None,
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    None
                };
                entry.insert(agent);
            }
            record.commit.agent = names.get(&run).cloned().flatten();
        }
        commits.push(record);
    }
    Ok(commits)
}
