//! The state a write left behind. Undo compares it to the checkout before replacing or
//! removing each file, so a later editor's work survives even when the name stayed the same.

use std::collections::HashMap;
use std::error::Error;
use std::fs::File;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_platforms::{
    FileFacts, RegularFileOpen, file_facts_of, file_mode_of, open_regular_file,
};
use sidekicks_std::file::checked_file_digest;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::capture::LARGE_FILE_BYTES;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::wsl::distribution_place;

use super::schema::CheckpointVersionLeg;
use super::store::CommandWindowId;
use super::store::shadows::ShadowId;

/// Small files are checked by contents and mode. Large files keep the same bounded
/// evidence as the shadows used for their before-images.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum AfterImage {
    Gone,
    Regular {
        digest: String,
        mode: u32,
    },
    Large {
        facts: FileFacts,
        mode: u32,
        shadow: Option<ShadowId>,
    },
    Unverified,
}

impl AfterImage {
    /// A confirmation for one path and version never covers another path or checkpoint.
    pub(super) fn comparison(&self, point: &SnapshotId, path: &FilesystemPath) -> Sha256Hex {
        let bytes = serde_json::to_vec(&(point, path, self)).expect("a file image is JSON");
        Sha256Hex::new(base16ct::lower::encode_string(&Sha256::digest(bytes)))
            .expect("a SHA-256 in lower-case hex matches its pattern")
    }

    /// Reads through the checked handle, rejecting changes during the read itself.
    pub(super) fn of(file: &File) -> io::Result<Self> {
        let facts = file_facts_of(file)?;
        let mode = file_mode_of(file)?;
        if facts.size > LARGE_FILE_BYTES {
            return Ok(Self::Large {
                facts,
                mode,
                shadow: None,
            });
        }
        Ok(match checked_file_digest(file, facts, mode)? {
            Some(digest) => Self::Regular { digest, mode },
            None => Self::Unverified,
        })
    }
}

/// An absent file is a result. An inaccessible file never authorizes a restore.
pub(super) fn read_path(root: &Path, path: &FilesystemPath) -> AfterImage {
    try_read_path(root, path).unwrap_or_else(|error| {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "could not check a file after writing it"
        );
        AfterImage::Unverified
    })
}

fn try_read_path(root: &Path, path: &FilesystemPath) -> io::Result<AfterImage> {
    let Ok(relative) = Path::new(path.as_str()).strip_prefix(root) else {
        return Ok(AfterImage::Unverified);
    };
    match open_regular_file(root, relative)? {
        RegularFileOpen::Gone => Ok(AfterImage::Gone),
        RegularFileOpen::Opened(file) => AfterImage::of(&file),
        RegularFileOpen::Link | RegularFileOpen::SpecialFile => Ok(AfterImage::Unverified),
    }
}

/// Takes one reading per path in the same place as the checkout.
pub(super) fn read_images(
    root: &Path,
    paths: impl IntoIterator<Item = FilesystemPath>,
) -> HashMap<FilesystemPath, AfterImage> {
    paths
        .into_iter()
        .map(|path| {
            let image = read_path(root, &path);
            (path, image)
        })
        .collect()
}

/// Read the edit batch on the machine that can verify its original checkout.
pub(super) async fn checked_images(
    git: &GitRunner,
    source: CheckoutSource,
    paths: Vec<FilesystemPath>,
) -> io::Result<HashMap<FilesystemPath, AfterImage>> {
    let root = source.execution_root.clone();
    source
        .read_checked(git, async {
            tokio::task::spawn_blocking(move || read_images(&root, paths))
                .await
                .map_err(io::Error::other)
        })
        .await
}

/// Attach a result to its own window or patch, never to an earlier edit of
/// the same name. Undo compares each result to the next write's original.
pub(super) fn record(
    point: &SnapshotId,
    path: &FilesystemPath,
    window: Option<CommandWindowId>,
    image: &AfterImage,
) -> WriteStatement {
    let leg = match window {
        Some(_) => CheckpointVersionLeg::Command,
        None => CheckpointVersionLeg::BringBack,
    };
    let value = serde_json::to_string(image).expect("a file image is JSON");
    WriteStatement {
        sql: "UPDATE checkpoint_versions SET after_image = @image
              WHERE checkpoint_id = @point AND path = @path AND leg = @leg
                AND window_id IS @window AND after_image IS NULL"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@point", point.as_str()),
            text_binding("@path", path.as_str()),
            text_binding("@leg", leg.into()),
            nullable_text_binding(
                "@window",
                window
                    .as_ref()
                    .map(|id| id.text())
                    .as_ref()
                    .map(|text| text.as_str()),
            ),
            text_binding("@image", &value),
        ]),
        expected_row_count: Some(1),
    }
}

/// Captures the files an applied patch left behind. Include the statements in the
/// write that records completion. A failed read never grants permission to overwrite a file.
pub async fn capture_writes(
    git: &GitRunner,
    place: Option<&Place>,
    source: CheckoutSource,
    writes: Vec<(SnapshotId, FilesystemPath)>,
) -> Vec<WriteStatement> {
    if writes.is_empty() {
        return Vec::new();
    }
    let paths: Vec<_> = writes.iter().map(|(_, path)| path.clone()).collect();
    let images = if let Some(distribution) = distribution_place(place) {
        super::distribution::after_images(git, distribution, source, paths).await
    } else {
        checked_images(git, source, paths).await
    }
    .unwrap_or_else(|error| {
        // A failed check after a successful patch must not invite a second application.
        // The unverified rows tell the preview to report each affected path as skipped.
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "could not verify the final files for undo"
        );
        HashMap::new()
    });
    writes
        .iter()
        .map(|(point, path)| {
            record(
                point,
                path,
                None,
                images.get(path).unwrap_or(&AfterImage::Unverified),
            )
        })
        .collect()
}
