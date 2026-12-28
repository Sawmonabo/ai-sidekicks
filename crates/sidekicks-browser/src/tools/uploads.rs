//! Agent uploads are relative to the current working folder. Chromium runs on the host,
//! so files from a distribution need private copies for the accepting document.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{RegularFileOpen, file_facts_of, open_regular_file};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::working_folder::read_working_folder;
use sidekicks_workspace::wsl::distribution_place;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, copy};

use crate::cdp::{Page, Result};
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::saves::Scratch;

#[derive(Default)]
pub(super) struct Uploads {
    pub(super) paths: Vec<String>,
    pub(super) copies: Vec<Scratch>,
}

/// The host supplies the session root. Only the distribution interprets the paths.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    folder: PathBuf,
    paths: Vec<String>,
}

impl Operation for Request {
    const SERVICE: &'static str = "browser-uploads";
}

async fn resolve(root: &Path, name: &str) -> io::Result<PathBuf> {
    let file = resolve_real_path(&root.join(name)).await?;
    if !file.starts_with(root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The upload path is outside the session's working folder.",
        ));
    }
    Ok(file)
}

impl Uploads {
    fn push(&mut self, path: PathBuf) -> Result<()> {
        self.paths.push(
            path.into_os_string()
                .into_string()
                .map_err(|_path| "The upload path is not UTF-8.")?,
        );
        Ok(())
    }
}

impl<L: PageLink + 'static> Browser<L> {
    pub(super) async fn uploads(
        &self,
        page: &Page,
        id: SessionId,
        paths: &[Value],
    ) -> Result<Uploads> {
        let session = self
            .inner
            .pages
            .pool
            .read(ReadLength::Short, move |connection| -> Result<_> {
                Ok(read_working_folder(connection, &id)?)
            })
            .await?;
        let folder = session
            .working_folder
            .ok_or("The session has no working folder.")?;
        let paths = paths
            .iter()
            .map(|path| {
                path.as_str()
                    .map(str::to_owned)
                    .ok_or("Invalid upload path.")
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut uploads = Uploads::default();
        let Some(place) = distribution_place(session.place.as_ref()) else {
            let root = resolve_real_path(&folder).await?;
            for name in paths {
                uploads.push(resolve(&root, &name).await?)?;
            }
            return Ok(uploads);
        };
        let area = page.input_owner().files.area()?;
        let request = Request { folder, paths };
        let mut stream = wsl::observe(&self.inner.tools.spawner, place, &request)
            .await?
            .ok_or("The session's distribution is not running.")?;
        for _ in &request.paths {
            let (name, size): (String, u64) = stream.read_reply().await?;
            let (scratch, path, file) = area.new_staged_file(&name, size).await?;
            let mut destination = tokio::fs::File::from_std(file);
            if copy(&mut (&mut stream).take(size), &mut destination).await? != size {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            destination.flush().await?;
            drop(destination);
            uploads.push(path)?;
            uploads.copies.push(
                tokio::task::spawn_blocking(move || scratch.room(0).map(|()| scratch)).await??,
            );
        }
        stream.read_reply::<()>().await?;
        Ok(uploads)
    }
}

/// Stream exactly the announced bytes per regular file. The host waits for the final
/// confirmation before giving Chromium any path, including when the last file changed.
pub async fn serve(arguments: Value, mut stream: WslStream) -> io::Result<()> {
    let Request { folder, paths } = serde_json::from_value(arguments)?;
    if !folder.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let root = resolve_real_path(&folder).await?;
    for name in paths {
        let path = resolve(&root, &name).await?;
        let leaf = path
            .file_name()
            .and_then(|leaf| leaf.to_str())
            .ok_or(io::ErrorKind::InvalidInput)?;
        let base = root.clone();
        let (file, facts) = read_within_ceiling(&path, move |path| {
            let relative = path.strip_prefix(&base).map_err(io::Error::other)?;
            let RegularFileOpen::Opened(file) = open_regular_file(&base, relative)? else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            let facts = file_facts_of(&file)?;
            Ok((file, facts))
        })
        .await?;
        stream.reply(&(leaf, facts.size)).await?;
        let mut source = tokio::fs::File::from_std(file).take(facts.size);
        if copy(&mut source, &mut stream).await? != facts.size {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let file = source.into_inner().into_std().await;
        if read_within_ceiling(&path, move |_| file_facts_of(&file)).await? != facts {
            return Err(io::Error::other("The file changed during upload."));
        }
    }
    stream.reply(&()).await
}
