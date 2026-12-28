//! A single-use acknowledgement binds the checkout observed before a file tool ran
//! to that tool's own version. A later edit can never inherit the acknowledgement.

use std::error::Error;
use std::path::{Component, Path};
use std::sync::Arc;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_provider::port::edit_checkpoint::{ConfirmedEdit, EditReceipt, OriginalFile};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_workflow::engine::files::CommandWrites;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::folder_work::CaptureHold;
use sidekicks_workspace::trust_envelope::is_contained_at;
use sidekicks_workspace::wsl::distribution_place;

use super::{EditCheckpoints, EditCopyError, Selection};
use crate::checkpoints::after_images::{AfterImage, RecordedImage, read_checkout_images};
use crate::checkpoints::copies::mark_unnamed_keep_session;
use crate::checkpoints::schema::CheckpointVersionContent;
use crate::checkpoints::shadows::recorded_path;
use crate::checkpoints::store::CheckpointVersion;
use crate::run::checkout::RunCheckout;

/// The original registration and, for a copy, the executor's source before release.
pub(super) struct Admission {
    pub(super) checkout: RunCheckout,
    source: Option<AfterImage>,
    pub(super) creation_mode: Option<u32>,
}

impl Admission {
    pub(super) async fn read(
        git: &GitRunner,
        checkout: RunCheckout,
        path: &Path,
        copy_source: Option<&Path>,
    ) -> Result<Self, EditCopyError> {
        let place = checkout.place.as_ref();
        let root = &checkout.source.execution_root;
        let within = |path: &Path| {
            let absolute = if distribution_place(place).is_some() {
                path.to_str().is_some_and(|name| {
                    name.starts_with('/') && !name.split('/').any(|part| part == "..")
                })
            } else {
                path.is_absolute() && !path.components().any(|part| part == Component::ParentDir)
            };
            absolute && is_contained_at(place, path, root)
        };
        if !within(path) {
            return Err(EditCopyError::Outside);
        }
        let original = copy_source.filter(|path| within(path));
        let source = if let Some(path) = original {
            let path = recorded_path(path)?;
            read_checkout_images(git, &checkout, vec![path.clone()])
                .await?
                .remove(&path)
        } else {
            None
        };
        Ok(Self {
            checkout,
            source,
            creation_mode: None,
        })
    }

    async fn confirm(
        &self,
        git: &GitRunner,
        path: &FilesystemPath,
        before: AfterImage,
        outcome: ConfirmedEdit,
    ) -> Option<AfterImage> {
        match outcome {
            ConfirmedEdit::Staged | ConfirmedEdit::Missing => return None,
            ConfirmedEdit::Written {
                original: Some(original),
                ..
            } => {
                let agrees = match (original, &before) {
                    (OriginalFile::Absent, AfterImage::Gone) => true,
                    (OriginalFile::Present(bytes), AfterImage::Regular { digest, .. }) => {
                        digest == &base16ct::lower::encode_string(&bytes)
                    }
                    _ => false,
                };
                if !agrees {
                    return None;
                }
            }
            ConfirmedEdit::Written { original: None, .. }
            | ConfirmedEdit::Copied
            | ConfirmedEdit::Removed => {}
        }
        let image = read_checkout_images(git, &self.checkout, vec![path.clone()])
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    error = error as &(dyn Error + 'static),
                    "could not verify the edited file"
                );
            })
            .ok()?
            .remove(path)?;
        // Never adopt an unrelated change just because the provider says it succeeded.
        let agrees = match (outcome, &image) {
            (
                ConfirmedEdit::Written { digest: bytes, .. },
                AfterImage::Regular { digest, mode },
            ) => {
                let valid_mode = match before {
                    AfterImage::Regular { mode: original, .. } => original == *mode,
                    AfterImage::Gone => self.creation_mode == Some(*mode),
                    AfterImage::Large { .. }
                    | AfterImage::RestoredPatch
                    | AfterImage::Unverified => false,
                };
                valid_mode && *digest == base16ct::lower::encode_string(&bytes)
            }
            (ConfirmedEdit::Copied, AfterImage::Regular { .. }) => {
                self.source.as_ref() == Some(&image)
            }
            (ConfirmedEdit::Removed, AfterImage::Gone) => true,
            _ => false,
        };
        agrees.then_some(image)
    }
}

/// Only this version's own result may confirm the copy or withdraw a non-write.
pub(super) fn for_version(
    service: &EditCheckpoints,
    selected: &Selection,
    sequence: i64,
    version: CheckpointVersion,
    admission: Option<Admission>,
    workflow_edit: Option<CommandWrites>,
) -> EditReceipt {
    let session_id = selected.request.session_id;
    let point = selected.point.clone();
    let before = match &version.content {
        CheckpointVersionContent::Copy { hash, mode, .. } => Some(AfterImage::Regular {
            digest: hash.as_str().to_owned(),
            mode: *mode,
        }),
        CheckpointVersionContent::Created => Some(AfterImage::Gone),
        CheckpointVersionContent::Shadow { .. } | CheckpointVersionContent::NotKept { .. } => None,
    };
    let git = service.git.clone();
    let writer = Arc::clone(&service.writer);
    let reads = Arc::clone(&service.reads);
    let data = service.data_folder.clone();
    Box::new(move |outcome| {
        Box::pin(async move {
            // Start the retention window at the receipt, independent of Undo's disk checks.
            if let Some(edit) = workflow_edit {
                match outcome {
                    ConfirmedEdit::Staged | ConfirmedEdit::Missing => edit.unrun(),
                    ConfirmedEdit::Written { .. }
                    | ConfirmedEdit::Copied
                    | ConfirmedEdit::Removed => {
                        if let Err(error) = edit.finish_edit().await {
                            tracing::warn!(
                                %session_id,
                                error = &*error as &(dyn Error + 'static),
                                "could not record the edit for workflow review"
                            );
                        }
                    }
                }
            }
            // The tool can finish long after its pre-write admission ended.
            let Ok(_hold) = CaptureHold::session(&reads, data.path(), session_id).await else {
                return;
            };
            let path = version.path;
            let mut bindings = vec![
                text_binding("@point", point.as_str()),
                ("@sequence".into(), sequence.into()),
                text_binding("@path", path.as_str()),
                text_binding("@leg", version.leg.into()),
                nullable_text_binding(
                    "@tool",
                    version.tool_call_id.as_ref().map(ToolCallId::as_str),
                ),
            ];
            // A staged edit and a missing parent at open made no change.
            // The single-use receipt is consumed here, so even if this was
            // the last sequence, its next use cannot inherit an old result.
            let unchanged = matches!(outcome, ConfirmedEdit::Staged)
                || (matches!(outcome, ConfirmedEdit::Missing) && before == Some(AfterImage::Gone));
            let orphan = unchanged && matches!(before, Some(AfterImage::Regular { .. }));
            let operation = if unchanged {
                "DELETE FROM checkpoint_versions"
            } else {
                let Some((held, before)) = admission.zip(before) else {
                    return;
                };
                let Some(image) = held.confirm(&git, &path, before, outcome).await else {
                    return;
                };
                bindings.push(text_binding(
                    "@image",
                    &RecordedImage::text(&held.checkout, &image),
                ));
                "UPDATE checkpoint_versions SET after_image = @image"
            };
            let statement = WriteStatement {
                sql: format!(
                    "{operation}
                    WHERE checkpoint_id = @point AND sequence = @sequence
                      AND path = @path AND leg = @leg AND tool_call_id IS @tool
                      AND window_id IS NULL AND after_image IS NULL"
                )
                .into(),
                bindings: StatementBindings::Named(bindings),
                expected_row_count: Some(1),
            };
            let written = if orphan {
                writer
                    .write_then(
                        vec![statement],
                        Box::new(move |_| {
                            mark_unnamed_keep_session(session_id);
                        }),
                    )
                    .await
            } else {
                writer.write(vec![statement]).await
            };
            if let Err(error) = written {
                tracing::warn!(
                    sequence,
                    error = &error as &(dyn Error + 'static),
                    "could not record a file tool's result"
                );
            }
        })
    })
}
