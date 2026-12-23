//! Browser downloads are staged under ids, independent of the suggested name. An agent's
//! files expire with its session and appear only in that session's tool results.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use serde_json::{Value, json};
use sidekicks_contracts::preview::staging::{
    PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES, PreviewDownloadState, PreviewDownloadVerdict,
    PreviewPageDownloadReportRequest, PreviewPageDownloadReportResponse,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{create_missing_private_folders, volume_free_bytes};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::session_storage_folder;

use crate::cdp::{Connection, Result, field};
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::Refusal;

/// Paths awaiting the next browser tool result on one session.
#[derive(Default)]
pub(crate) struct SavedFiles(Mutex<VecDeque<PathBuf>>);

impl SavedFiles {
    /// Takes only the notices. The files remain in the session's storage.
    pub(crate) fn take(&self) -> Vec<PathBuf> {
        lock(&self.0).drain(..).collect()
    }
}

/// Browser output is separate from workspace writes and published artifacts.
pub(crate) fn output_folder(data: &Path, id: SessionId) -> PathBuf {
    session_storage_folder(data, &id).join("browser-output")
}

struct Download {
    name: String,
    session: SessionId,
    notices: Weak<SavedFiles>,
}

/// The headless browser's download owner lookup is by frame, never by the currently selected tab.
pub(crate) struct Downloads {
    data: PathBuf,
    pages: Mutex<HashMap<String, (SessionId, Weak<SavedFiles>)>>,
    active: Mutex<HashMap<String, Download>>,
}

impl Downloads {
    /// One set per background browser, across all of its tabs.
    pub(crate) fn new(data: PathBuf) -> Self {
        Self {
            data,
            pages: Mutex::default(),
            active: Mutex::default(),
        }
    }

    /// Registers a frame in the session owning its page.
    pub(crate) fn register(&self, frame: &str, id: SessionId, notices: &Arc<SavedFiles>) {
        lock(&self.pages).insert(frame.to_owned(), (id, Arc::downgrade(notices)));
    }

    /// Stops attributing downloads to a departed frame.
    pub(crate) fn remove(&self, frame: &str) {
        lock(&self.pages).remove(frame);
    }

    /// Routes progress without blocking the debugger reader on a disk access.
    pub(crate) fn observe(
        self: &Arc<Self>,
        connection: &Weak<Connection>,
        method: &str,
        params: &Value,
    ) -> Result<()> {
        let guid = field(params, "guid")?;
        check_id(guid)?;
        if method == "Browser.downloadWillBegin" {
            let frame = field(params, "frameId")?;
            if let Some((session, notices)) = lock(&self.pages).get(frame).cloned() {
                lock(&self.active).insert(
                    guid.to_owned(),
                    Download {
                        name: field(params, "suggestedFilename")?.to_owned(),
                        session,
                        notices,
                    },
                );
            }
        }
        let state = params["state"].as_str().unwrap_or("inProgress");
        if state == "inProgress" {
            let Some(connection) = connection.upgrade() else {
                return Ok(());
            };
            let folder = self.data.join("preview-staging");
            let id = guid.to_owned();
            let owned = lock(&self.active).contains_key(guid);
            let remaining = params["totalBytes"]
                .as_u64()
                .unwrap_or(0)
                .saturating_sub(params["receivedBytes"].as_u64().unwrap_or(0));
            tokio::spawn(async move {
                let check = tokio::task::spawn_blocking(move || volume_free_bytes(&folder)).await;
                let enough = matches!(check,Ok(Ok(free)) if free.saturating_sub(remaining)>=PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES);
                if (!owned || !enough)
                    && let Err(error) = connection
                        .call(None, "Browser.cancelDownload", json!({"guid":id}))
                        .await
                {
                    tracing::warn!(error = error.as_ref(), "Couldn't stop a browser download");
                }
            });
            return Ok(());
        }
        let download = lock(&self.active).remove(guid);
        let complete = state == "completed";
        let id = guid.to_owned();
        let data = self.data.clone();
        tokio::spawn(async move {
            let result = if complete && let Some(download) = download {
                finish(&data, &id, &download).await
            } else {
                discard(&data, &id).await
            };
            if let Err(error) = result {
                tracing::warn!(error = error.as_ref(), "Couldn't finish a browser download");
            }
        });
        Ok(())
    }
}

fn check_id(id: &str) -> Result<()> {
    if !uuid::Uuid::parse_str(id).is_ok_and(|value| value.hyphenated().to_string() == id) {
        return Err(Refusal::FilePath.into());
    }
    Ok(())
}

async fn discard(data: &Path, id: &str) -> Result<()> {
    for name in [id.to_owned(), format!("{id}.crdownload")] {
        match tokio::fs::remove_file(data.join("preview-staging").join(name)).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

async fn finish(data: &Path, id: &str, download: &Download) -> Result<()> {
    let source = data.join("preview-staging").join(id);
    let name = download.name.clone();
    let folder = output_folder(data, download.session);
    let target = tokio::task::spawn_blocking(move || -> Result<_> {
        let metadata = source.symlink_metadata()?;
        if !metadata.is_file() {
            return Err(Refusal::FilePath.into());
        }
        if volume_free_bytes(&source)? < PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES {
            std::fs::remove_file(&source)?;
            return Err("Insufficient free space to finish this download.".into());
        }
        create_missing_private_folders(&folder)?;
        let name = if Path::new(&name).file_name() == Some(name.as_ref())
            && !name.contains(['/', '\\', ':'])
        {
            name
        } else {
            "download".to_owned()
        };
        let mut target = folder.join(&name);
        if target.try_exists()? {
            target = folder.join(format!("{}-{name}", mint_uuid_v7()));
        }
        std::fs::hard_link(&source, &target)?;
        std::fs::remove_file(source)?;
        Ok(target)
    })
    .await??;
    if let Some(notices) = download.notices.upgrade() {
        let mut files = lock(&notices.0);
        if files.len() == 64 {
            files.pop_front();
        }
        files.push_back(target);
    }
    Ok(())
}

impl<L: PageLink + 'static> Browser<L> {
    /// Accepts main's terminal report for one staged file, scoped by the owning page.
    pub async fn download(
        &self,
        report: PreviewPageDownloadReportRequest,
    ) -> Result<PreviewPageDownloadReportResponse> {
        let id = report.file_id.as_str();
        check_id(id)?;
        let data = &self.inner.tools.data_folder;
        let verdict = if report.state == PreviewDownloadState::Completed
            && let Some(session) = self.inner.pages.owner(report.page_id).await?
        {
            let tab = self.inner.pages.session(session).await?;
            let download = Download {
                name: report.file_name.as_str().to_owned(),
                session,
                notices: Arc::downgrade(&tab.saved),
            };
            finish(data, id, &download).await?;
            PreviewDownloadVerdict::Accepted
        } else {
            discard(data, id).await?;
            PreviewDownloadVerdict::Refused
        };
        Ok(PreviewPageDownloadReportResponse { verdict })
    }
}
