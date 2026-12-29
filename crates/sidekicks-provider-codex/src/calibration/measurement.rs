//! Each calibration runs the installed Codex in a private home against a loopback model endpoint
//! and its service's own catalog. The run reads the compaction limit from one turn's JSON trace.
//! A late launch cannot reach the next run's home, catalog or socket.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::account::read_folder::{
    CALIBRATION_CATALOG, CALIBRATION_HOME, ReadFolder, ReadFolderSelection,
};
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::random_hex::random_hex;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};
use tokio_util::codec::{FramedRead, LinesCodec};
use tokio_util::sync::CancellationToken;

use crate::app_server_protocol::{THREAD_START_METHOD, TURN_START_METHOD};
use crate::calibration::CodexLimitKey;
use crate::calibration::log_reading::{CodexTurnLimit, read_codex_turn_limit};
use crate::calibration::process::CalibrationChild;
use crate::calibration::stand_in::ModelEndpointStandIn;
use crate::lifecycle::naming::lockdown::write_exec_overrides;
use crate::model_windows::CodexCatalogReading;
use crate::service::command::catalog::CatalogSelection;
use crate::service::command::child::ScratchFolder;
use crate::service::command_line::{CodexServiceCommandLineInput, compose_codex_service_arguments};
use crate::service::home::CodexServiceKind;
use crate::service::process::LaunchFolders;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::start::compose_codex_native_launch;
use crate::service::telemetry_switches::exporters_off_overrides;
use crate::session::detached_conversation::CodexDetachedFrames;
use crate::session::errors::CodexError;
use crate::transport::connection::{
    CodexConnectionHandlers, CodexRequests, open_codex_connection, read_codex_object,
};
use crate::transport::socket::{CodexDial, dial_service};
use crate::version::CODEX_CLIENT_NAME;

/// The folder under the daemon's data folder that holds the runs' scratch folder.
pub(crate) const CALIBRATION_FOLDER_NAME: &str = "codex-calibration";

/// How long one run may take, from Codex's start to its limit line: a start, a handshake and one
/// turn against a loopback endpoint.
const CALIBRATION_RUN_DEADLINE: Duration = Duration::from_secs(60);

/// How long the run's Codex has to stop once its limit is read before its tree is killed.
const CALIBRATION_STOP_GRACE: Duration = Duration::from_secs(5);

/// One JSON trace record. Longer lines cannot supply calibration evidence.
const TRACE_LINE_BYTES: usize = 64 << 10;

/// The trace that carries the limit line, and nothing louder elsewhere.
const LIMIT_TRACE_FILTER: &str = "codex_core::session::turn=trace";

/// The one message of the measured turn.
const CALIBRATION_PROMPT: &str = "Reply with ok.";

/// Why a run measured no limit.
#[derive(Debug, thiserror::Error)]
pub(super) enum CodexCalibrationError {
    /// Codex's catalog could not be read, or Codex could not be started or asked.
    #[error("Codex could not be run for the calibration")]
    Codex(#[from] CodexError),
    /// The scratch process could not identify itself as the build being measured.
    #[error("Codex did not confirm the version selected for calibration")]
    UnconfirmedVersion,
    /// Managed settings can take precedence over the command line.
    #[error("Codex did not confirm the private calibration provider and model")]
    UnconfirmedProvider,
    /// The service read another account's catalog than the one the limit is for, since it moved
    /// to another account meanwhile.
    #[error("the Codex service runs on another account than the limit's")]
    AccountChanged,
    /// The scratch folder, its home or its catalog file could not be made.
    #[error("the calibration's scratch folder could not be made")]
    Folder(#[source] io::Error),
    /// The scratch folder could not be removed after a run that measured its limit.
    #[error("the calibration's scratch folder could not be removed")]
    FolderRemoval(#[source] io::Error),
    /// The stand-in model endpoint could not be started or failed while serving.
    #[error("the stand-in model endpoint failed")]
    StandIn(#[source] io::Error),
    /// Codex's process could not be started or ended.
    #[error("Codex's calibration process could not be started or ended")]
    Process(#[source] io::Error),
    /// Codex's process ended, or logged another turn's limit, before it logged the calibration
    /// turn's.
    #[error("Codex logged no compaction limit for the calibration turn")]
    NoLimitLogged,
    /// The run outlived its deadline.
    #[error("the calibration run did not end within its deadline")]
    DeadlinePassed(#[source] tokio::time::error::Elapsed),
}

/// The model and actual window after applying the catalog cap.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct CodexCalibrationRequest {
    /// The model.
    pub(super) model_id: String,
    /// Whole window tokens for this model in this catalog.
    pub(super) window_tokens: u64,
}

// The members of a catalog row the run reads beyond its window: the token budget the model turns
// on, whose fallback buffer Codex adds to the limit it logs.
#[derive(Deserialize)]
struct CatalogDump {
    models: Vec<CatalogRow>,
}

#[derive(Deserialize)]
struct CatalogRow {
    slug: String,
    model_messages: Option<ModelMessages>,
}

#[derive(Deserialize)]
struct ModelMessages {
    token_budget: Option<TokenBudget>,
}

#[derive(Deserialize)]
struct TokenBudget {
    #[serde(default)]
    enabled: bool,
    auto_compact_fallback_buffer_tokens: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartedThread {
    thread: StartedEntity,
    model_provider: String,
    model: String,
}

#[derive(Deserialize)]
struct StartedTurn {
    turn: StartedEntity,
}

#[derive(Deserialize)]
struct StartedEntity {
    id: String,
}

/// The catalog, identity of this run's local provider and the model's fallback buffer.
pub(super) struct CodexCalibrationCatalog {
    selection: CatalogSelection,
    dump: Arc<str>,
    provider_id: String,
    fallback_buffer_tokens: u64,
}

/// Use the same effective window for the measurement, stored key and session reading.
pub(super) fn compose_codex_calibration_catalog(
    catalog: &CodexCatalogReading,
    selection: &CatalogSelection,
    request: &CodexCalibrationRequest,
) -> Result<CodexCalibrationCatalog, CodexCalibrationError> {
    // Use a fresh id so an existing provider in managed settings cannot match our endpoint.
    let suffix =
        random_hex(16).map_err(|error| CodexCalibrationError::StandIn(io::Error::other(error)))?;
    Ok(CodexCalibrationCatalog {
        selection: selection.clone(),
        dump: Arc::clone(&catalog.dump),
        provider_id: format!("sidekicks_calibration_{suffix}"),
        fallback_buffer_tokens: read_fallback_buffer(&catalog.dump, &request.model_id),
    })
}

/// Measures the limit for the build and model in `key` using the catalog's window. Adds the
/// model's fallback buffer to the limit logged for one turn. The caller serializes runs through
/// cleanup. Fails as [`CodexCalibrationError`] says.
pub(super) async fn measure_codex_compaction_limit(
    service: &CodexService,
    catalog: &CodexCalibrationCatalog,
    key: &CodexLimitKey,
) -> Result<u64, CodexCalibrationError> {
    let dependencies = service.dependencies();
    let guest = dependencies
        .guest
        .as_deref()
        .map(|home| (home, &dependencies.spawner));
    let limit = run_in_scratch_folder(&dependencies.data_folder, guest, async |folder| {
        let deadline = Instant::now() + CALIBRATION_RUN_DEADLINE;
        run_calibration_turn(service, folder, catalog, key, deadline).await
    })
    .await?;
    Ok(limit.saturating_add(catalog.fallback_buffer_tokens))
}

/// Remove the original folder after a confirmed stop or a start refused before dispatch.
async fn run_in_scratch_folder<Output>(
    data: &Path,
    guest: Option<(&GuestHome, &Spawner)>,
    run: impl AsyncFnOnce(&mut ScratchFolder) -> Result<Output, CodexCalibrationError>,
) -> Result<Output, CodexCalibrationError> {
    let folder = ReadFolder::create_calibration(data, guest, &crate::DESCRIPTOR)
        .await
        .map_err(|error| CodexCalibrationError::Folder(io::Error::other(error)))?;
    let mut scratch = ScratchFolder::new(folder);
    let ran = run(&mut scratch).await;
    let removed = match scratch.take_if_vacant() {
        Some(folder) => folder.try_remove().await.map_err(io::Error::other),
        None => Err(io::Error::other("calibration child exit is unconfirmed")),
    };
    match (ran, removed) {
        (Ok(output), Ok(())) => Ok(output),
        (Ok(_output), Err(error)) => Err(CodexCalibrationError::FolderRemoval(error)),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(removal)) => {
            tracing::warn!(
                error = &removal as &(dyn std::error::Error + 'static),
                "a failed codex calibration run's scratch folder could not be removed"
            );
            Err(error)
        }
    }
}

// The run's Codex on its own home under `folder`: started against the stand-in, asked one turn,
// and its logged limit read; the process and the stand-in end with the run.
async fn run_calibration_turn(
    service: &CodexService,
    run: &mut ScratchFolder,
    reading: &CodexCalibrationCatalog,
    key: &CodexLimitKey,
    deadline: Instant,
) -> Result<u64, CodexCalibrationError> {
    let provider_id = &reading.provider_id;
    let (stand_in, selected, socket, mut child, standard_error) = timeout_at(deadline, async {
        let dependencies = service.dependencies();
        let selected = run
            .folder()
            .prepare_calibration(Arc::clone(&reading.dump))
            .await
            .map_err(CodexCalibrationError::Folder)?;
        let local_path = |name: &str| {
            let path = selected.path().join(name);
            if dependencies.guest.is_some() {
                PathBuf::from(PathRules::NATIVE.posix_form(&path))
            } else {
                path
            }
        };
        let home = local_path(CALIBRATION_HOME);
        // Keep the socket short under the unique run name. Codex creates its private parent.
        let socket = local_path("c/s");
        let catalog = local_path(CALIBRATION_CATALOG);
        let executable = dependencies
            .scratch_program(&home)
            .await
            .map_err(CodexError::Driver)?;
        reading.selection.verify_command(service, &executable)?;
        if !reading.selection.can_measure(service) {
            return Err(CodexCalibrationError::AccountChanged);
        }
        let stand_in = ModelEndpointStandIn::for_service(service)
            .await
            .map_err(CodexCalibrationError::StandIn)?;
        let mut arguments = compose_codex_service_arguments(&CodexServiceCommandLineInput {
            // The run's own scratch home, which the daemon manages.
            kind: CodexServiceKind::Account,
            listen_address: format!("unix://{}", socket.display()),
            additional_config_overrides: exporters_off_overrides(),
        });
        let provider_entry = format!("model_providers.{provider_id}");
        arguments.extend(write_exec_overrides(vec![
            // The throwaway home syncs no plugin catalog and snapshots no shell: neither sets the
            // limit, and each would start processes, the plugin sync a fetch over the network.
            ("features.plugins".to_owned(), Value::from(false)),
            ("features.shell_snapshot".to_owned(), Value::from(false)),
            (
                "model_provider".to_owned(),
                Value::from(provider_id.as_str()),
            ),
            (
                format!("{provider_entry}.name"),
                Value::from(provider_id.as_str()),
            ),
            (
                format!("{provider_entry}.base_url"),
                Value::from(stand_in.base_url.clone()),
            ),
            (
                "model_catalog_json".to_owned(),
                Value::from(catalog.display().to_string()),
            ),
        ])?);
        let mut launch =
            compose_codex_native_launch(&dependencies.data_folder, &executable, arguments)
                .await?
                .launch;
        for (name, value) in [
            ("RUST_LOG", LIMIT_TRACE_FILTER.to_owned()),
            ("LOG_FORMAT", "json".to_owned()),
        ] {
            launch.environment.retain(|(held, _)| held != name);
            launch.environment.push((name.to_owned(), value));
        }
        let (child, standard_error) = CalibrationChild::start(
            service,
            &reading.selection,
            launch,
            selected.clone(),
            deadline,
            run,
        )
        .await
        .map_err(CodexCalibrationError::Process)?;
        Ok::<_, CodexCalibrationError>((stand_in, selected, socket, child, standard_error))
    })
    .await
    .map_err(CodexCalibrationError::DeadlinePassed)??;
    let (limit_logged, logged_limit) = oneshot::channel();
    // Read to the end, so Codex never blocks on a full pipe; the first limit line is handed on.
    let tracing = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        let mut lines = FramedRead::new(
            standard_error,
            LinesCodec::new_with_max_length(TRACE_LINE_BYTES),
        );
        let mut limit_logged = Some(limit_logged);
        while let Some(line) = lines.next().await {
            let line = line.map_err(io::Error::other)?;
            if let Some(limit) = read_codex_turn_limit(&line)
                && let Some(sender) = limit_logged.take()
            {
                // The run stops waiting only once it has the limit or its deadline passed.
                let _unheard = sender.send(limit);
            }
        }
        io::Result::Ok(())
    }));
    let measured = timeout_at(deadline, async {
        let asked = ask_one_turn(
            service, &mut child, &socket, key, reading, &selected, deadline,
        )
        .await;
        match asked {
            Ok(turn_id) => match logged_limit.await {
                Ok(CodexTurnLimit {
                    turn_id: logged_turn,
                    limit_tokens,
                }) if logged_turn == turn_id => Ok(limit_tokens),
                Ok(_) | Err(_) => Err(CodexCalibrationError::NoLimitLogged),
            },
            Err(error) => Err(error),
        }
    })
    .await;
    // Give a timed-out measurement a bounded forced stop on this same task.
    let grace = CALIBRATION_STOP_GRACE.min(deadline.saturating_duration_since(Instant::now()));
    let cleanup = deadline + CALIBRATION_STOP_GRACE;
    timeout_at(cleanup, child.stop(grace, run))
        .await
        .map_err(CodexCalibrationError::DeadlinePassed)?
        .map_err(CodexCalibrationError::Process)?;
    let measured = measured.map_err(CodexCalibrationError::DeadlinePassed)?;
    timeout_at(cleanup, async {
        tracing
            .await
            .map_err(io::Error::other)
            .and_then(|read| read)
            .map_err(CodexCalibrationError::Process)?;
        stand_in
            .stop()
            .await
            .map_err(CodexCalibrationError::StandIn)?;
        measured
    })
    .await
    .map_err(CodexCalibrationError::DeadlinePassed)?
}

// Dial the run's private socket and ask one ephemeral turn on the requested model and window.
async fn ask_one_turn(
    service: &CodexService,
    child: &mut CalibrationChild,
    socket: &Path,
    key: &CodexLimitKey,
    reading: &CodexCalibrationCatalog,
    folder: &ReadFolderSelection,
    deadline: Instant,
) -> Result<String, CodexCalibrationError> {
    let dependencies = service.dependencies();
    let (sender, receiver) = dial_service(
        socket,
        CodexDial::Start(child.listener().map_err(CodexCalibrationError::Process)?),
        dependencies,
        &CancellationToken::new(),
    )
    .await?;
    let (events, _) = CodexDetachedFrames::new();
    let (connection, report) = open_codex_connection(
        sender,
        receiver,
        CodexConnectionHandlers {
            events,
            responder: None,
            token_refresher: None,
            raw_messages: Arc::clone(&dependencies.raw_messages),
        },
        CODEX_CLIENT_NAME,
        dependencies.startup_timeout,
    )
    .await?;
    if report.parsed_version.as_ref() != Some(&key.catalog.provider_version) {
        return Err(CodexCalibrationError::UnconfirmedVersion);
    }
    if !reading.selection.can_measure(service) {
        return Err(CodexCalibrationError::AccountChanged);
    }
    let guards = reading
        .selection
        .login
        .guards(service.kind() != CodexServiceKind::Transient);
    let folders = LaunchFolders::Read(folder.clone());
    let requests = CodexRequests::selected(&connection, &guards, Some(&folders), deadline);
    let started = requests
        .request(
            THREAD_START_METHOD,
            &json!({
                "model": key.request.model_id,
                "cwd": folder.path(),
                "ephemeral": true,
                "config": { "model_context_window": key.request.window_tokens },
            }),
        )
        .await?;
    let thread = read_codex_object::<StartedThread>(started.get())
        .ok_or(CodexCalibrationError::UnconfirmedProvider)?;
    if thread.model_provider != reading.provider_id
        || thread.model != key.request.model_id
        || thread.thread.id.is_empty()
    {
        return Err(CodexCalibrationError::UnconfirmedProvider);
    }
    if !reading.selection.can_measure(service) {
        return Err(CodexCalibrationError::AccountChanged);
    }
    let turn = requests
        .request(
            TURN_START_METHOD,
            &json!({
                "threadId": thread.thread.id,
                "input": [{ "type": "text", "text": CALIBRATION_PROMPT }],
            }),
        )
        .await?;
    Ok(read_codex_object::<StartedTurn>(turn.get())
        .ok_or_else(|| unreadable_reply(TURN_START_METHOD))?
        .turn
        .id)
}

// A reply that names no thread or turn.
fn unreadable_reply(method: &str) -> CodexError {
    CodexError::Transport {
        detail: format!("The Codex app-server \"{method}\" reply named no id."),
        cause: None,
    }
}

// The fallback buffer the model's catalog row adds to its limit: its token budget's, where the
// model turns the budget on, else none.
fn read_fallback_buffer(dump: &str, model_id: &str) -> u64 {
    serde_json::from_str::<CatalogDump>(dump)
        .ok()
        .and_then(|catalog| catalog.models.into_iter().find(|row| row.slug == model_id))
        .and_then(|row| row.model_messages?.token_budget)
        .filter(|budget| budget.enabled)
        .map_or(0, |budget| budget.auto_compact_fallback_buffer_tokens)
}

#[cfg(test)]
mod tests {

    use super::{CodexCalibrationError, run_in_scratch_folder};

    // A run that fails after writing into its scratch folder leaves no folder behind and answers
    // its own failure.
    #[tokio::test]
    async fn removes_the_scratch_folder_after_a_failed_run() {
        let parent = tempfile::tempdir().expect("the test makes a folder");
        let mut scratch = None;
        let ran: Result<(), _> = run_in_scratch_folder(parent.path(), None, async |folder| {
            let selected = folder
                .folder()
                .prepare_calibration("{}".into())
                .await
                .expect("the run writes its file");
            scratch = Some(selected.path().to_owned());
            Err(CodexCalibrationError::NoLimitLogged)
        })
        .await;
        assert!(matches!(ran, Err(CodexCalibrationError::NoLimitLogged)));
        let scratch = scratch.expect("the run used a scratch folder");
        assert!(!scratch.exists(), "the failed run's folder is gone");
    }
}
