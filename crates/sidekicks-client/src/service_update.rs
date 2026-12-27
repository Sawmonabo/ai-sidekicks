//! Standalone service releases. Only a distribution build supplies a feed and
//! its installed release number. There is no runtime override for either.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use garde::Validate as _;
use reqwest::redirect::Policy;
use sidekicks_contracts::daemon::status::{
    DaemonProcessState, DaemonStatusRead, DaemonStatusReadResponse,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::platform::Arch;
use sidekicks_contracts::release_manifest::{
    RELEASE_MANIFEST_FIELD_MAX_LEN, ReleaseManifest, ReleaseManifestArtifact,
};
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::{EntryIdentity, RUNNING_ARCH, native_platform};
pub use sidekicks_std::outbound_http::download::DownloadProgress;
use sidekicks_std::outbound_http::download::{
    CheckedDownloadError, ExpectedDigest, request_download,
};
use sidekicks_std::outbound_http::{CappedBodyError, outbound_client_builder, read_capped_body};

use self::installation::{Installation, Release};
use crate::daemon_connection::handshake_wait::{FIRST_PAUSE, LONGEST_PAUSE};
use crate::daemon_connection::{DaemonConnection, HANDSHAKE_DEADLINE};
use crate::error::ClientError;

mod installation;

pub use installation::InstalledUpdate;

const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const MAX_PROGRAM_BYTES: u64 = 512 * 1024 * 1024;

/// The release selected for this installation. A check can drop it without
/// making files, changing the release record or connecting to the service.
pub struct ServiceUpdate {
    client: reqwest::Client,
    installation: Installation,
    artifact: ReleaseManifestArtifact,
    version: SafeInt<1>,
}

/// A complete, checked download held open until installation or cancellation.
pub struct PreparedUpdate {
    installation: Installation,
    release: Release,
    download: std::fs::File,
}

/// Failure before a standalone release can be installed.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    /// Only the distributor knows which release feed and starting version to trust.
    #[error("This build does not include a standalone update source.")]
    NoSource,
    /// The configured release source could not be reached.
    #[error("Could not fetch the background service release information.")]
    Request(#[source] reqwest::Error),
    /// Refuse oversized, malformed or partially read release information.
    #[error("Could not read the background service release information.")]
    Body(#[source] CappedBodyError),
    /// The release information failed the published contract.
    #[error("The background service release information is invalid.")]
    Manifest,
    /// The server has no binary for this target.
    #[error("No background service is available for {0}.")]
    Unsupported(String),
    /// A previously seen release number cannot identify another program.
    #[error("The release is older than the last update or reuses its number.")]
    Reused,
    /// The service stopped answering on the selected link.
    #[error("Could not read the background service status.")]
    Status(#[from] ClientError),
    /// The handshake completed before startup, but the service never became ready.
    #[error("The background service did not finish starting.")]
    NotReady,
    /// The program or its update record could not be selected.
    #[error("Could not prepare the installed background service for an update.")]
    Installation(#[from] io::Error),
    /// A filesystem task did not complete.
    #[error("The background service update task did not finish.")]
    Task(#[from] tokio::task::JoinError),
    /// The release could not be downloaded and verified.
    #[error("Could not download and verify the background service.")]
    Download(#[from] CheckedDownloadError),
}

impl ServiceUpdate {
    /// Read the selected service and the distribution manifest. Return none if the
    /// installed release is current. Refuse an uncertain target or stale release.
    pub async fn check(program: PathBuf) -> Result<Option<Self>, UpdateError> {
        let url = option_env!("SIDEKICKS_SERVICE_MANIFEST_URL")
            .and_then(HttpsAddress::<RELEASE_MANIFEST_FIELD_MAX_LEN>::new)
            .ok_or(UpdateError::NoSource)?;
        let base = option_env!("SIDEKICKS_SERVICE_VERSION")
            .and_then(|number| number.parse().ok())
            .and_then(SafeInt::new)
            .ok_or(UpdateError::NoSource)?;
        let installation =
            tokio::task::spawn_blocking(move || Installation::read(program, base)).await??;
        let client = outbound_client_builder(1)
            .https_only(true)
            .redirect(Policy::limited(5))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(15 * 60))
            .build()
            .map_err(UpdateError::Request)?;
        let response = client
            .get(url.as_str())
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| UpdateError::Request(error.without_url()))?;
        let bytes = read_capped_body(response, MAX_MANIFEST_BYTES)
            .await
            .map_err(|error| {
                UpdateError::Body(match error {
                    CappedBodyError::Read(error) => CappedBodyError::Read(error.without_url()),
                    too_large @ CappedBodyError::TooLarge { .. } => too_large,
                })
            })?;
        let manifest: ReleaseManifest =
            serde_json::from_slice(&bytes).map_err(|_| UpdateError::Manifest)?;
        manifest.validate().map_err(|_| UpdateError::Manifest)?;
        let arch = match RUNNING_ARCH {
            Arch::X64 => "x64",
            Arch::Arm64 => "arm64",
        };
        let target = format!("{}-{arch}", native_platform().as_ref());
        let (_, artifact) = manifest
            .artifacts
            .into_map()
            .into_iter()
            .find(|(key, _)| key.as_str() == target)
            .ok_or(UpdateError::Unsupported(target))?;
        let version = manifest.version;
        if version < installation.latest
            || (version == installation.latest
                && (version != installation.current.version
                    || installation.current.digest != artifact.sha256))
        {
            return Err(UpdateError::Reused);
        }
        if version == installation.current.version {
            return Ok(None);
        }
        Ok(Some(Self {
            client,
            installation,
            artifact,
            version,
        }))
    }

    /// The monotonic release number, independent of the service's display version.
    pub fn version(&self) -> u64 {
        self.version.get()
    }

    /// Download to a disposable file on the same volume. Fail on a network,
    /// write, progress or checksum error without touching the running service.
    pub async fn prepare(
        self,
        report: impl FnMut(DownloadProgress) -> io::Result<()>,
    ) -> Result<PreparedUpdate, UpdateError> {
        let Self {
            client,
            installation,
            artifact,
            version,
        } = self;
        let expected =
            ExpectedDigest::sha256_hex(artifact.sha256.as_str()).ok_or(UpdateError::Manifest)?;
        let (installation, temporary) = tokio::task::spawn_blocking(move || {
            let file = installation.stage()?;
            Ok::<_, io::Error>((installation, file))
        })
        .await??;
        let mut file = tokio::fs::File::from_std(temporary);
        request_download(&client, artifact.url.as_str(), MAX_PROGRAM_BYTES)
            .await?
            .write_checked(&mut file, &expected, report)
            .await?;
        if file.metadata().await?.len() == 0 {
            return Err(UpdateError::Manifest);
        }
        let installation = tokio::task::spawn_blocking(move || {
            installation.verify()?;
            Ok::<_, io::Error>(installation)
        })
        .await??;
        Ok(PreparedUpdate {
            installation,
            release: Release {
                version,
                digest: artifact.sha256,
            },
            download: file.into_std().await,
        })
    }
}

/// Read the status on the answering link alone. The socket is bound before
/// recovery finishes. Wait only through startup, within the handshake deadline.
/// Return that link's status and compatibility. Fail on a lost or changed link,
/// a stopping service or an expired wait.
pub async fn ready_service(
    connection: &DaemonConnection,
) -> Result<(DaemonStatusReadResponse, bool), UpdateError> {
    let client = connection.client();
    let link = client.current_link()?;
    let handshake = connection.initialize_response();
    tokio::time::timeout(HANDSHAKE_DEADLINE, async {
        let mut pause = FIRST_PAUSE;
        loop {
            let status = client
                .call_on::<DaemonStatusRead>(&EmptyPayload {}, &link)
                .await?;
            match status.process_state {
                DaemonProcessState::Running | DaemonProcessState::Degraded => {
                    if !Arc::ptr_eq(&link, &client.current_link()?)
                        || !Arc::ptr_eq(&handshake, &connection.initialize_response())
                    {
                        return Err(UpdateError::NotReady);
                    }
                    return Ok((status, handshake.compatible));
                }
                DaemonProcessState::Stopping => return Err(UpdateError::NotReady),
                DaemonProcessState::Starting => {
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(LONGEST_PAUSE);
                }
            }
        }
    })
    .await
    .map_err(|_| UpdateError::NotReady)?
}

impl PreparedUpdate {
    /// The original service program's identity and release number.
    pub fn original(&self) -> (EntryIdentity, u64) {
        (
            self.installation.identity(),
            self.installation.current.version.get(),
        )
    }
}
