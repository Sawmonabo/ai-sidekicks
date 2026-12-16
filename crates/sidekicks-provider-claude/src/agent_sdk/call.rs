//! One call of the Agent SDK under bun: what it waits on, the installed Claude Code's version, the
//! SDK's file fetched for it, or for a delete the newest one held where that cannot be had, and
//! bun, all within one bound, and its run, a constant script with every input an argument, against
//! one Claude Code config folder, a refusal read in the SDK's own words.

use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use semver::Version;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::driver::DriverServices;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::port::bun_program::{BunProgram, BunUnavailable};
use sidekicks_provider::program_run::{ProgramRunRequest, run_program_to_end};
use sidekicks_provider::spawn_environment::remove_environment_prefixes;
use sidekicks_std::child_run::ChildRunError;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::port_registration::{PortRegistration, PortRegistrationError};
use sidekicks_store::data_folder::tools_folder;
use tokio::sync::{OnceCell, watch};
use tokio::time::{Instant, timeout_at};
use tokio_util::task::TaskTracker;

use super::{AgentSdkFetchError, AgentSdkModule, ClaudeAgentSdk, SDK_FILE_NAME};

/// A call's constant script: `body` runs with `sdk`, the SDK's module, and `inputs`, the call's
/// arguments after the SDK's file and the config folder, so no input is ever read as code. The
/// config folder is set as Claude Code's before the SDK loads, and the SDK is imported by file URL,
/// since an absolute Windows path is no module specifier. A refusal exits 1 with its message alone
/// on standard error.
macro_rules! agent_sdk_script {
    ($body:literal) => {
        concat!(
            "try { const [sdkFile, configFolder, ...inputs] = process.argv.slice(1); ",
            "process.env.CLAUDE_CONFIG_DIR = configFolder; ",
            r#"const { pathToFileURL } = await import("node:url"); "#,
            "const sdk = await import(pathToFileURL(sdkFile).href); ",
            $body,
            " } catch (error) { process.stderr.write(String(error?.message ?? error)); ",
            "process.exit(1); }",
        )
    };
}

pub(crate) use agent_sdk_script;

/// How long a call that reads no large file may run: it answers in well under a second, and a hung
/// bun is still ended.
pub(crate) const AGENT_SDK_CALL_DEADLINE: Duration = Duration::from_secs(60);

// The SDK reads a whole conversation file; this allows several times its read rate on a busy
// machine, so no healthy read of a large conversation is cut.
const DEADLINE_PER_CONVERSATION_MIB: Duration = Duration::from_millis(500);

// How long a call waits for the installed version, the SDK's file and bun together: as long as the
// capability read at the daemon's start, which reports the version, may itself take.
const AGENT_SDK_READY_BOUND: Duration = Duration::from_mins(2);

/// How much a call that answers a short line may write: a refusal is one message.
pub(crate) const AGENT_SDK_CALL_OUTPUT_BOUND: usize = 64 * 1024;

// A call needs no bun or Node setting of the person's, and such settings run code, connect out to
// a debugger or write a cache.
const WITHHELD_PREFIXES: &[&str] = &["BUN_", "NODE_"];

// Turned off, so importing the SDK's file writes no transpiler cache in the home.
const TRANSPILER_CACHE_VARIABLE: &str = "BUN_RUNTIME_TRANSPILER_CACHE_PATH";
const TRANSPILER_CACHE_OFF: &str = "0";

// The folder of the daemon's data folder that holds each fork's own config folder while it runs.
const FORKS_FOLDER_NAME: &str = "claude-forks";

/// The Agent SDK as the driver calls it: the SDK's file fetched for the installed Claude Code
/// version the driver's own reads report, and the daemon's bun.
pub(crate) struct ClaudeAgentSdkCalls {
    // The SDK's files.
    sdk: ClaudeAgentSdk,
    // The daemon's bun, registered after the drivers are built.
    bun_program: Arc<PortRegistration<Arc<dyn BunProgram>>>,
    // How the installed build's last version read ended: `None` before any read has.
    installed_version: watch::Sender<Option<InstalledVersion>>,
    // The folder each fork makes its own config folder in.
    forks_folder: PathBuf,
    // Set once the folders a stopped daemon's forks left there are removed.
    left_forks_removed: OnceCell<()>,
}

// How a read of the installed build's version ended: the version, its text where it holds no
// semantic version, or why the read failed.
#[derive(Clone)]
enum InstalledVersion {
    Parsed(Version),
    Unparsed(String),
    Unread(Arc<InstalledVersionReadError>),
}

/// Why the installed build's last version read failed: the read's own failure, with its causes.
#[derive(Debug, thiserror::Error)]
#[error("{description}")]
pub(crate) struct InstalledVersionReadError {
    /// The read's failure and each of its causes, in their own words.
    description: String,
}

/// What a call runs on: bun and the SDK's file, for the installed Claude Code version or the
/// newest one held, its folder kept from removal while this lives.
pub(crate) struct AgentSdkReady {
    /// bun's path.
    pub(crate) bun: PathBuf,
    /// The SDK's version folder.
    pub(crate) module: AgentSdkModule,
}

/// One call of the SDK: its script, the config folder it runs against, its inputs, the
/// environment bun runs in and how long it may run.
pub(crate) struct AgentSdkCall {
    /// The call's constant script, made by `agent_sdk_script!`.
    pub(crate) script: &'static str,
    /// The Claude Code config folder the SDK reads and writes.
    pub(crate) config_folder: PathBuf,
    /// The call's inputs, in the order its script reads them.
    pub(crate) inputs: Vec<OsString>,
    /// The environment bun runs in; the run takes every bun and Node setting out of it.
    pub(crate) environment: Vec<(String, String)>,
    /// How long bun may run before its processes are ended.
    pub(crate) deadline: Duration,
    /// How many bytes bun may write on each of its outputs before the run fails.
    pub(crate) output_bound: usize,
}

/// Why bun or the SDK's file was not ready for a call.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentSdkReadyError {
    /// Claude Code reported a version no SDK release can name.
    #[error("Claude Code reported its version as {raw_version}, which holds no semantic version")]
    UnparsedVersion {
        /// The version text as Claude Code reported it.
        raw_version: String,
    },
    /// The SDK's fetch for the installed version was refused, or its last try failed and the next
    /// waits on the retry schedule.
    #[error("the Agent SDK's file could not be fetched")]
    Fetch(#[source] Arc<AgentSdkFetchError>),
    /// The daemon has not registered its bun yet.
    #[error("the daemon's bun is not registered")]
    BunUnregistered(#[source] PortRegistrationError),
    /// bun's install was refused.
    #[error("bun could not be installed")]
    Bun(#[source] BunUnavailable),
    /// The installed build's last version read failed: the build was not found or did not answer.
    #[error("Claude Code's version could not be read")]
    VersionReadFailed(#[source] Arc<InstalledVersionReadError>),
    /// No read of the installed build ended within the bound, as at the daemon's start.
    #[error("Claude Code's version was not read within {} s", AGENT_SDK_READY_BOUND.as_secs())]
    VersionUnread,
    /// The SDK's file was not fetched within the bound.
    #[error("the Agent SDK's file was not fetched within {} s", AGENT_SDK_READY_BOUND.as_secs())]
    FetchUnfinished,
    /// bun was not installed within the bound.
    #[error("bun was not installed within {} s", AGENT_SDK_READY_BOUND.as_secs())]
    BunUnfinished,
}

/// Why a call's run answered nothing.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentSdkRunError {
    /// bun could not be started, its output could not be read or passed its bound, or it did not
    /// exit within the call's deadline.
    #[error("the Agent SDK's call did not run to its end")]
    Run(#[source] ChildRunError),
    /// bun exited with a failure; `message` is its standard error, the SDK's refusal.
    #[error("the Agent SDK refused the call: {message}")]
    Refused {
        /// What bun wrote on standard error, read as UTF-8 with replacement.
        message: String,
    },
}

impl ClaudeAgentSdkCalls {
    /// The SDK fetched from the npm registry into the daemon's tools folder, and the bun the
    /// daemon registers among `services`' ports; nothing is fetched until a version is noted, and
    /// nothing is read until then either.
    pub(crate) fn new(services: &DriverServices) -> Self {
        Self {
            sdk: ClaudeAgentSdk::for_registry(&tools_folder(&services.data_folder)),
            bun_program: Arc::clone(&services.ports.bun_program),
            installed_version: watch::Sender::new(None),
            forks_folder: services.data_folder.join(FORKS_FOLDER_NAME),
            left_forks_removed: OnceCell::new(),
        }
    }

    /// The path of the own config folder of a fork of `session_id`'s conversation, one at a time
    /// per session, in a folder of the daemon's that holds only forks' folders, free of any folder
    /// an earlier fork of the session left. The first call removes every folder a daemon stopped
    /// mid-fork left there, each a whole copy of a conversation, before any fork runs. Fails as a
    /// folder cannot be cleared or made.
    pub(crate) async fn fork_work_folder(&self, session_id: SessionId) -> io::Result<PathBuf> {
        let forks_folder = &self.forks_folder;
        self.left_forks_removed
            .get_or_try_init(|| async {
                remove_left_folder(forks_folder).await?;
                tokio::fs::create_dir_all(forks_folder).await
            })
            .await?;
        let work_folder = forks_folder.join(session_id.to_string());
        remove_left_folder(&work_folder).await?;
        Ok(work_folder)
    }

    /// Notes the version the installed build reported to one of the driver's reads, and starts the
    /// fetch of the SDK's file for it without waiting on it.
    pub(crate) async fn note_installed_version(&self, report: &DriverCliVersionReport) {
        let version = match report
            .parsed_version
            .as_deref()
            .and_then(|parsed| Version::parse(parsed).ok())
        {
            Some(version) => {
                self.sdk.start_fetch(&version).await;
                InstalledVersion::Parsed(version)
            }
            None => InstalledVersion::Unparsed(report.raw_version.clone()),
        };
        self.installed_version.send_replace(Some(version));
    }

    /// Notes that one of the driver's reads of the installed build's version failed, `failure`
    /// saying why, so a call does not wait on the version until a later read reports one. A
    /// version already parsed is kept, since its SDK still serves a call though one read failed.
    pub(crate) fn note_version_read_failure(&self, failure: &(dyn Error + 'static)) {
        let failure = Arc::new(InstalledVersionReadError {
            description: describe_error(failure),
        });
        self.installed_version.send_if_modified(|installed| {
            if matches!(installed, Some(InstalledVersion::Parsed(_))) {
                return false;
            }
            *installed = Some(InstalledVersion::Unread(failure));
            true
        });
    }

    /// Waits up to two minutes for bun and the SDK matching the installed Claude Code. A read
    /// or fork fails if either is unavailable, even when another SDK version is on disk.
    pub(crate) async fn ready(&self) -> Result<AgentSdkReady, AgentSdkReadyError> {
        let deadline = Instant::now() + AGENT_SDK_READY_BOUND;
        self.ready_with_module(deadline, self.installed_version_module(deadline))
            .await
    }

    /// bun and the SDK's file a delete runs on, all waited for within one bound of two minutes:
    /// the file for the installed version, the version waited for only until the first read of it,
    /// at the daemon's start or a session's start, ends, and the file only while a try of its
    /// fetch is in flight. Where that file cannot be had, the version unread or holding no
    /// semantic version, or its fetch failed or unfinished at the bound, the newest file the daemon
    /// already holds answers instead. Fails with why the installed version's file cannot be had
    /// where none was ever fetched, at once as bun's install was refused or bun is not registered,
    /// and with bun's step once the bound passes.
    pub(crate) async fn ready_for_delete(&self) -> Result<AgentSdkReady, AgentSdkReadyError> {
        let deadline = Instant::now() + AGENT_SDK_READY_BOUND;
        let module = async {
            let unpaired = match self.installed_version_module(deadline).await {
                Ok(module) => return Ok(module),
                Err(unpaired) => unpaired,
            };
            match self.sdk.newest_held().await {
                Ok(Some(module)) => {
                    tracing::warn!(
                        error = &unpaired as &(dyn Error + 'static),
                        "the Agent SDK's file for the installed Claude Code cannot be had, so the \
                         delete runs on the newest one held"
                    );
                    Ok(module)
                }
                Ok(None) => Err(unpaired),
                Err(listing) => {
                    tracing::warn!(
                        error = &listing as &(dyn Error + 'static),
                        "the Agent SDK's files held could not be listed"
                    );
                    Err(unpaired)
                }
            }
        };
        self.ready_with_module(deadline, module).await
    }

    async fn ready_with_module(
        &self,
        deadline: Instant,
        module: impl Future<Output = Result<AgentSdkModule, AgentSdkReadyError>>,
    ) -> Result<AgentSdkReady, AgentSdkReadyError> {
        let bun_program = self
            .bun_program
            .require_port()
            .map_err(AgentSdkReadyError::BunUnregistered)?;
        let bun = async {
            match timeout_at(deadline, bun_program.bun_program()).await {
                Ok(installed) => installed.map_err(AgentSdkReadyError::Bun),
                Err(_elapsed) => Err(AgentSdkReadyError::BunUnfinished),
            }
        };
        // Waited for together, so either one's refusal answers at once.
        let (module, bun) = tokio::try_join!(module, bun)?;
        Ok(AgentSdkReady { bun, module })
    }

    // The SDK's file for the installed version, waited for until `deadline`: the version until a
    // read of it has ended, the file while a try of its fetch is in flight.
    async fn installed_version_module(
        &self,
        deadline: Instant,
    ) -> Result<AgentSdkModule, AgentSdkReadyError> {
        let version = match timeout_at(deadline, self.wait_for_installed_version()).await {
            Ok(version) => version?,
            Err(_elapsed) => return Err(AgentSdkReadyError::VersionUnread),
        };
        match timeout_at(deadline, self.sdk.ensure_for(&version)).await {
            Ok(fetched) => fetched.map_err(AgentSdkReadyError::Fetch),
            Err(_elapsed) => Err(AgentSdkReadyError::FetchUnfinished),
        }
    }

    // The installed build's version once a read of it has ended, or how the last read failed.
    async fn wait_for_installed_version(&self) -> Result<Version, AgentSdkReadyError> {
        let mut versions = self.installed_version.subscribe();
        let noted = versions
            .wait_for(Option::is_some)
            .await
            .expect("the calls hold the version's sender")
            .clone();
        match noted.expect("the wait ends on a noted read") {
            InstalledVersion::Parsed(version) => Ok(version),
            InstalledVersion::Unparsed(raw_version) => {
                Err(AgentSdkReadyError::UnparsedVersion { raw_version })
            }
            InstalledVersion::Unread(failure) => {
                Err(AgentSdkReadyError::VersionReadFailed(failure))
            }
        }
    }
}

/// How long a call that reads a whole conversation file of `file_bytes` may run: a call's own
/// deadline and an allowance for each MiB of the file, a part MiB counted whole.
pub(crate) fn conversation_read_deadline(file_bytes: u64) -> Duration {
    let mebibytes = u32::try_from(file_bytes.div_ceil(1024 * 1024)).unwrap_or(u32::MAX);
    AGENT_SDK_CALL_DEADLINE.saturating_add(DEADLINE_PER_CONVERSATION_MIB.saturating_mul(mebibytes))
}

/// What `call`'s script wrote on standard output, run under the bun at `bun` on the SDK in
/// `module`, answered once every process the run started has ended, so none writes after. The
/// processes of a failed run are ended on a task `tree_ends` tracks, which a caller that drops this
/// future waits on itself. Fails as bun does not run to its end within the call's deadline, and
/// with the SDK's refusal as bun exits with a failure.
pub(crate) async fn run_agent_sdk_call(
    spawner: &Spawner,
    bun: &Path,
    module: &AgentSdkModule,
    call: AgentSdkCall,
    tree_ends: &TaskTracker,
) -> Result<Vec<u8>, AgentSdkRunError> {
    let (deadline, output_bound) = (call.deadline, call.output_bound);
    let run = agent_sdk_run_request(bun, module, call);
    let output = run_program_to_end(spawner, run, deadline, output_bound, Some(tree_ends)).await;
    tree_ends.close();
    tree_ends.wait().await;
    let output = output.map_err(AgentSdkRunError::Run)?;
    if !output.status.success() {
        return Err(AgentSdkRunError::Refused {
            message: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(output.stdout)
}

// bun with every input an argument after `--`, the SDK's file and the config folder first, run in
// the SDK's own folder, which holds no `bunfig.toml` or `.env`, with every bun and Node setting
// withheld and the transpiler cache off.
pub(super) fn agent_sdk_run_request(
    bun: &Path,
    module: &AgentSdkModule,
    call: AgentSdkCall,
) -> ProgramRunRequest {
    let mut environment = call.environment;
    remove_environment_prefixes(&mut environment, WITHHELD_PREFIXES, PathRules::NATIVE);
    environment.push((
        TRANSPILER_CACHE_VARIABLE.to_owned(),
        TRANSPILER_CACHE_OFF.to_owned(),
    ));
    // The two arguments bun may drop a `--` in place of are absolute paths, never read as options.
    let mut arguments: Vec<OsString> = vec![
        "--no-env-file".into(),
        "--no-install".into(),
        "-e".into(),
        call.script.into(),
        "--".into(),
        module.folder.join(SDK_FILE_NAME).into_os_string(),
        call.config_folder.into_os_string(),
    ];
    arguments.extend(call.inputs);
    ProgramRunRequest {
        program: bun.to_path_buf(),
        arguments,
        environment,
        working_folder: Some(module.folder.clone()),
    }
}

// Removes `folder` and all it holds, where a fork left it; an absent folder is no failure.
async fn remove_left_folder(folder: &Path) -> io::Result<()> {
    match tokio::fs::remove_dir_all(folder).await {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        Ok(()) | Err(_) => Ok(()),
    }
}
