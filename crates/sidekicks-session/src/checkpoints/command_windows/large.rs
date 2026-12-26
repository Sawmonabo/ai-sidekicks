//! Register a new volume before the first clone on it. The command still writes its
//! shadows, links and retirement decisions atomically after the take.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    FILE_CHANGE_TIMES_MAY_MISS_WRITES, RegularFileOpen, file_facts_of, open_regular_file,
};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::is_checkout_path;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::wsl::distribution_place;

use super::versions::checkout_path;
use super::{BeforeCapture, OpenWindow, WindowFailure, WindowRecorder};
use crate::checkpoints::after_images::AfterImage;
use crate::checkpoints::copies::{PendingCopy, mark_unnamed_keep_session};
use crate::checkpoints::schema::NotKeptReason;
use crate::checkpoints::shadows::{ShadowComparison, ShadowPlaces, compare_shadow};
use crate::checkpoints::store::CommandWindowId;
use crate::checkpoints::store::shadows::{
    Shadow, ShadowContent, ShadowId, VolumeFolder, insert_current_shadow_statement,
    insert_volume_folder_statement, link_window_shadow_statement, retire_current_shadow_statement,
    volume_folders,
};

/// Which side of a command needs the clone.
#[derive(Serialize, Deserialize)]
pub(super) enum Take {
    /// Reuse an earlier copy only where unchanged timestamps prove no intervening writes.
    Open,
    /// Observe a known large result before the command's closing Git scan.
    Result,
    /// Prepare a newly discovered path for future windows.
    Current,
}

/// The listed paths to take afresh. An opening can reuse an unchanged current shadow.
#[derive(Serialize, Deserialize)]
pub(in crate::checkpoints) struct ShadowUpdate {
    pub(in crate::checkpoints) source: CheckoutSource,
    pub(super) listed: Vec<PathBuf>,
    pub(super) current: HashMap<FilesystemPath, Shadow>,
    pub(super) taken_at: Timestamp,
    pub(super) take: Take,
}

/// A closing clone is provisional until the checkout listing agrees with it.
#[derive(Serialize, Deserialize)]
pub(super) struct ClosingObservation {
    pub(super) image: AfterImage,
    pub(super) result: Option<ShadowId>,
}

/// The retired and fresh shadows belong to the same database write as the command window.
#[derive(Default, Serialize, Deserialize)]
pub(in crate::checkpoints) struct UpdatedShadows {
    retire: Vec<FilesystemPath>,
    taken: Vec<Shadow>,
    pub(super) links: Vec<ShadowId>,
    // The first closing observation also matters if a file shrank or disappeared.
    pub(super) first: HashMap<FilesystemPath, ClosingObservation>,
    pub(super) absent_before: Vec<PathBuf>,
    pub(super) unnamable: usize,
}

impl UpdatedShadows {
    /// Once the opening links are removed, retain only the clones that
    /// can verify a changed file at restore time. The final image and
    /// this window's hold on that clone are written together.
    pub(super) fn keep_results(
        &self,
        window: CommandWindowId,
        images: &mut HashMap<FilesystemPath, AfterImage>,
        statements: &mut Vec<WriteStatement>,
    ) -> bool {
        let fresh: HashMap<_, _> = self
            .taken
            .iter()
            .map(|shadow| (&shadow.path, shadow))
            .collect();
        let mut complete = self.unnamable == 0;
        for (path, image) in images {
            let AfterImage::Large { facts, shadow, .. } = image else {
                continue;
            };
            let Some(saved) = fresh.get(path).filter(|saved| {
                saved.facts == Some(*facts) && matches!(saved.content, ShadowContent::Cloned { .. })
            }) else {
                *image = AfterImage::Unverified;
                complete = false;
                continue;
            };
            *shadow = Some(saved.shadow_id);
            statements.push(link_window_shadow_statement(window, saved.shadow_id));
        }
        complete
    }

    pub(super) fn statements(&self, session: SessionId) -> Vec<WriteStatement> {
        // A failed take can leave its new clone behind even when the row recording
        // that failure commits. Only the host schedules the session's next walk.
        if self.taken.iter().any(|shadow| {
            matches!(
                shadow.content,
                ShadowContent::NotKept {
                    reason: NotKeptReason::Failed
                }
            )
        }) {
            mark_unnamed_keep_session(session);
        }
        self.retire
            .iter()
            .map(|path| retire_current_shadow_statement(session, path))
            .chain(self.taken.iter().map(insert_current_shadow_statement))
            .collect()
    }
}

impl ShadowUpdate {
    /// Takes each path's evidence under its real checkout root.
    pub(in crate::checkpoints) fn take(
        self,
        places: &mut ShadowPlaces,
        mut register: impl FnMut(&VolumeFolder) -> io::Result<bool>,
    ) -> io::Result<UpdatedShadows> {
        let mut shadows = UpdatedShadows::default();
        for relative in self.listed {
            let Some(path) = checkout_path(None, &self.source.checkout_root, &relative)
                .filter(|_| is_checkout_path(&relative))
            else {
                shadows.unnamable += 1;
                continue;
            };
            let opened = open_regular_file(&self.source.checkout_root, &relative);
            if let Some(shadow) = self.current.get(&path) {
                if matches!(self.take, Take::Open)
                    && matches!(shadow.content, ShadowContent::Cloned { .. })
                    && !FILE_CHANGE_TIMES_MAY_MISS_WRITES
                    && let Ok(RegularFileOpen::Opened(file)) = &opened
                    && compare_shadow(shadow, file_facts_of(file).ok())
                        == ShadowComparison::Unchanged
                {
                    shadows.links.push(shadow.shadow_id);
                    continue;
                }
                shadows.retire.push(path.clone());
            }
            if matches!(self.take, Take::Result) {
                let image = match &opened {
                    Ok(entry) => AfterImage::observed(entry),
                    Err(error) => {
                        tracing::warn!(
                            error = error as &(dyn Error + 'static),
                            "could not open a command result"
                        );
                        Ok(AfterImage::Unverified)
                    }
                }
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "could not read a command result"
                    );
                    AfterImage::Unverified
                });
                let large = matches!(image, AfterImage::Large { .. });
                shadows.first.insert(
                    path.clone(),
                    ClosingObservation {
                        image,
                        result: None,
                    },
                );
                if !large {
                    continue;
                }
            }
            let first = shadows.first.get_mut(&path);
            let mut disconnected = None;
            let taken = places.take_shadow(
                &self.source.checkout_root,
                &relative,
                opened,
                path,
                self.taken_at,
                &mut |folder| match register(folder) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(io::Error::other("the volume registration was refused")),
                    Err(error) => {
                        disconnected = Some(error);
                        Err(io::ErrorKind::BrokenPipe.into())
                    }
                },
            );
            if let Some(error) = disconnected {
                return Err(error);
            }
            match taken {
                None => {
                    if let Some(first) = first {
                        first.image = AfterImage::Unverified;
                    } else {
                        shadows.absent_before.push(relative);
                    }
                }
                Some(shadow) => {
                    if let Some(first) = first {
                        first.result = Some(shadow.shadow_id);
                        if !matches!(&first.image, AfterImage::Large { facts, .. }
                            if Some(*facts) == shadow.facts)
                        {
                            first.image = AfterImage::Unverified;
                        }
                    }
                    shadows.links.push(shadow.shadow_id);
                    shadows.taken.push(shadow);
                }
            }
        }
        Ok(shadows)
    }
}

/// A successful reply authorizes the waiting worker to create this session's folder.
/// No command or file operation runs inside the registration transaction.
pub(in crate::checkpoints) async fn register_volume(
    writer: &DatabaseWriter,
    session: SessionId,
    folder: &VolumeFolder,
) -> bool {
    if folder.session_id != session {
        return false;
    }
    if let Err(error) = writer
        .write(vec![insert_volume_folder_statement(folder)])
        .await
    {
        tracing::warn!(%session, error = &error as &(dyn Error + 'static),
            "the session's clone folder could not be recorded");
        return false;
    }
    true
}

impl WindowRecorder {
    /// For known large files the clone itself is the first closing
    /// observation. A later clone could include a same-size editor write,
    /// even with identical file times. Retain the result under the open
    /// window until close exchanges its links or startup recovers it.
    pub(super) async fn capture_large_results(
        &self,
        id: CommandWindowId,
        window: &OpenWindow,
        before: &BeforeCapture,
        taken_at: Timestamp,
    ) -> Result<UpdatedShadows, WindowFailure> {
        if before.shadows.is_empty() {
            return Ok(UpdatedShadows::default());
        }
        let session = window.session_id;
        let copies = PendingCopy::start(session).await;
        let hold = self.shadow_lock.acquire(session).await;
        let result = self
            .update_shadows(
                &hold,
                window.checkout.place.as_ref(),
                ShadowUpdate {
                    source: window.checkout.source.clone(),
                    current: self.current_shadows(session).await?,
                    listed: before.shadows.clone(),
                    taken_at,
                    take: Take::Result,
                },
            )
            .await?;
        let mut statements = result.statements(session);
        statements.extend(
            result
                .links
                .iter()
                .map(|shadow| link_window_shadow_statement(id, *shadow)),
        );
        if !statements.is_empty() {
            self.writer.write(statements).await?;
        }
        drop(hold);
        copies.finish();
        Ok(result)
    }

    pub(super) async fn shadow_folders(
        &self,
        hold: &KeyHold<'_, SessionId>,
    ) -> Result<Vec<VolumeFolder>, WindowFailure> {
        let session = *hold.key();
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, WindowFailure>(volume_folders(reader, session)?)
            })
            .await
    }

    pub(super) async fn update_shadows(
        &self,
        hold: &KeyHold<'_, SessionId>,
        place: Option<&Place>,
        update: ShadowUpdate,
    ) -> Result<UpdatedShadows, WindowFailure> {
        let session = *hold.key();
        let writer = Arc::clone(&self.writer);
        if let Some(distribution) = distribution_place(place) {
            let folders = self.shadow_folders(hold).await?;
            return crate::checkpoints::distribution::take(
                self.packing.git(),
                distribution,
                session,
                writer,
                folders,
                update,
            )
            .await
            .map_err(WindowFailure::ShadowPlaces);
        }
        let places = self.shadow_places(hold).await?;
        let data = self.data_folder.clone();
        let source = update.source.clone();
        source
            .read_checked(self.packing.git(), async {
                self.packing
                    .folder_work()
                    .run_blocking(move || {
                        // Cached places can reuse or retire a shadow without opening a clone.
                        let mut places = lock(&places);
                        data.verify()?;
                        let rows = update.take(&mut places, |folder| {
                            Ok(tokio::runtime::Handle::current()
                                .block_on(register_volume(&writer, session, folder)))
                        })?;
                        data.verify()?;
                        Ok(rows)
                    })
                    .await?
            })
            .await
            .map_err(WindowFailure::ShadowPlaces)
    }
}

/// After the delete commits, a clone no longer named by any row can be removed.
pub(in crate::checkpoints) fn reclaim(places: &ShadowPlaces, unused: &[Shadow]) -> io::Result<()> {
    let mut failure = None;
    for shadow in unused {
        if let Err(error) = places.remove_shadow_clone(shadow) {
            tracing::warn!(
                shadow_id = shadow.shadow_id.text().as_str(),
                error = &error as &(dyn Error + 'static),
                "an unused shadow's clone could not be removed"
            );
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}
