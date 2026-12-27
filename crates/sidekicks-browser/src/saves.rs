//! Attach a transfer to the action that started it and settle only that action's receipt.

mod staging;

use std::collections::{HashMap, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Weak};

use serde_json::{Value, json};
use sidekicks_contracts::preview::screencast::PreviewInputMessageId;
use sidekicks_contracts::preview::staging::{
    PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES, PreviewDownloadState, PreviewDownloadVerdict,
    PreviewPageDownloadReportRequest, PreviewPageDownloadReportResponse,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::volume_free_bytes;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::session_storage_folder;

use crate::cdp::{Connection, Result, field};
use crate::host::Browser;
use crate::input_owner::{Owner, Receipt};
use crate::page_link::PageLink;
use crate::pages::Refusal;

pub use staging::Staging;

/// Browser output is separate from workspace writes and published artifacts.
pub(crate) fn output_folder(data: &Path, id: SessionId) -> PathBuf {
    session_storage_folder(data, &id).join("browser-output")
}

struct Download {
    name: String,
    session: SessionId,
    receipt: Option<Receipt>,
}

impl Download {
    async fn finish(self, staging: &Staging, id: &str) -> Result<()> {
        let saved = staging.finish(id, self.session, self.name).await;
        if saved.is_err() {
            staging.discard(id).await?;
        }
        let path = saved?;
        if let Some(receipt) = self.receipt {
            drop(receipt.send(path));
        }
        Ok(())
    }
}

/// The headless browser routes the beginning by frame, all later events by download id.
pub(crate) struct Downloads {
    staging: Staging,
    active: Mutex<HashMap<String, Download>>,
}

impl Downloads {
    /// One set per background browser, across all of its tabs.
    pub(crate) fn new(staging: Staging) -> Self {
        Self {
            staging,
            active: Mutex::default(),
        }
    }

    /// Routes progress without blocking the debugger reader on a disk access.
    pub(crate) fn observe(
        &self,
        connection: &Weak<Connection>,
        method: &str,
        params: &Value,
        owner: Option<&Owner>,
    ) -> Result<()> {
        let guid = field(params, "guid")?;
        check_id(guid)?;
        if method == "Browser.downloadWillBegin"
            && let Some(owner) = owner
            && let Some(&session) = owner.session.get()
            && let Entry::Vacant(entry) = lock(&self.active).entry(guid.to_owned())
        {
            entry.insert(Download {
                name: field(params, "suggestedFilename")?.to_owned(),
                session,
                receipt: owner.started(None),
            });
        }
        let state = params["state"].as_str().unwrap_or("inProgress");
        if state == "inProgress" {
            let Some(connection) = connection.upgrade() else {
                return Ok(());
            };
            let folder = self.staging.folder().to_owned();
            let id = guid.to_owned();
            let owned = lock(&self.active).contains_key(guid);
            let remaining = remaining_bytes(params);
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
        let staging = self.staging.clone();
        tokio::spawn(async move {
            let result = if complete && let Some(download) = download {
                download.finish(&staging, &id).await
            } else {
                staging.discard(&id).await
            };
            if let Err(error) = result {
                tracing::warn!(error = error.as_ref(), "Couldn't finish a browser download");
            }
        });
        Ok(())
    }
}

// CDP reports doubles, even for exact byte counts. Round the remaining
// reservation up and saturate above the largest representable volume.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Nonnegative integral doubles saturate to the volume counter's range."
)]
fn remaining_bytes(progress: &Value) -> u64 {
    let total = progress["totalBytes"].as_f64().unwrap_or_default();
    let received = progress["receivedBytes"].as_f64().unwrap_or_default();
    (total - received).max(0.0).ceil() as u64
}

fn check_id(id: &str) -> Result<()> {
    if !uuid::Uuid::parse_str(id).is_ok_and(|value| value.hyphenated().to_string() == id) {
        return Err(Refusal::FilePath.into());
    }
    Ok(())
}

/// Active downloads live on the page that accepted their first report. A new
/// attachment cannot finish an item started on the old connection.
#[derive(Default)]
pub(crate) struct Desktop(Mutex<HashMap<String, NativeItem>>);

struct NativeItem {
    message: Option<PreviewInputMessageId>,
    download: Download,
}

impl Desktop {
    fn begin(
        &self,
        owner: &Owner,
        report: PreviewPageDownloadReportRequest,
    ) -> PreviewDownloadVerdict {
        let Some(&session) = owner.session.get() else {
            return PreviewDownloadVerdict::Refused;
        };
        let mut active = lock(&self.0);
        let Entry::Vacant(entry) = active.entry(report.file_id.as_str().to_owned()) else {
            return PreviewDownloadVerdict::Refused;
        };
        let receipt = report
            .message_id
            .as_ref()
            .and_then(|message| owner.started(Some(message)));
        entry.insert(NativeItem {
            message: report.message_id,
            download: Download {
                session,
                name: report.file_name.as_str().to_owned(),
                receipt,
            },
        });
        PreviewDownloadVerdict::Accepted
    }

    fn take(&self, report: &PreviewPageDownloadReportRequest) -> Option<Download> {
        let mut active = lock(&self.0);
        let item = active.get(report.file_id.as_str())?;
        if item.message != report.message_id || item.download.name != report.file_name.as_str() {
            return None;
        }
        active
            .remove(report.file_id.as_str())
            .map(|item| item.download)
    }
}

impl<L: PageLink + 'static> Browser<L> {
    /// The exact same folder supplied to the background browser.
    pub fn staging_folder(&self) -> &Path {
        self.inner.browsers.staging().folder()
    }

    /// Register before resuming an item and settle only that page's original transfer.
    pub async fn download(
        &self,
        transport: u64,
        report: PreviewPageDownloadReportRequest,
    ) -> Result<PreviewPageDownloadReportResponse> {
        check_id(report.file_id.as_str())?;
        let staging = self.inner.browsers.staging();
        let verdict = if let Some(owner) = self.inner.relay.input(transport, &report.page_id) {
            if report.state == PreviewDownloadState::Started {
                owner.desktop.begin(&owner, report)
            } else if let Some(download) = owner.desktop.take(&report) {
                let id = report.file_id.as_str();
                if report.state == PreviewDownloadState::Completed
                    && self.inner.pages.owner(report.page_id).await? == Some(download.session)
                {
                    download.finish(staging, id).await?;
                    PreviewDownloadVerdict::Accepted
                } else {
                    staging.discard(id).await?;
                    PreviewDownloadVerdict::Refused
                }
            } else {
                PreviewDownloadVerdict::Refused
            }
        } else {
            PreviewDownloadVerdict::Refused
        };
        Ok(PreviewPageDownloadReportResponse { verdict })
    }
}
