//! Ask the selected Codex installation for hook identities without opening a conversation.
//! A conversation could start servers and run start or end hooks, even without a turn.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use sidekicks_platforms::{
    PathRules, check_unix_domain_socket_path, create_new_private_folder, short_socket_folder,
};
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::spawned_version::SpawnedProviderVersionReading;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::atomic_write::write_file_atomically;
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
use crate::service::supervisor::connection_events::DetachedConnectionEvents;
use crate::service::supervisor::start::{
    compose_codex_native_launch, launch_child, read_service_version,
};
use crate::service::supervisor::{CodexService, CodexServiceDependencies, SERVICE_STOP_GRACE};
use crate::service::telemetry_switches::exporters_off_overrides;
use crate::session::errors::CodexError;
use crate::thread::settings::hook_rows::{CodexHookRow, compose_codex_hooks_config};
use crate::transport::connection::{CodexConnectionHandlers, open_codex_connection};
use crate::transport::socket::{CodexSocketWait, dial_service};
use crate::version::CODEX_CLIENT_NAME;

/// Keep the ordinary set warm alongside a few recent side questions and agent definitions.
const CACHE_SIZE: usize = 8;

/// Only this file in the disposable home carries private hook arguments.
const HOOK_FILE_MODE: u32 = 0o600;

/// No other caller can reuse a result until the scratch child and its home are gone.
#[derive(Default)]
pub(in crate::service) struct HookCache {
    sets: Arc<Mutex<VecDeque<Arc<HookRows>>>>,
}

impl HookCache {
    /// A new launch can resolve a different build at the same command.
    pub(in crate::service) async fn clear(&self) {
        self.sets.lock().await.clear();
    }

    /// The scripted connection's answers come from the test service in place of a real build.
    #[cfg(test)]
    pub(in crate::service) fn seed(&self, reply: &crate::service::hook_listing::HooksListReply) {
        let rows = crate::thread::settings::hook_rows::codex_daemon_hook_rows();
        let identities =
            read_identities(reply, SESSION_FLAGS_HOOK_SOURCE, &rows).expect("scripted identities");
        self.sets
            .try_lock()
            .expect("a new service")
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
    let mut sets = timeout(
        dependencies.startup_timeout,
        Arc::clone(&service.hook_identities.sets).lock_owned(),
    )
    .await
    .map_err(|error| failed("Codex is still checking the previous hooks.", error))?;
    if let Some(found) = sets.iter().find(|set| set.rows == rows) {
        return Ok(Arc::clone(found));
    }
    let build = service.version_reading();
    let source = dependencies.clone();
    // Keep ownership across cancellation. A dropped start must neither race another child
    // nor delete its working files before the child stops.
    let worker = dependencies.tasks.spawn(async move {
        let identities = read(&source, build.as_ref(), &rows, private).await?;
        let set = Arc::new(HookRows { rows, identities });
        sets.truncate(CACHE_SIZE - 1);
        sets.push_front(Arc::clone(&set));
        Ok(set)
    });
    timeout(dependencies.startup_timeout, worker)
        .await
        .map_err(|error| failed("Codex took too long to verify the hooks.", error))?
        .map_err(|error| failed("The Codex hook read ended early.", error))?
}

async fn read(
    dependencies: &CodexServiceDependencies,
    build: Option<&SpawnedProviderVersionReading>,
    rows: &[CodexHookRow],
    private: bool,
) -> Result<Vec<HookIdentity>, CodexError> {
    let folders = &[DESCRIPTOR.id, "hooks"];
    let data = &dependencies.data_folder;
    let folder = ReadFolder::create(data, None, folders)
        .await
        .map_err(CodexError::Driver)?;
    let sqlite = match dependencies.guest.as_deref() {
        Some(guest) => Some(
            ReadFolder::create(data, Some(guest), folders)
                .await
                .map_err(CodexError::Driver)?,
        ),
        None => None,
    };
    let result = read_on_folder(dependencies, build, rows, private, &folder, sqlite.as_ref()).await;
    if let Some(sqlite) = sqlite {
        sqlite.remove().await;
    }
    folder.remove().await;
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
    folder: &ReadFolder,
    sqlite: Option<&ReadFolder>,
) -> Result<Vec<HookIdentity>, CodexError> {
    let home = folder.path().join("home");
    let path = home.clone();
    tokio::task::spawn_blocking(move || create_new_private_folder(&path))
        .await
        .map_err(|error| failed("The private Codex folder could not be made.", error))?
        .map_err(|error| failed("The private Codex folder could not be made.", error))?;
    let markers;
    let flags = if private {
        for row in rows {
            let _matcher = effective_matcher(row)?;
        }
        let file = serde_json::to_vec(&json!({"hooks": compose_codex_hooks_config(rows)}))
            .expect("a hook declaration is JSON");
        write_file_atomically(&home.join("hooks.json"), file, HOOK_FILE_MODE)
            .await
            .map_err(|error| failed("The private Codex hooks could not be written.", error))?;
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
        write_config_override("hooks", &compose_codex_hooks_config(flags)),
    ]);
    let listed = list_privately(dependencies, build, home.clone(), sqlite, overrides).await;
    if private {
        tokio::fs::remove_file(home.join("hooks.json"))
            .await
            .map_err(|error| {
                failed("The private hook declarations could not be removed.", error)
            })?;
    }
    let reply = listed?;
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

// Keep the socket short even when the private home lives under a long profile path.
// Codex creates the immediate parent itself with its required user-only permissions.
fn socket_folder(guest: Option<&GuestHome>) -> std::io::Result<(tempfile::TempDir, PathBuf)> {
    if let Some(guest) = guest {
        let scratch = guest.host_path(&guest.scratch);
        std::fs::create_dir_all(&scratch)?;
        let folder = tempfile::tempdir_in(scratch)?;
        let name = folder
            .path()
            .file_name()
            .expect("a new temporary folder has a name");
        let socket = guest.scratch.join(name).join("c").join("s");
        Ok((folder, PathBuf::from(PathRules::NATIVE.posix_form(&socket))))
    } else {
        let folder = short_socket_folder()?;
        let socket = folder.path().join("c").join("s");
        Ok((folder, socket))
    }
}

// Own the child through its reap, including when the handshake or request fails. This
// connection admits no callbacks, token refreshes or recording of commands in the reply.
async fn list_privately(
    dependencies: &CodexServiceDependencies,
    build: Option<&SpawnedProviderVersionReading>,
    home: PathBuf,
    sqlite: Option<&ReadFolder>,
    overrides: Vec<String>,
) -> Result<HooksListReply, CodexError> {
    let bound = dependencies.startup_timeout;
    let guest = dependencies.guest.clone();
    let (socket_folder, socket) =
        tokio::task::spawn_blocking(move || socket_folder(guest.as_deref()))
            .await
            .map_err(|error| failed("The Codex hook socket could not be prepared.", error))?
            .map_err(|error| failed("The Codex hook socket could not be prepared.", error))?;
    check_unix_domain_socket_path(&socket)
        .map_err(|error| failed("The Codex hook socket address is invalid.", error))?;
    let prepare = async {
        let executable = dependencies
            .hook_read_program(home, sqlite)
            .await
            .map_err(CodexError::Driver)?;
        let arguments = compose_codex_service_arguments(&CodexServiceCommandLineInput {
            kind: CodexServiceKind::Transient,
            listen_address: format!("unix://{}", socket.display()),
            additional_config_overrides: overrides,
        });
        let command =
            compose_codex_native_launch(&dependencies.data_folder, &executable, arguments).await?;
        Ok::<_, CodexError>((command.launch, executable, socket))
    };
    let (launch, executable, socket) = timeout(bound, prepare)
        .await
        .map_err(|error| failed("Codex took too long to prepare its hook list.", error))??;
    // Closing the guest stream ends its launch. A dispatched native spawn, by contrast,
    // must finish recording its child and reap it even if the caller already timed out.
    let guest = launch.distribution.is_some();
    let launch = launch_child(dependencies, launch, None);
    let deadline = Instant::now() + bound;
    let child = if guest {
        timeout(bound, launch)
            .await
            .map_err(|error| failed("The private Codex hook read did not start.", error))??
    } else {
        launch.await?
    };
    let request = async {
        if Instant::now() >= deadline {
            return Err(refusal("The private Codex hook read started too late."));
        }
        let (sender, receiver) = dial_service(
            &socket,
            CodexSocketWait::UntilListening,
            dependencies,
            &CancellationToken::new(),
        )
        .await?;
        let handlers = CodexConnectionHandlers {
            events: Arc::new(DetachedConnectionEvents),
            responder: None,
            token_refresher: None,
            raw_messages: Arc::new(PortRegistration::new("private hook listing")),
        };
        let (connection, reply) =
            open_codex_connection(sender, receiver, handlers, CODEX_CLIENT_NAME, bound)
                .await
                .map_err(list_failure)?;
        let actual = read_service_version(&reply, &executable.resolved_executable_path)?;
        if let Some(build) = build
            && (actual.resolved_executable_path != build.resolved_executable_path
                || actual.report.raw_version != build.report.raw_version)
        {
            return Err(refusal("Codex changed versions while checking hooks."));
        }
        list_hooks(&connection, CodexHookListTarget::ServiceFolder)
            .await
            .map_err(list_failure)
    };
    let answer = tokio::select! {
        listed = timeout(bound, request) => listed
            .map_err(|error| failed("Codex took too long to list its hooks.", error))
            .and_then(std::convert::identity),
        _exit = child.exited() => Err(refusal("Codex closed before it could list its hooks.")),
    };
    let ended = match child.stop_until(Instant::now() + SERVICE_STOP_GRACE).await {
        Some(ended) => ended,
        None => timeout(bound, child.exited())
            .await
            .map_err(|error| failed("The private Codex hook read did not stop.", error))?,
    };
    ended.map_err(|error| failed("The private Codex hook read could not finish.", error))?;
    tokio::task::spawn_blocking(move || socket_folder.close())
        .await
        .map_err(|error| failed("The Codex hook socket could not be removed.", error))?
        .map_err(|error| failed("The Codex hook socket could not be removed.", error))?;
    answer
}

fn failed(detail: &str, error: impl std::error::Error + Send + Sync + 'static) -> CodexError {
    CodexError::Transport {
        detail: detail.to_owned(),
        cause: Some(Box::new(error)),
    }
}
