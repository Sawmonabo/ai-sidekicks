//! Run the same copy owner on the disk holding the chat. A guest returns both folder identities
//! before Windows authorizes a batch. Only claims and outcomes cross the channel.

use std::collections::HashSet;
use std::io;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::Place;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::managed::service::managed_workspaces_folder;

use super::SessionConversionError;
use super::copy::{ConversionFolders, Recorder, SelectedFolders, Update};

/// A chat conversion on one distribution, or recovery of an unfinished conversion.
#[derive(Serialize, Deserialize)]
pub struct Request {
    folders: ConversionFolders,
}

impl Operation for Request {
    const SERVICE: &'static str = "conversion";
}

#[derive(Serialize, Deserialize)]
struct Resume {
    pending: Option<String>,
    recovery_only: bool,
}

/// A local selection or an open conversation with the owning distribution.
pub(super) struct Conversion {
    pub(super) folders: SelectedFolders,
    guest: Option<WslStream>,
}

impl Conversion {
    /// Identify both folders before attachment. Propagate selection and channel failures.
    pub(super) async fn select(
        spawner: &Spawner,
        place: Option<&Place>,
        paths: ConversionFolders,
    ) -> Result<Self, SessionConversionError> {
        let Some(Place::Wsl(place)) = place else {
            return Ok(Self {
                folders: paths.select().await?,
                guest: None,
            });
        };
        let request = Request {
            folders: paths.clone(),
        };
        let mut stream = wsl::open(spawner, place, &request)
            .await
            .map_err(SessionConversionError::File)?;
        let identities = stream
            .read_reply()
            .await
            .map_err(SessionConversionError::File)?;
        Ok(Self {
            folders: SelectedFolders { paths, identities },
            guest: Some(stream),
        })
    }

    /// Recover, then copy if requested. Fail without acknowledging an uncommitted update.
    pub(super) async fn run(
        self,
        pending: Option<String>,
        dealt_with: Option<HashSet<Vec<u8>>>,
        writer: &DatabaseWriter,
    ) -> Result<(), SessionConversionError> {
        let mut recorder = Recorder::Native(writer);
        let Some(mut stream) = self.guest else {
            return self
                .folders
                .copy_workspace_files(pending, dealt_with, recorder)
                .await;
        };
        let recovery_only = dealt_with.is_none();
        stream
            .reply(&Resume {
                pending,
                recovery_only,
            })
            .await
            .map_err(SessionConversionError::File)?;
        if let Some(keys) = dealt_with {
            for key in keys {
                stream
                    .reply(&Some(key))
                    .await
                    .map_err(SessionConversionError::File)?;
            }
            stream
                .reply(&None::<Vec<u8>>)
                .await
                .map_err(SessionConversionError::File)?;
        }
        while let Some(update) = stream
            .read_reply::<Option<Update>>()
            .await
            .map_err(SessionConversionError::File)?
        {
            if recovery_only && matches!(update, Update::Reserved(_)) {
                return Err(SessionConversionError::File(
                    io::ErrorKind::InvalidData.into(),
                ));
            }
            recorder
                .record(self.folders.paths.session_id, update)
                .await?;
            stream
                .reply(&())
                .await
                .map_err(SessionConversionError::File)?;
        }
        Ok(())
    }
}

/// Copy a managed workspace or settle pending publications. Refuse changed folders or a
/// workspace outside the distribution's own managed root. Propagate copy and channel failures.
pub async fn serve(
    git: &GitRunner,
    arguments: serde_json::Value,
    mut stream: WslStream,
) -> io::Result<()> {
    let Request { folders } = serde_json::from_value(arguments)?;
    let home = wsl::guest_folders(git.spawner())?
        .data
        .parent()
        .ok_or_else(|| io::Error::other("no distribution home"))?;
    let workspaces = resolve_real_path(&managed_workspaces_folder(home)).await?;
    if folders.workspace_root.parent() != Some(&workspaces) || !folders.working_tree.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the conversion's folders changed",
        ));
    }
    let selected = folders.select().await.map_err(io::Error::other)?;
    stream.reply(&selected.identities).await?;
    let Resume {
        pending,
        recovery_only,
    } = stream.read_reply().await?;
    let mut dealt_with = None;
    if !recovery_only {
        let mut keys = HashSet::new();
        while let Some(key) = stream.read_reply::<Option<Vec<u8>>>().await? {
            keys.insert(key);
        }
        dealt_with = Some(keys);
    }
    selected
        .copy_workspace_files(pending, dealt_with, Recorder::Distribution(&mut stream))
        .await
        .map_err(io::Error::other)?;
    stream.reply(&None::<Update>).await
}
