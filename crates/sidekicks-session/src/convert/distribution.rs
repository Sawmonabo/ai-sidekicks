//! The guest copies in place. Only the record keys, names and outcomes cross the channel.
//! The Windows writer acknowledges each outcome before the guest publishes another file.

use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::session::convert::SessionConvertSkipReason;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::managed::service::managed_workspaces_folder;

use super::SessionConversionError;
use super::copy::{
    ConversionFolders, Recorder, copy_workspace_files, record_file_statement, remove_stopped_copy,
};

/// A chat conversion on one distribution, or recovery of an unfinished conversion.
#[derive(Serialize, Deserialize)]
pub struct Request {
    folders: ConversionFolders,
    is_removal: bool,
}

impl Operation for Request {
    const SERVICE: &'static str = "conversion";
}

#[derive(Serialize, Deserialize)]
enum Update {
    Landed {
        key: Vec<u8>,
        path: String,
        skipped: Option<SessionConvertSkipReason>,
    },
    Done,
}

/// Copies a managed workspace or removes unpublished temporary files after a stop.
pub async fn serve(
    git: &GitRunner,
    arguments: serde_json::Value,
    mut stream: WslStream,
) -> io::Result<()> {
    let Request {
        folders,
        is_removal,
    } = serde_json::from_value(arguments)?;
    let home = wsl::guest_folders(git.spawner())?
        .data
        .parent()
        .ok_or_else(|| io::Error::other("no distribution home"))?;
    let workspaces = resolve_real_path(&managed_workspaces_folder(home)).await?;
    if folders.workspace_root.parent() != Some(&workspaces)
        || !folders.working_tree.is_absolute()
        || resolve_real_path(&folders.workspace_root).await? != folders.workspace_root
        || resolve_real_path(&folders.working_tree).await? != folders.working_tree
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the conversion's folders changed",
        ));
    }
    let mut dealt_with = HashSet::new();
    while let Some(key) = stream.read_reply::<Option<Vec<u8>>>().await? {
        dealt_with.insert(key);
    }
    if is_removal {
        remove_stopped_copy(&folders, &dealt_with).await
    } else {
        copy_workspace_files(&folders, &dealt_with, Recorder::Distribution(&mut stream)).await
    }
    .map_err(io::Error::other)?;
    stream.reply(&Update::Done).await
}

pub(super) async fn record(
    stream: &mut WslStream,
    key: &[u8],
    path: &str,
    skipped: Option<SessionConvertSkipReason>,
) -> Result<(), SessionConversionError> {
    stream
        .reply(&Update::Landed {
            key: key.to_owned(),
            path: path.to_owned(),
            skipped,
        })
        .await
        .map_err(SessionConversionError::File)?;
    stream
        .read_reply::<()>()
        .await
        .map_err(SessionConversionError::File)
}

pub(super) async fn run(
    spawner: &Spawner,
    place: &WslPlace,
    folders: &ConversionFolders,
    dealt_with: &HashSet<Vec<u8>>,
    writer: Option<&Arc<DatabaseWriter>>,
) -> Result<(), SessionConversionError> {
    let request = Request {
        folders: folders.clone(),
        is_removal: writer.is_none(),
    };
    let mut stream = wsl::open(spawner, place, &request)
        .await
        .map_err(SessionConversionError::File)?;
    for key in dealt_with {
        stream
            .reply(&Some(key))
            .await
            .map_err(SessionConversionError::File)?;
    }
    stream
        .reply(&None::<Vec<u8>>)
        .await
        .map_err(SessionConversionError::File)?;
    while let Update::Landed { key, path, skipped } = stream
        .read_reply()
        .await
        .map_err(SessionConversionError::File)?
    {
        let Some(writer) = writer else {
            return Err(SessionConversionError::File(io::Error::other(
                "unexpected publication during removal",
            )));
        };
        let statement = record_file_statement(folders.session_id, key, &path, skipped);
        writer.write(vec![statement]).await?;
        stream
            .reply(&())
            .await
            .map_err(SessionConversionError::File)?;
    }
    Ok(())
}
