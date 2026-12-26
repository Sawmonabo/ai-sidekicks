//! The Agent SDK's one file, fetched for a Claude Code version from the npm registry on a task of
//! its own and checked by the registry's SHA-512 before it is unpacked, and the calls the driver
//! makes of it under bun: the fork of a Claude Code conversation its `forkSession` makes, and the
//! delete its `deleteSession` makes. Only the installed version's fetch is kept: a version the
//! installed build no longer reports has its fetch ended, and its folder goes once a newer file
//! lands, unless a call still runs on it.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{Client, Url};
use semver::Version;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::publish_without_replacing::publish_without_replacing;
use sidekicks_std::file::version_folders::{remove_temporary_files, temporary_file_name};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::outbound_http::download::{
    CheckedDownloadError, ExpectedDigest, download_checked,
};
use sidekicks_std::outbound_http::{CappedBodyError, outbound_client_builder, read_capped_body};
use sidekicks_std::retry::waits::RETRY_WAITS;
use tokio::sync::{Mutex, OnceCell, watch};
use tokio::time::Instant;
use tokio_util::task::AbortOnDropHandle;

use self::folder_holds::{FolderHold, FolderHolds};
use self::release::choose_release;
use self::tarball::{TAR_SIZE_CAP, take_sdk_file};

pub(crate) mod call;
pub(crate) mod delete;
mod folder_holds;
pub(crate) mod fork;
mod release;
pub(crate) mod session_messages;
mod tarball;

// The registry's full record of the SDK's releases, the one form that names each release's
// Claude Code.
const AGENT_SDK_RECORD_URL: &str = "https://registry.npmjs.org/@anthropic-ai/claude-agent-sdk";

// The folder in the tools folder that holds one folder per Claude Code version.
const AGENT_SDK_FOLDER_NAME: &str = "claude-agent-sdk";

// The SDK's one file, as it is kept.
const SDK_FILE_NAME: &str = "sdk.mjs";

// The record is about 1.1 MB and a tarball up to 30 MB; each cap leaves room past that.
const RECORD_SIZE_CAP: usize = 32 * 1024 * 1024;
const TARBALL_SIZE_CAP: u64 = 32 * 1024 * 1024;

// Both reads hold one connection and stop on a read that stalls.
const IDLE_CONNECTIONS_PER_HOST: usize = 1;
const READ_TIMEOUT: Duration = Duration::from_mins(1);

// How long a refused fetch stands for a call before the call asks the registry again: past the
// minutes a paired release takes to come out after its Claude Code.
const REFUSAL_STANDS_FOR: Duration = Duration::from_mins(10);

/// The Agent SDK's file for each Claude Code version asked since the installed build last
/// reported a new one, fetched on a task of its own per version and kept in
/// `tools/claude-agent-sdk/<version>/`.
pub(crate) struct ClaudeAgentSdk {
    /// `tools/claude-agent-sdk/`, which holds one folder per Claude Code version.
    sdk_folder: PathBuf,
    /// The client the record and the tarballs are read through, built on the first download.
    client: Arc<OnceCell<Client>>,
    /// The registry's record of the SDK's releases.
    record_url: Url,
    /// Each version asked since the installed build last reported a new one, with its last fetch.
    fetches: Arc<Mutex<HashMap<Version, AgentSdkFetch>>>,
    /// The version folders a call runs on, which no sweep removes.
    holds: Arc<FolderHolds>,
}

// One version's fetch: where it stands, and its task, which ends with the table.
struct AgentSdkFetch {
    state: watch::Receiver<AgentSdkFetchState>,
    task: AbortOnDropHandle<()>,
}

// Where one fetch stands: a try in flight, the file, a refusal and when it came, a passing
// failure whose next try waits on the retry schedule, or one past the schedule's last try, which
// the next call or version read tries again.
enum AgentSdkFetchState {
    Fetching,
    Fetched(AgentSdkModule),
    Refused {
        failure: Arc<AgentSdkFetchError>,
        at: Instant,
    },
    Retrying(Arc<AgentSdkFetchError>),
    Stopped(Arc<AgentSdkFetchError>),
}

// What a fetch asked for finds of a refused fetch: kept for the fetch a version's read starts,
// which only readies the file, or, for a call, which needs it, fetched again once the refusal has
// stood its time.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettledRefusal {
    Kept,
    FetchedAgainOnceStood,
}

/// The version folder holding `sdk.mjs`, held against removal while any clone of the module
/// lives; a call runs bun in this folder and imports `sdk.mjs` from it by path.
#[derive(Clone, Debug)]
pub(crate) struct AgentSdkModule {
    /// The folder `sdk.mjs` is in.
    folder: PathBuf,
    /// The folder's hold, given back with the last clone.
    _hold: Arc<FolderHold>,
}

#[cfg(test)]
impl AgentSdkModule {
    /// The module at `folder`, as a test's stand-in bun runs in it.
    pub(crate) fn at(folder: PathBuf) -> Self {
        Arc::new(FolderHolds::default()).module_at(folder)
    }
}

/// Why a fetch of the Agent SDK's file failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentSdkFetchError {
    /// The client the record and the tarballs are read through could not be built.
    #[error("the Agent SDK's client could not be built")]
    Client(#[source] reqwest::Error),
    /// The registry's record could not be requested, or it answered something other than success.
    #[error("the Agent SDK's registry record could not be fetched")]
    Record(#[source] CheckedDownloadError),
    /// The record's body could not be read, or it passed its cap.
    #[error("the Agent SDK's registry record could not be read")]
    RecordBody(#[source] CappedBodyError),
    /// The record is not the registry's JSON.
    #[error("the Agent SDK's registry record could not be parsed")]
    RecordParse(#[source] serde_json::Error),
    /// No release names this Claude Code version.
    #[error("no Agent SDK release names Claude Code {claude_code_version}")]
    NoPairedRelease {
        /// The Claude Code version asked.
        claude_code_version: Version,
    },
    /// The paired release carries no SHA-512 its tarball can be checked by.
    #[error("the paired Agent SDK release carries no SHA-512 integrity")]
    Integrity,
    /// The paired release's tarball is not at the record's origin.
    #[error("the paired Agent SDK release's tarball is not at the registry's origin")]
    ForeignTarball,
    /// The tarball could not be downloaded or did not pass its check.
    #[error("the Agent SDK's tarball could not be downloaded")]
    Download(#[source] CleanupFailures<CheckedDownloadError, io::Error>),
    /// The version's folder could not be read, made or cleared.
    #[error("the Agent SDK's folder could not be prepared")]
    Folder(#[source] io::Error),
    /// The system gave no random bytes for a temporary file's name.
    #[error("a temporary file for the Agent SDK could not be named")]
    TemporaryName(#[source] getrandom::Error),
    /// The checked tarball's gzip or tar stream does not read.
    #[error("the Agent SDK's tarball could not be read")]
    Archive(#[source] io::Error),
    /// The tarball's tar reached its cap.
    #[error("the Agent SDK's tarball unpacks past {TAR_SIZE_CAP} bytes")]
    ArchiveTooLarge,
    /// The tarball's `package/sdk.mjs` is refused, for the reason it carries.
    #[error("the Agent SDK's tarball's package/sdk.mjs is refused: {0}")]
    EntryRefused(&'static str),
    /// The tarball holds no `package/sdk.mjs`.
    #[error("the Agent SDK's tarball holds no package/sdk.mjs")]
    MissingEntry,
    /// The file could not be made or written.
    #[error("the Agent SDK's file could not be unpacked")]
    Unpack(#[source] CleanupFailures<io::Error>),
    /// The installed entry could not be confirmed as a regular file.
    #[error("the Agent SDK's file could not be verified")]
    Check(#[source] io::Error),
    /// Publication or cleanup of the temporary file failed.
    #[error("the Agent SDK's file could not be named")]
    Publish(#[source] CleanupFailures<io::Error>),
    /// A blocking step ended without an answer.
    #[error("a step of the Agent SDK's fetch ended without an answer")]
    Task(#[source] tokio::task::JoinError),
    /// The fetch's task ended with no answer.
    #[error("the Agent SDK's fetch ended without an answer")]
    Ended,
}

// What one version's fetch task holds: no table, so its tasks keep none alive.
struct AgentSdkAttempt {
    client: Arc<OnceCell<Client>>,
    record_url: Url,
    sdk_folder: PathBuf,
    claude_code_version: Version,
    fetches: Weak<Mutex<HashMap<Version, AgentSdkFetch>>>,
    holds: Arc<FolderHolds>,
}

impl ClaudeAgentSdk {
    /// The SDK's files under `tools_folder`, fetched from the npm registry over `https` alone
    /// through a client built on the first download.
    pub(crate) fn for_registry(tools_folder: &Path) -> Self {
        let record_url =
            Url::parse(AGENT_SDK_RECORD_URL).expect("the registry's record address parses");
        Self::new(tools_folder, None, record_url)
    }

    /// The SDK's files under `tools_folder`, the record read from `record_url` and each tarball
    /// from the same origin, through `client`, else the registry's client built on the first
    /// download; nothing is fetched until a version is asked.
    pub(crate) fn new(tools_folder: &Path, client: Option<Client>, record_url: Url) -> Self {
        Self {
            sdk_folder: tools_folder.join(AGENT_SDK_FOLDER_NAME),
            client: Arc::new(OnceCell::new_with(client)),
            record_url,
            fetches: Arc::new(Mutex::new(HashMap::new())),
            holds: Arc::new(FolderHolds::default()),
        }
    }

    /// Starts the fetch for `claude_code_version`, the version the installed build reports, unless
    /// one is live, fetched it or was refused, and answers once it is started, without waiting on
    /// it; every other version's fetch is ended and dropped, since no call asks for it again. A
    /// refusal stands for the daemon's run here, so each read of the installed version does not
    /// fetch the record again for the same refusal.
    pub(crate) async fn start_fetch(&self, claude_code_version: &Version) {
        let mut fetches = self.fetches.lock().await;
        fetches.retain(|version, _| version == claude_code_version);
        drop(self.fetch_in(&mut fetches, claude_code_version, SettledRefusal::Kept));
    }

    /// The SDK's file for `claude_code_version`, held, from a live fetch, a new one, or the folder
    /// already holding it, waiting only while a try is in flight. A fetch whose retry schedule
    /// ran out is started again, and a refusal older than ten minutes is asked again. Fails with
    /// the fetch's refusal, at once with a passing failure while its next try waits on the retry
    /// schedule, which goes on in the background, and with `Ended` when the fetch's task ended
    /// unanswered, as a superseded version's does.
    pub(crate) async fn ensure_for(
        &self,
        claude_code_version: &Version,
    ) -> Result<AgentSdkModule, Arc<AgentSdkFetchError>> {
        let mut state = self.fetch_in(
            &mut *self.fetches.lock().await,
            claude_code_version,
            SettledRefusal::FetchedAgainOnceStood,
        );
        let mut settled = None;
        // A closed channel with no answer leaves `settled` empty.
        drop(
            state
                .wait_for(|state| {
                    settled = state.settled();
                    settled.is_some()
                })
                .await,
        );
        settled.unwrap_or_else(|| Err(Arc::new(AgentSdkFetchError::Ended)))
    }

    /// The SDK's file in the highest version folder that holds one, held, whichever Claude Code
    /// version asked for it, or `None` where no fetch has ever landed one; a folder named for no
    /// version is passed over. Fails when the folder of version folders cannot be read.
    pub(crate) async fn newest_held(&self) -> io::Result<Option<AgentSdkModule>> {
        let Some(mut entries) = tokio::fs::read_dir(&self.sdk_folder)
            .await
            .none_if_missing()?
        else {
            return Ok(None);
        };
        let mut held = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if let Some(version) = entry
                .file_name()
                .to_str()
                .and_then(|name| Version::parse(name).ok())
            {
                held.push((version, entry.path()));
            }
        }
        // Highest first; a folder a stopped fetch made before its file landed holds none.
        held.sort_unstable_by(|(left, _), (right, _)| right.cmp(left));
        for (_version, folder) in held {
            if let Some(module) = self.holds.hold(&folder).await? {
                return Ok(Some(module));
            }
        }
        Ok(None)
    }

    // The live fetch in `fetches` for `claude_code_version`, one that fetched it, a refused one
    // where `refusal` keeps it, or a new one in place of a failed one.
    fn fetch_in(
        &self,
        fetches: &mut HashMap<Version, AgentSdkFetch>,
        claude_code_version: &Version,
        refusal: SettledRefusal,
    ) -> watch::Receiver<AgentSdkFetchState> {
        if let Some(fetch) = fetches.get(claude_code_version)
            && (!fetch.task.is_finished()
                || match &*fetch.state.borrow() {
                    AgentSdkFetchState::Fetched(_) => true,
                    AgentSdkFetchState::Refused { at, .. } => match refusal {
                        SettledRefusal::Kept => true,
                        SettledRefusal::FetchedAgainOnceStood => at.elapsed() < REFUSAL_STANDS_FOR,
                    },
                    AgentSdkFetchState::Fetching
                    | AgentSdkFetchState::Retrying(_)
                    | AgentSdkFetchState::Stopped(_) => false,
                })
        {
            return fetch.state.clone();
        }
        let (sender, state) = watch::channel(AgentSdkFetchState::Fetching);
        let attempt = AgentSdkAttempt {
            client: Arc::clone(&self.client),
            record_url: self.record_url.clone(),
            sdk_folder: self.sdk_folder.clone(),
            claude_code_version: claude_code_version.clone(),
            fetches: Arc::downgrade(&self.fetches),
            holds: Arc::clone(&self.holds),
        };
        let task = AbortOnDropHandle::new(tokio::spawn(run_fetch(attempt, sender)));
        fetches.insert(
            claude_code_version.clone(),
            AgentSdkFetch {
                state: state.clone(),
                task,
            },
        );
        state
    }
}

impl AgentSdkFetchState {
    // The fetch's answer once it has one.
    fn settled(&self) -> Option<Result<AgentSdkModule, Arc<AgentSdkFetchError>>> {
        match self {
            Self::Fetching => None,
            Self::Fetched(module) => Some(Ok(module.clone())),
            Self::Refused { failure, .. } | Self::Retrying(failure) | Self::Stopped(failure) => {
                Some(Err(Arc::clone(failure)))
            }
        }
    }
}

impl AgentSdkFetchError {
    // Fetching the same bytes again cannot fix a refused record or tarball, an occupied
    // module name with the wrong type, or a volume without exclusive publication.
    fn is_passing(&self) -> bool {
        match self {
            Self::Record(failure) => failure.is_passing(),
            Self::RecordBody(failure) => match failure {
                CappedBodyError::Read(_) => true,
                CappedBodyError::TooLarge { .. } => false,
            },
            Self::Download(failure) => failure.original().is_passing(),
            Self::Check(error) => error.kind() != io::ErrorKind::InvalidData,
            Self::Publish(error) => error.original().kind() != io::ErrorKind::Unsupported,
            Self::Folder(_) | Self::TemporaryName(_) | Self::Unpack(_) => true,
            Self::Client(_)
            | Self::RecordParse(_)
            | Self::NoPairedRelease { .. }
            | Self::Integrity
            | Self::ForeignTarball
            | Self::Archive(_)
            | Self::ArchiveTooLarge
            | Self::EntryRefused(_)
            | Self::MissingEntry
            | Self::Task(_)
            | Self::Ended => false,
        }
    }
}

// Runs tries until one answers, is refused or the bounded retry schedule runs out, waiting on the
// schedule after each passing failure, which a call asking meanwhile is answered with; past its
// last try the next call or version read starts the schedule again.
async fn run_fetch(attempt: AgentSdkAttempt, state: watch::Sender<AgentSdkFetchState>) {
    let mut waits = RETRY_WAITS.iter();
    loop {
        let failure = match attempt.fetch().await {
            Ok(module) => {
                state.send_replace(AgentSdkFetchState::Fetched(module));
                return;
            }
            Err(failure) => failure,
        };
        if !failure.is_passing() {
            tracing::error!(
                error = &failure as &(dyn Error + 'static),
                claude_code_version = %attempt.claude_code_version,
                "the Agent SDK's fetch was refused"
            );
            state.send_replace(AgentSdkFetchState::Refused {
                failure: Arc::new(failure),
                at: Instant::now(),
            });
            return;
        }
        let Some(wait) = waits.next() else {
            tracing::warn!(
                error = &failure as &(dyn Error + 'static),
                claude_code_version = %attempt.claude_code_version,
                "the Agent SDK's fetch failed on every try; the next call tries again"
            );
            state.send_replace(AgentSdkFetchState::Stopped(Arc::new(failure)));
            return;
        };
        tracing::warn!(
            error = &failure as &(dyn Error + 'static),
            claude_code_version = %attempt.claude_code_version,
            "the Agent SDK's fetch failed and will be tried again"
        );
        state.send_replace(AgentSdkFetchState::Retrying(Arc::new(failure)));
        tokio::time::sleep(*wait).await;
        state.send_replace(AgentSdkFetchState::Fetching);
    }
}

impl AgentSdkAttempt {
    // One try: what a stopped try left goes, a file already in place answers with no request,
    // and otherwise the paired release's tarball is downloaded, checked and its file unpacked and
    // named; the file is held, then every version folder neither asked for nor held goes.
    async fn fetch(&self) -> Result<AgentSdkModule, AgentSdkFetchError> {
        let folder = self.sdk_folder.join(self.claude_code_version.to_string());
        remove_temporary_files(&folder)
            .await
            .map_err(AgentSdkFetchError::Folder)?;
        let module = if let Some(module) = self.hold(&folder).await? {
            module
        } else {
            self.download(&folder, &folder.join(SDK_FILE_NAME)).await?;
            // Check the winning entry under the same lock as a sweep of old versions.
            self.hold(&folder)
                .await?
                .ok_or_else(|| AgentSdkFetchError::Check(io::ErrorKind::NotFound.into()))?
        };
        self.remove_unasked_versions().await?;
        Ok(module)
    }

    // The file in `folder`, held, where it is there.
    async fn hold(&self, folder: &Path) -> Result<Option<AgentSdkModule>, AgentSdkFetchError> {
        self.holds
            .hold(folder)
            .await
            .map_err(AgentSdkFetchError::Check)
    }

    // Reads the record, downloads the paired release's tarball into `folder` and names its
    // `package/sdk.mjs` `sdk_file`.
    async fn download(&self, folder: &Path, sdk_file: &Path) -> Result<(), AgentSdkFetchError> {
        let client = self.client().await?;
        let response = client
            .get(self.record_url.clone())
            .send()
            .await
            .map_err(|error| {
                AgentSdkFetchError::Record(CheckedDownloadError::Request(error.without_url()))
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(AgentSdkFetchError::Record(CheckedDownloadError::Status(
                status,
            )));
        }
        let body = read_capped_body(response, RECORD_SIZE_CAP)
            .await
            .map_err(AgentSdkFetchError::RecordBody)?;
        let release = {
            let (version, record_url) = (self.claude_code_version.clone(), self.record_url.clone());
            tokio::task::spawn_blocking(move || choose_release(&body, &version, &record_url))
                .await
                .map_err(AgentSdkFetchError::Task)??
        };
        tokio::fs::create_dir_all(folder)
            .await
            .map_err(AgentSdkFetchError::Folder)?;
        let name = |extension| {
            temporary_file_name(extension)
                .map(|name| folder.join(name))
                .map_err(AgentSdkFetchError::TemporaryName)
        };
        let (tarball, unpacked) = (name(".tgz")?, name("")?);
        download_checked(
            &client,
            release.tarball_url.as_str(),
            &ExpectedDigest::Sha512(release.digest),
            TARBALL_SIZE_CAP,
            &tarball,
        )
        .await
        .map_err(AgentSdkFetchError::Download)?;
        let taken = {
            let (tarball, unpacked) = (tarball.clone(), unpacked.clone());
            tokio::task::spawn_blocking(move || take_sdk_file(&tarball, &unpacked)).await
        };
        tokio::fs::remove_file(&tarball)
            .await
            .none_if_missing()
            .map_err(AgentSdkFetchError::Folder)?;
        taken.map_err(AgentSdkFetchError::Task)??;
        // Another fetch's file already named answers as this one's.
        publish_without_replacing(&unpacked, sdk_file)
            .await
            .map_err(AgentSdkFetchError::Publish)?;
        Ok(())
    }

    // The client the record and the tarballs are read through, the registry's built off the async
    // workers on first use, since building it reads the system's certificate store.
    async fn client(&self) -> Result<Client, AgentSdkFetchError> {
        let built = self.client.get_or_try_init(|| async {
            tokio::task::spawn_blocking(|| {
                outbound_client_builder(IDLE_CONNECTIONS_PER_HOST)
                    .https_only(true)
                    .redirect(Policy::none())
                    .read_timeout(READ_TIMEOUT)
                    .build()
            })
            .await
            .map_err(AgentSdkFetchError::Task)?
            .map_err(AgentSdkFetchError::Client)
        });
        built.await.cloned()
    }

    // Removes every version folder whose version is not in the table and that no call holds. The
    // table is let go once its keys are read, so no fetch's start waits out the removals; a
    // version asked meanwhile is held before its fetch answers, so it is kept or fetched again.
    async fn remove_unasked_versions(&self) -> Result<(), AgentSdkFetchError> {
        let Some(fetches) = self.fetches.upgrade() else {
            return Ok(());
        };
        let asked: Vec<String> = fetches
            .lock()
            .await
            .keys()
            .map(Version::to_string)
            .collect();
        self.holds
            .remove_unheld(&self.sdk_folder, &asked)
            .await
            .map_err(AgentSdkFetchError::Folder)
    }
}

#[cfg(test)]
mod tests;
