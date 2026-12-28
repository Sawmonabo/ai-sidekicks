//! Standalone service releases. Only a distribution build supplies a feed and
//! its installed release number. There is no runtime override for either.

use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use garde::Validate as _;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::daemon::status::{
    DAEMON_STATUS_TEXT_MAX_LEN, DaemonProcessState, DaemonStatusRead,
};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::platform::Arch;
use sidekicks_contracts::process_identity::ProcessIdentity;
use sidekicks_contracts::release_manifest::{
    RELEASE_MANIFEST_FIELD_MAX_LEN, ReleaseManifest, ReleaseManifestArtifact, ReleaseVersion,
    Sha256Hex,
};
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_platforms::wsl::{self, RuntimeLibrary};
use sidekicks_platforms::{EntryIdentity, PinnedProcess, RUNNING_ARCH, native_platform};
pub use sidekicks_std::outbound_http::download::DownloadProgress;
use sidekicks_std::outbound_http::download::{
    CheckedDownloadError, ExpectedDigest, request_download,
};
use sidekicks_std::outbound_http::{CappedBodyError, outbound_client_builder, read_capped_body};

use self::installation::{Installation, Release};
use crate::daemon_connection::handshake_wait::{FIRST_PAUSE, LONGEST_PAUSE};
use crate::daemon_connection::{DaemonConnection, HANDSHAKE_DEADLINE};
use crate::daemon_ending::{DaemonEndingError, read_status};
use crate::error::ClientError;

mod installation;

pub use installation::{InstalledUpdate, StoppedService, hold_stopped, runtime_archive};

const ARCH: &str = match RUNNING_ARCH {
    Arch::X64 => "x64",
    Arch::Arm64 => "arm64",
};
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const MAX_PROGRAM_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimePair<T> {
    glibc: T,
    musl: T,
}

/// The release selected for this installation. A check can drop it without
/// making files, changing the release record or connecting to the service.
pub struct ServiceUpdate {
    client: reqwest::Client,
    installation: Installation,
    artifact: ReleaseManifestArtifact,
    archives: Option<RuntimePair<ReleaseManifestArtifact>>,
    version: SafeInt<1>,
}

/// A complete, checked download held open until installation or cancellation.
pub struct PreparedUpdate {
    installation: Installation,
    release: Release,
    download: File,
    archives: Option<RuntimePair<File>>,
}

/// The status fields that identify a service even when its other diagnostics
/// belong to an incompatible protocol.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    process_state: DaemonProcessState,
    /// The process generation the listener must still hold.
    pub process_identity: ProcessIdentity,
    /// The mapped executable where process containment requires self-reporting.
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    pub process_image: Option<BoundedText<1, DAEMON_STATUS_TEXT_MAX_LEN>>,
    /// The data folder the service owns.
    pub data_directory: FilesystemPath,
    /// The service's display version.
    pub version: ReleaseVersion,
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
    /// An incompatible replacement still has to identify itself before cleanup.
    #[error("Could not identify the updated background service.")]
    Identity(#[from] DaemonEndingError),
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
        let base = installed_version().ok_or(UpdateError::NoSource)?;
        let installation =
            tokio::task::spawn_blocking(move || Installation::read(program, base)).await??;
        let client = outbound_client_builder(1)
            .https_only(true)
            .redirect(Policy::limited(5))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_mins(15))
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
        // The parser and validation errors can quote the feed's download URLs.
        let manifest: ReleaseManifest = serde_json::from_slice(&bytes).map_err(|error| {
            tracing::debug!(
                category = ?error.classify(),
                line = error.line(),
                column = error.column(),
                "Could not parse the service release manifest"
            );
            UpdateError::Manifest
        })?;
        manifest.validate().map_err(|report| {
            tracing::debug!(
                violations = report.iter().count(),
                "The service release manifest failed validation"
            );
            UpdateError::Manifest
        })?;
        let select = |target: String| {
            manifest
                .artifacts
                .as_map()
                .iter()
                .find(|(key, _)| key.as_str() == target)
                .map(|(_, artifact)| artifact.clone())
                .ok_or(UpdateError::Unsupported(target))
        };
        let artifact = select(format!("{}-{ARCH}", native_platform().as_ref()))?;
        let version = manifest.version;
        if version < installation.latest
            || (version == installation.latest
                && (version != installation.current.version
                    || installation.current.digest != artifact.sha256))
        {
            return Err(UpdateError::Reused);
        }
        if version == installation.current.version && installation.current.archives.is_none() {
            return Ok(None);
        }
        // Windows must remain usable offline, including for a future distribution.
        // Never ask WSL which C libraries happen to be installed today.
        let archives = if wsl::CAN_HOST {
            let pair = RuntimePair {
                glibc: select(archive_key(RuntimeLibrary::Glibc))?,
                musl: select(archive_key(RuntimeLibrary::Musl))?,
            };
            if pair.glibc.sha256 == pair.musl.sha256 {
                return Err(UpdateError::Manifest);
            }
            Some(pair)
        } else {
            None
        };
        if version == installation.current.version {
            if installation.current.archives != archives.as_ref().map(RuntimePair::digests) {
                return Err(UpdateError::Reused);
            }
            return Ok(None);
        }
        if archives.is_some() && artifact.sha256 == installation.current.digest {
            // The same service image cannot select two different runtime pairs.
            return Err(UpdateError::Reused);
        }
        Ok(Some(Self {
            client,
            installation,
            artifact,
            archives,
            version,
        }))
    }

    /// The monotonic release number, independent of the service's display version.
    pub fn version(&self) -> u64 {
        self.version.get()
    }

    /// Download to disposable files on the same volume. Fail on a network,
    /// write, progress or checksum error without touching the running service.
    /// Progress identifies each WSL library, or None for the service itself.
    pub async fn prepare(
        self,
        mut report: impl FnMut(Option<RuntimeLibrary>, DownloadProgress) -> io::Result<()>,
    ) -> Result<PreparedUpdate, UpdateError> {
        let Self {
            client,
            installation,
            artifact,
            archives,
            version,
        } = self;
        let (installation, temporary, staged) = tokio::task::spawn_blocking(move || {
            let temporary = installation.stage()?;
            let staged = if let Some(pair) = archives {
                Some((pair, installation.stage()?, installation.stage()?))
            } else {
                None
            };
            Ok::<_, io::Error>((installation, temporary, staged))
        })
        .await??;
        let download =
            download_artifact(&client, &artifact, temporary, |step| report(None, step)).await?;
        let release = Release {
            version,
            digest: artifact.sha256,
            archives: staged.as_ref().map(|(pair, _, _)| pair.digests()),
        };
        let archives = if let Some((pair, glibc, musl)) = staged {
            Some(RuntimePair {
                glibc: download_artifact(&client, &pair.glibc, glibc, |step| {
                    report(Some(RuntimeLibrary::Glibc), step)
                })
                .await?,
                musl: download_artifact(&client, &pair.musl, musl, |step| {
                    report(Some(RuntimeLibrary::Musl), step)
                })
                .await?,
            })
        } else {
            None
        };
        let installation = tokio::task::spawn_blocking(move || {
            installation.verify()?;
            Ok::<_, io::Error>(installation)
        })
        .await??;
        Ok(PreparedUpdate {
            installation,
            release,
            download,
            archives,
        })
    }
}

impl RuntimePair<ReleaseManifestArtifact> {
    fn digests(&self) -> RuntimePair<Sha256Hex> {
        RuntimePair {
            glibc: self.glibc.sha256.clone(),
            musl: self.musl.sha256.clone(),
        }
    }
}

fn installed_version() -> Option<SafeInt<1>> {
    option_env!("SIDEKICKS_SERVICE_VERSION")
        .and_then(|number| number.parse().ok())
        .and_then(SafeInt::new)
}

fn archive_key(library: RuntimeLibrary) -> String {
    format!("linux-{ARCH}-{}", library.as_str())
}

async fn download_artifact(
    client: &reqwest::Client,
    artifact: &ReleaseManifestArtifact,
    temporary: File,
    report: impl FnMut(DownloadProgress) -> io::Result<()>,
) -> Result<File, UpdateError> {
    let expected =
        ExpectedDigest::sha256_hex(artifact.sha256.as_str()).ok_or(UpdateError::Manifest)?;
    let mut file = tokio::fs::File::from_std(temporary);
    request_download(client, artifact.url.as_str(), MAX_PROGRAM_BYTES)
        .await?
        .write_checked(&mut file, &expected, report)
        .await?;
    if file.metadata().await?.len() == 0 {
        return Err(UpdateError::Manifest);
    }
    Ok(file.into_std().await)
}

/// Read the status on the answering link alone. The socket is bound before
/// recovery finishes. Wait only through startup, within the handshake deadline.
/// Return that link's status, compatibility and listener pin. Fail on an unpinned,
/// lost or changed link, a stopping service or an expired wait.
pub async fn ready_service(
    connection: &DaemonConnection,
) -> Result<(UpdateStatus, bool, PinnedProcess), UpdateError> {
    let client = connection.client();
    let handshake = connection.state_changes().borrow().clone();
    let listener = handshake.listener.ok_or(UpdateError::NotReady)?;
    let link = client.current_link()?;
    tokio::time::timeout(HANDSHAKE_DEADLINE, async {
        let mut pause = FIRST_PAUSE;
        loop {
            let status = if handshake.initialize_response.compatible {
                let status = client
                    .call_on::<DaemonStatusRead>(&EmptyPayload {}, &link)
                    .await?;
                UpdateStatus {
                    process_state: status.process_state,
                    process_identity: status.process_identity,
                    process_image: status.process_image,
                    data_directory: status.data_directory,
                    version: status.version,
                }
            } else {
                read_status(client, Some(&link)).await?
            };
            match status.process_state {
                DaemonProcessState::Running | DaemonProcessState::Degraded => {
                    if !Arc::ptr_eq(&link, &client.current_link()?)
                        || !Arc::ptr_eq(
                            &handshake.initialize_response,
                            &connection.initialize_response(),
                        )
                    {
                        return Err(UpdateError::NotReady);
                    }
                    return Ok((status, handshake.initialize_response.compatible, listener));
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
    .map_err(|error| {
        tracing::debug!(
            error = &error as &dyn std::error::Error,
            "The service was not ready before the handshake deadline"
        );
        UpdateError::NotReady
    })?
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
