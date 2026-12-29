//! Ask the selected Codex installation for hook identities without opening a conversation.
//! A conversation could start servers and run start or end hooks, even without a turn.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::error_causes::provider_setup_refusal;
use sidekicks_provider::spawned_version::SpawnedProviderVersionReading;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use super::{HookIdentity, HookRows, effective_matcher, list_failure, read_identities, refusal};
use crate::DESCRIPTOR;
use crate::account::CODEX_EPHEMERAL_CREDENTIAL_STORE;
use crate::service::command_line::{
    CodexServiceCommandLineInput, compose_codex_service_arguments, write_config_override,
};
use crate::service::home::CodexServiceKind;
use crate::service::hook_listing::{
    CodexHookListTarget, HooksListReply, SESSION_FLAGS_HOOK_SOURCE, list_hooks,
};
use crate::service::process::{
    CodexListener, LaunchFolders, ManagedCodexService, ServiceLaunchCheck, UnconfirmedLaunch,
};
use crate::service::supervisor::connection_events::DetachedConnectionEvents;
use crate::service::supervisor::start::{ManagedSocket, compose_codex_native_launch, launch_child};
use crate::service::supervisor::{CodexService, CodexServiceDependencies, SERVICE_STOP_GRACE};
use crate::service::telemetry_switches::exporters_off_overrides;
use crate::session::errors::CodexError;
use crate::thread::settings::hook_rows::{CodexHookRow, compose_codex_hooks_config};
use crate::transport::connection::{CodexConnectionHandlers, open_codex_connection};
use crate::transport::socket::{CodexDial, dial_service};
use crate::version::CODEX_CLIENT_NAME;

/// Keep the ordinary set warm alongside a few recent side questions and agent definitions.
const CACHE_SIZE: usize = 8;

/// No other caller can reuse a result until the scratch child and its home are gone.
#[derive(Default)]
pub(in crate::service) struct HookCache {
    state: Arc<Mutex<HookReads>>,
    retiring: CancellationToken,
}

#[derive(Default)]
struct HookReads {
    sets: VecDeque<Arc<HookRows>>,
    pending: Option<PrivateRead>,
}

// A later read must retry the same receipt before starting a new child.
struct PrivateRead {
    home: Option<ReadFolder>,
    process: Option<HookProcess>,
    retiring: CancellationToken,
}

enum HookProcess {
    Unconfirmed(UnconfirmedLaunch),
    Started(ManagedCodexService),
}

// A private listing can echo hook commands and settings. Keep only the process status
// in the failure chain, never the output tail or the contents of an unreadable reply.
#[derive(Debug, thiserror::Error)]
enum HookReadEnd {
    #[error("the private Codex hook check exited with code {0}")]
    Code(i64),
    #[error("the private Codex hook check ended on {0}")]
    Signal(String),
    #[error("the private Codex hook check stopped after {0} seconds of silence")]
    Silent(u64),
    #[error("the private Codex hook check's exit was unreadable ({0:?})")]
    Unreadable(std::io::ErrorKind),
}

impl HookCache {
    /// A new launch can resolve a different build at the same command.
    pub(in crate::service) async fn clear(&self) {
        self.state.lock().await.sets.clear();
    }

    /// Stop admission and wait for any active read, retrying its exact receipt even
    /// if the caller left. A timed-out or unconfirmed stop remains pending.
    pub(in crate::service) async fn retire(&self, bound: Duration) -> Result<(), CodexError> {
        self.retiring.cancel();
        timeout(bound, async {
            let mut reads = self.state.lock().await;
            reads.sets.clear();
            reads.finish(bound).await
        })
        .await
        .map_err(|error| failed("The private Codex hook read did not stop.", error))?
    }

    /// The scripted connection's answers come from the test service in place of a real build.
    #[cfg(test)]
    pub(in crate::service) fn seed(&self, reply: &crate::service::hook_listing::HooksListReply) {
        let rows = crate::thread::settings::hook_rows::codex_daemon_hook_rows();
        let identities =
            read_identities(reply, SESSION_FLAGS_HOOK_SOURCE, &rows).expect("scripted identities");
        self.state
            .try_lock()
            .expect("a new service")
            .sets
            .push_back(Arc::new(HookRows { rows, identities }));
    }
}

/// Read the identities once per declaration set and launch. Failure grants no trust.
pub(super) async fn discover(
    service: &CodexService,
    rows: Vec<CodexHookRow>,
    private: bool,
) -> Result<Arc<HookRows>, CodexError> {
    if rows.is_empty() {
        return Ok(Arc::default());
    }
    let dependencies = service.dependencies();
    // Canceled waiters must not leave work queued behind another read.
    let mut reads = timeout(
        dependencies.startup_timeout,
        Arc::clone(&service.hook_identities.state).lock_owned(),
    )
    .await
    .map_err(|error| failed("Codex is still checking the previous hooks.", error))?;
    reads.finish(dependencies.startup_timeout).await?;
    let retiring = service.hook_identities.retiring.clone();
    if retiring.is_cancelled() {
        return Err(refusal("The Codex service is shutting down."));
    }
    if let Some(found) = reads.sets.iter().find(|set| set.rows == rows) {
        return Ok(Arc::clone(found));
    }
    let build = service.version_reading();
    let mut source = dependencies.clone();
    if let Some(guest) = &mut source.guest {
        Arc::make_mut(guest).require_running();
    }
    // Keep ownership across cancellation. A dropped start must neither race another child
    // nor delete its working files before the child stops.
    let worker = dependencies.tasks.spawn(async move {
        let identities = read(
            &mut reads,
            &source,
            build.as_ref(),
            &rows,
            private,
            retiring,
        )
        .await?;
        let set = Arc::new(HookRows { rows, identities });
        reads.sets.truncate(CACHE_SIZE - 1);
        reads.sets.push_front(Arc::clone(&set));
        Ok(set)
    });
    timeout(dependencies.startup_timeout, worker)
        .await
        .map_err(|error| failed("Codex took too long to verify the hooks.", error))?
        .map_err(|error| failed("The Codex hook read ended early.", error))?
}

impl HookReads {
    async fn finish(&mut self, bound: Duration) -> Result<(), CodexError> {
        let Some(read) = &self.pending else {
            return Ok(());
        };
        let home = read.home.as_ref().expect("the read owns its private home");
        // Keep the original owner in the cache on any unconfirmed stop.
        if let Some(process) = &read.process {
            process.stop(home, bound).await?;
        }
        // Recheck the declared inputs after the child's last chance to change them.
        let verified = home.verify().await;
        let mut read = self
            .pending
            .take()
            .expect("the read held its home through stop");
        let home = read
            .home
            .take()
            .expect("only a confirmed stop removes the home");
        home.try_remove().await.map_err(CodexError::Driver)?;
        verified.map_err(CodexError::Driver)
    }
}

impl HookProcess {
    async fn stop(&self, home: &ReadFolder, bound: Duration) -> Result<(), CodexError> {
        let receipt = match self {
            Self::Unconfirmed(pending) => timeout(bound, pending.settle()).await,
            Self::Started(child) => {
                let ended = match child.stop_until(Instant::now() + SERVICE_STOP_GRACE).await {
                    Some(ended) => ended,
                    None => timeout(bound, child.exited()).await.map_err(|error| {
                        failed("The private Codex hook read did not stop.", error)
                    })?,
                };
                let Err(error) = ended else {
                    return Ok(());
                };
                // Only the original guest owner can confirm reap after a lost exit stream.
                if !matches!(child.listener(), CodexListener::Guest(_)) {
                    return Err(failed(
                        "The private Codex hook read could not finish.",
                        error,
                    ));
                }
                tracing::warn!(
                    kind = ?error.kind(),
                    "the guest hook read lost its exit reply"
                );
                let pending = UnconfirmedLaunch::Guest(Some(home.selection()));
                timeout(bound, pending.settle()).await
            }
        };
        receipt
            .map_err(|error| failed("The private Codex hook read did not stop.", error))?
            .map_err(|error| failed("The private Codex hook read could not finish.", error))
    }
}

impl Drop for PrivateRead {
    fn drop(&mut self) {
        // Dropping the service without a receipt is never authority to remove its home.
        if let Some(home) = self.home.take() {
            home.leave_unremoved();
        }
    }
}

async fn read(
    reads: &mut HookReads,
    dependencies: &CodexServiceDependencies,
    build: Option<&SpawnedProviderVersionReading>,
    rows: &[CodexHookRow],
    private: bool,
    retiring: CancellationToken,
) -> Result<Vec<HookIdentity>, CodexError> {
    let folders = &[DESCRIPTOR.id, "hooks"];
    let data = &dependencies.data_folder;
    let guest = dependencies
        .guest
        .as_deref()
        .map(|home| (home, &dependencies.spawner));
    let folder = if private {
        for row in rows {
            let _matcher = effective_matcher(row)?;
        }
        let file = serde_json::to_vec(&json!({"hooks": compose_codex_hooks_config(rows)}))
            .expect("a hook declaration is JSON");
        ReadFolder::create_with_hooks(data, guest, folders, file).await
    } else {
        ReadFolder::create(data, guest, folders).await
    }
    .map_err(CodexError::Driver)?;
    let mut scratch = PrivateRead {
        home: Some(folder),
        process: None,
        retiring,
    };
    let result = read_on_folder(dependencies, build, rows, private, &mut scratch).await;
    reads.pending = Some(scratch);
    reads.finish(dependencies.startup_timeout).await?;
    result
}

// The source affects the position key, while Codex hashes the declaration independently.
// For private input, ask for both in the same listing. Harmless commands reserve the exact
// event and group positions on the flags layer. Only the private file's hashes are used.
// Neither a marker's hash nor a file's key is ever granted trust.
async fn read_on_folder(
    dependencies: &CodexServiceDependencies,
    build: Option<&SpawnedProviderVersionReading>,
    rows: &[CodexHookRow],
    private: bool,
    scratch: &mut PrivateRead,
) -> Result<Vec<HookIdentity>, CodexError> {
    let markers;
    let flags = if private {
        markers = rows
            .iter()
            .enumerate()
            .map(|(index, row)| CodexHookRow {
                event: row.event.clone(),
                matcher: None,
                handler: Map::from_iter([
                    ("type".to_owned(), Value::from("command")),
                    ("command".to_owned(), Value::from(format!("echo {index}"))),
                ]),
            })
            .collect::<Vec<_>>();
        markers.as_slice()
    } else {
        rows
    };
    let mut overrides = exporters_off_overrides();
    overrides.extend([
        CODEX_EPHEMERAL_CREDENTIAL_STORE.to_owned(),
        "analytics.enabled=false".to_owned(),
        "feedback.enabled=false".to_owned(),
        "features.plugins=false".to_owned(),
        "features.shell_snapshot=false".to_owned(),
        "features.apps=false".to_owned(),
        "features.memories=false".to_owned(),
        write_config_override("hooks", &Value::Object(compose_codex_hooks_config(flags)))?,
    ]);
    let reply = list_privately(dependencies, build, scratch, overrides).await?;
    let mut identities = read_identities(&reply, SESSION_FLAGS_HOOK_SOURCE, flags)?;
    if private {
        let declarations = read_identities(&reply, "user", rows)?;
        for (slot, declaration) in identities.iter_mut().zip(declarations) {
            slot.hash = declaration.hash;
            slot.command = declaration.command;
        }
    }
    Ok(identities)
}

// Own the child through its reap, including when the handshake or request fails. This
// connection admits no callbacks, token refreshes or recording of commands in the reply.
async fn list_privately(
    dependencies: &CodexServiceDependencies,
    build: Option<&SpawnedProviderVersionReading>,
    scratch: &mut PrivateRead,
    overrides: Vec<String>,
) -> Result<HooksListReply, CodexError> {
    let home = scratch
        .home
        .as_ref()
        .expect("the read owns its private home");
    let bound = dependencies.startup_timeout;
    let prepare = async {
        let executable = dependencies
            .scratch_program(home.path())
            .await
            .map_err(CodexError::Driver)?;
        let reservation = ManagedSocket::private(dependencies, &executable)
            .await
            .map_err(|error| failed("The Codex hook socket could not be prepared.", error))?;
        let socket = reservation
            .path()
            .expect("a private socket has an address")
            .to_owned();
        let arguments = compose_codex_service_arguments(&CodexServiceCommandLineInput {
            kind: CodexServiceKind::Transient,
            listen_address: format!("unix://{}", socket.display()),
            additional_config_overrides: overrides,
        });
        let command =
            compose_codex_native_launch(&dependencies.data_folder, &executable, arguments).await?;
        Ok::<_, CodexError>((command.launch, executable, socket, reservation))
    };
    let (mut launch, executable, socket, reservation) = timeout(bound, prepare)
        .await
        .map_err(|error| failed("Codex took too long to prepare its hook list.", error))??;
    launch.cancel = Some(scratch.retiring.clone());
    launch.check = Some(ServiceLaunchCheck {
        folders: LaunchFolders::Read(home.selection()),
        withdrawing: dependencies.switching.withdrawing.clone(),
        admission: None,
    });
    let deadline = Instant::now() + bound;
    let child = match launch_child(dependencies, launch, None, reservation, deadline).await {
        Ok((child, _)) => child,
        Err(failure) => {
            scratch.process = failure.pending.map(HookProcess::Unconfirmed);
            return Err(failed(
                "The private Codex hook read did not start.",
                failure.error,
            ));
        }
    };
    let request = async {
        if Instant::now() >= deadline {
            return Err(refusal("The private Codex hook read started too late."));
        }
        let (sender, receiver) = dial_service(
            &socket,
            CodexDial::Start(child.listener()),
            dependencies,
            &scratch.retiring,
        )
        .await?;
        let handlers = CodexConnectionHandlers {
            events: Arc::new(DetachedConnectionEvents),
            responder: None,
            token_refresher: None,
            raw_messages: Arc::new(PortRegistration::new("private hook listing")),
        };
        let (connection, report) =
            open_codex_connection(sender, receiver, handlers, CODEX_CLIENT_NAME, bound)
                .await
                .map_err(list_failure)?;
        // This listing only proposes identities. The serving connection must still
        // confirm each effective declaration before a thread or terminal can use it.
        if let Some(build) = build
            && (executable.resolved_executable_path != build.resolved_executable_path
                || report
                    .parsed_version
                    .as_ref()
                    .zip(build.report.parsed_version.as_ref())
                    .is_some_and(|(private, serving)| private != serving))
        {
            return Err(refusal("Codex changed versions while checking hooks."));
        }
        list_hooks(&connection, CodexHookListTarget::ServiceFolder, &[])
            .await
            .map_err(list_failure)
    };
    let answer = tokio::select! {
        () = scratch.retiring.cancelled() => Err(refusal("The Codex service is shutting down.")),
        listed = timeout(bound, request) => listed
            .map_err(|error| failed("Codex took too long to list its hooks.", error))
            .and_then(std::convert::identity),
        exit = child.exited() => {
            let cause = match exit {
                Ok(ProcessExit::Code(end)) => HookReadEnd::Code(end.exit_code.get()),
                Ok(ProcessExit::Signal(end)) => HookReadEnd::Signal(end.signal.into_string()),
                Ok(ProcessExit::Silent(end)) => HookReadEnd::Silent(end.silent_seconds.get()),
                Err(error) => HookReadEnd::Unreadable(error.kind()),
            };
            let message = if matches!(cause, HookReadEnd::Unreadable(_)) {
                "Couldn’t confirm whether Codex finished checking hooks. Try again."
            } else {
                "Codex closed before it could list its hooks. Check the Codex command under \
                 Providers in Settings, then try again."
            };
            Err(CodexError::Driver(provider_setup_refusal(&DESCRIPTOR, message, cause)))
        },
    };
    scratch.process = Some(HookProcess::Started(child));
    answer
}

fn failed(detail: &str, error: impl std::error::Error + Send + Sync + 'static) -> CodexError {
    CodexError::Transport {
        detail: detail.to_owned(),
        cause: Some(Box::new(error)),
    }
}
