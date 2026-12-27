//! Attach a transfer to the action that started it and settle only that action's receipt.

mod delivery;
mod folder;
mod held;
mod names;
mod staging;

use std::collections::{HashMap, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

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
use tokio::sync::watch;

use crate::cdp::{Connection, Result, field};
use crate::host::Browser;
use crate::input_owner::{Owner, Receipt};
use crate::page_link::PageLink;
use crate::pages::Refusal;
use crate::screencast::DeviceInput;

pub(crate) use folder::{Area, Scratch};
pub(crate) use names::clean_name;
pub use staging::Staging;

/// Browser output is separate from workspace writes and published artifacts.
pub(crate) fn output_folder(data: &Path, id: SessionId) -> PathBuf {
    session_storage_folder(data, &id).join("browser-output")
}

struct Download {
    name: String,
    area: Area,
    device: Option<DeviceInput>,
    receipt: Option<Receipt>,
}

impl Download {
    fn begin(
        owner: &Owner,
        name: String,
        message: Option<&PreviewInputMessageId>,
        desktop: bool,
    ) -> Option<Self> {
        let area = owner.files.area().ok()?.clone();
        let device = if desktop && message.is_none() {
            None
        } else {
            owner.device(message)
        };
        if device.is_none() && area.session.is_none() {
            return None;
        }
        let receipt = if device.is_some() || desktop && message.is_none() {
            None
        } else {
            owner.started(message)
        };
        Some(Self {
            name,
            area,
            device,
            receipt,
        })
    }

    fn canceled(&self) {
        if let Some(device) = &self.device {
            self.area.low_disk(device, &self.name);
        }
    }

    async fn finish(self, id: &str) -> Result<()> {
        let staging = &self.area.staging;
        let result = if let Some(device) = &self.device {
            self.area
                .publish(
                    device,
                    held::Source::Download {
                        id: id.to_owned(),
                        name: self.name.clone(),
                    },
                )
                .await
        } else {
            let session = self.area.session.ok_or(Refusal::NoSession)?;
            staging
                .finish(id, session, self.name.clone(), &self.area.ended)
                .await
                .map(|path| {
                    if let Some(receipt) = self.receipt {
                        drop(receipt.send(path));
                    }
                })
        };
        if let Err(error) = &result {
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::StorageFull)
                && let Some(device) = &self.device
            {
                self.area.low_disk(device, &self.name);
            }
            staging.discard(id).await?;
        }
        result
    }
}

/// The headless browser routes the beginning by frame, all later events by download id.
pub(crate) struct Downloads {
    staging: Staging,
    active: Mutex<HashMap<String, watch::Sender<Progress>>>,
}

#[derive(Clone, Copy)]
enum Progress {
    Receiving(u64),
    Completed,
    Canceled,
}

impl Downloads {
    /// One set per background browser, across all of its tabs.
    pub(crate) fn new(staging: Staging) -> Self {
        Self {
            staging,
            active: Mutex::default(),
        }
    }

    /// Include the final capacity check and publication in the browser's idle decision.
    pub(crate) fn busy(self: &Arc<Self>) -> bool {
        Arc::strong_count(self) > 1
    }

    /// Dropping the senders discards unfinished downloads on pipe loss.
    pub(crate) fn disconnect(&self) {
        lock(&self.active).clear();
    }

    /// One worker per transfer owns cancellation, disk checks and the final receipt.
    /// Progress can replace an older estimate but never overtake a pending check.
    pub(crate) fn observe(
        self: &Arc<Self>,
        connection: &Weak<Connection>,
        method: &str,
        params: &Value,
        owner: Option<&Owner>,
    ) -> Result<()> {
        let guid = field(params, "guid")?;
        check_id(guid)?;
        let mut active = lock(&self.active);
        let state = match params["state"].as_str().unwrap_or("inProgress") {
            "inProgress" => Progress::Receiving(remaining_bytes(params)),
            "completed" => Progress::Completed,
            _ => Progress::Canceled,
        };
        let entry = match active.entry(guid.to_owned()) {
            Entry::Occupied(entry) => {
                entry.get().send_replace(state);
                if !matches!(state, Progress::Receiving(_)) {
                    entry.remove();
                }
                return Ok(());
            }
            Entry::Vacant(entry) => entry,
        };
        // A late first report has no verified initiator. Cancel it once and
        // retain its worker for cleanup, but never publish its bytes.
        let download = if method == "Browser.downloadWillBegin"
            && let Some(owner) = owner
        {
            Download::begin(
                owner,
                field(params, "suggestedFilename")?.to_owned(),
                None,
                false,
            )
        } else {
            None
        };
        let (send, progress) = watch::channel(state);
        if matches!(state, Progress::Receiving(_)) {
            entry.insert(send);
        }
        let downloads = Arc::clone(self);
        let connection = connection.clone();
        let id = guid.to_owned();
        tokio::spawn(async move {
            if let Err(error) = downloads
                .transfer(&connection, &id, download, progress)
                .await
            {
                tracing::warn!(error = error.as_ref(), "Couldn't finish a browser download");
            }
        });
        Ok(())
    }

    async fn transfer(
        &self,
        connection: &Weak<Connection>,
        id: &str,
        mut download: Option<Download>,
        mut progress: watch::Receiver<Progress>,
    ) -> Result<()> {
        let mut stopped = false;
        loop {
            let state = *progress.borrow_and_update();
            let remaining = match state {
                Progress::Canceled => break,
                Progress::Receiving(bytes) => bytes,
                Progress::Completed => 0,
            };
            if download.is_some() {
                let folder = self.staging.folder().to_owned();
                let check = tokio::task::spawn_blocking(move || volume_free_bytes(&folder)).await;
                let enough = matches!(check, Ok(Ok(free)) if free.saturating_sub(remaining) >= PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES);
                if !enough && let Some(item) = download.take() {
                    item.canceled();
                }
            }
            if matches!(state, Progress::Completed) {
                if let Some(item) = download {
                    return item.finish(id).await;
                }
                break;
            }
            if download.is_none() && !stopped {
                stopped = true;
                if let Some(connection) = connection.upgrade()
                    && let Err(error) = connection
                        .call(None, "Browser.cancelDownload", json!({"guid":id}))
                        .await
                {
                    tracing::warn!(error = error.as_ref(), "Couldn't stop a browser download");
                }
            }
            if progress.changed().await.is_err() {
                break;
            }
        }
        self.staging.discard(id).await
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
        let Some(download) = Download::begin(
            owner,
            report.file_name.as_str().to_owned(),
            report.message_id.as_ref(),
            true,
        ) else {
            return PreviewDownloadVerdict::Refused;
        };
        let mut active = lock(&self.0);
        let Entry::Vacant(entry) = active.entry(report.file_id.as_str().to_owned()) else {
            return PreviewDownloadVerdict::Refused;
        };
        entry.insert(NativeItem {
            message: report.message_id,
            download,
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
    pub fn staging(&self) -> &Staging {
        self.inner.browsers.staging()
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
                if report.state == PreviewDownloadState::LowDiskSpace {
                    download.canceled();
                }
                if report.state == PreviewDownloadState::Completed
                    && !download.area.ended.is_cancelled()
                    && (download.area.session.is_none()
                        || self.inner.pages.owner(report.page_id).await? == download.area.session)
                {
                    download.finish(id).await?;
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
