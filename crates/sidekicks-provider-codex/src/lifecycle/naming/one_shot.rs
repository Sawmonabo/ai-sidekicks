//! A one-shot pass runs in a distribution on an ephemeral thread with the service's in-memory
//! sign-in. A native pass runs one ephemeral `codex exec` on the home holding the account's sign-in
//! (the account's own home, also for a session on the switching home) in an empty folder of its
//! own, locked down as the title conversation is, its answer read from a file and its spend filed
//! as the session's own: each response its export to the daemon stated, or, where it exported
//! none, its printed turn's counts.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::generation::{GenerationReply, GenerationRequest};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    CODEX_REQUEST_TIMEOUT, CODEX_SERVER_LIST_DEADLINE, CodexConversationHome, CodexDriver,
    CodexRecorderPricing, MODEL_KEY, Pass, PassRequest, REASONING_EFFORT_KEY, ReadFolder,
    choose_title_model, internal, list_mcp_server_names, lockdown, make_pass_folder, read_title,
    run_on_service, title_schema,
};
use crate::exec_turn::{ExecTurnEnd, read_exec_turn};
use crate::service::command::{CodexCommandError, resolve_command_home, run_codex_command};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::start::{CodexNativeLaunch, compose_codex_native_launch};
use crate::session::errors::CodexError;
use crate::session::side_questions::copy_turn::{CopyTurnMeter, SessionUsageFiling};
use crate::telemetry::exec_export::{CodexExecExport, compose_exec_telemetry};

/// The file the one-shot pass reads its answer's schema from, in its own empty folder.
const SCHEMA_FILE_NAME: &str = "schema.json";

/// The file the one-shot pass writes its last answer to, beside the schema.
const ANSWER_FILE_NAME: &str = "answer.json";

/// A one-shot pass's `codex exec` that ran: the folder it ran in, which holds its answer, the
/// model it ran on, `None` for the home's default, what came of the command, and its export.
struct PassExec {
    /// The pass's own folder, dropped once its spend is filed and its answer read.
    folder: tempfile::TempDir,
    /// The model the pass set, `None` for the home's default.
    model: Option<String>,
    /// What the command printed, or why it failed.
    ran: Result<String, CodexCommandError>,
    /// Its export to the daemon, `None` for a pass that exports nowhere.
    export: Option<CodexExecExport>,
}

// The one-shot pass's `codex exec` before it starts: its folder, the model it sets, its launch and
// its export.
struct PassExecLaunch {
    folder: tempfile::TempDir,
    model: Option<String>,
    native: CodexNativeLaunch,
    export: Option<CodexExecExport>,
}

#[derive(Clone, Copy)]
enum Purpose<'request> {
    Title(Option<&'request str>),
    Generate(&'request GenerationRequest),
}

impl CodexDriver {
    /// Runs a single pass in a new scratch folder on the selected account.
    pub(crate) async fn run_generation(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationReply, DriverError> {
        let parts = self.parts()?;
        let service = self
            .registry
            .session_service(
                request.target.session_id,
                &request.target.account,
                CodexConversationHome::Account,
            )
            .await?;
        let filing = SessionUsageFiling {
            usage: Arc::clone(&parts.ports.usage),
            session_id: request.target.session_id,
            binding_id: request.target.binding_id.clone(),
            provider_account_id: request.target.account.clone(),
            pricing: CodexRecorderPricing::new(Arc::clone(&parts.pricing)),
        };
        self.tasks
            .spawn(async move {
                let deadline = Instant::now() + CODEX_REQUEST_TIMEOUT;
                let answer = if service.dependencies().guest.is_some() {
                    let mut overrides = generation_overrides(&request);
                    if let Some(effort) = request.target.lowest_effort() {
                        overrides.insert(
                            REASONING_EFFORT_KEY.to_owned(),
                            Value::String(effort.as_str().to_owned()),
                        );
                    }
                    let purpose = Pass::Generate {
                        schema: request.output_schema,
                        overrides,
                    };
                    match guest_pass(
                        service,
                        request.prompt,
                        purpose,
                        Some(request.target.model.id.as_str().to_owned()),
                        filing,
                        request.cancel,
                        deadline,
                    )
                    .await
                    {
                        Ok(answer) => answer.map(GenerationReply::Answer),
                        Err(error) => generation_failure(error, false)?,
                    }
                } else {
                    answer_in_one_shot(
                        &service,
                        &request.prompt,
                        Purpose::Generate(&request),
                        deadline,
                        &request.cancel,
                        filing,
                    )
                    .await?
                };
                answer.ok_or_else(|| {
                    DomainError::new(
                        "Codex did not answer in time.",
                        RefusalCode::ProviderTimeout,
                    )
                    .into()
                })
            })
            .await
            .map_err(internal)?
    }
}

fn generation_overrides(request: &GenerationRequest) -> serde_json::Map<String, Value> {
    let mut overrides = serde_json::Map::new();
    let target = &request.target;
    if target.model.larger_window
        && let Some(window) = target.model.context_window
    {
        overrides.insert("model_context_window".to_owned(), Value::from(window.get()));
    }
    overrides
}

async fn guest_pass(
    service: Arc<CodexService>,
    prompt: String,
    purpose: Pass,
    session_model: Option<String>,
    filing: SessionUsageFiling,
    cancel: CancellationToken,
    deadline: Instant,
) -> Result<Option<String>, CodexError> {
    let dependencies = service.dependencies();
    let scratch = ReadFolder::create(
        &dependencies.data_folder,
        dependencies.guest.as_deref(),
        &[crate::DESCRIPTOR.id, "one-shot"],
    )
    .await
    .map_err(CodexError::Driver)?;
    let request = PassRequest {
        purpose,
        session_id: filing.session_id,
        service,
        thread_id: None,
        working_directory: scratch.path().to_owned(),
        session_model,
        prompt,
    };
    let result = run_on_service(request, filing, cancel, deadline).await;
    scratch.remove().await;
    result
}

fn generation_failure(
    error: impl std::error::Error + Send + Sync + 'static,
    timed_out: bool,
) -> Result<Option<GenerationReply>, CodexError> {
    let words = error.to_string();
    let code = if timed_out {
        RefusalCode::ProviderTimeout
    } else if words.contains("input_too_large") {
        RefusalCode::SystemInternalError
    } else if words.contains("content_policy_violation")
        || words.contains("safety_policy_violation")
    {
        return Ok(Some(GenerationReply::Refused(words)));
    } else if words.contains("usage_limit_reached") || words.contains("usageLimitExceeded") {
        RefusalCode::ProviderAccountAllowanceExhausted
    } else if words.contains("unauthorized") || words.contains("401 Unauthorized") {
        RefusalCode::ProviderAccountNotAuthenticated
    } else {
        RefusalCode::ProviderUnavailable
    };
    let refusal = sidekicks_provider::driver::error_causes::provider_failure_refusal(
        &crate::DESCRIPTOR.provider_id(),
        "Codex could not generate text.",
        code,
        Some(&words),
        error,
    );
    Err(CodexError::Driver(refusal.into()))
}

// One `codex exec` of the account's home, ephemeral and in an empty folder of its own, under the
// title conversation's config with each MCP server the home lists disabled, its answer held to the
// requested schema, all within `deadline`; its spend filed through `filing` before its answer is
// read, so a pass that names nothing keeps it: each response its export stated, at the model and
// tier its record names, whether it ended clean or failed, or where it exported none the counts
// of its printed turn. `None` with nothing launched once `deadline` passed or `cancel` fired
// before the command started; a cancel once it started lets it run to its bounded end, files its
// spend and answers `None`, since its request may have completed. Fails as the launch cannot be
// composed, its token minted or the servers listed.
pub(super) async fn name_in_one_shot(
    service: &Arc<CodexService>,
    prompt: &str,
    session_model: Option<&str>,
    deadline: Instant,
    cancel: &CancellationToken,
    filing: SessionUsageFiling,
) -> Result<Option<String>, CodexError> {
    if service.dependencies().guest.is_some() {
        return guest_pass(
            Arc::clone(service),
            prompt.to_owned(),
            Pass::Title,
            session_model.map(str::to_owned),
            filing,
            cancel.clone(),
            deadline,
        )
        .await;
    }
    let answer = answer_in_one_shot(
        service,
        prompt,
        Purpose::Title(session_model),
        deadline,
        cancel,
        filing,
    )
    .await?;
    Ok(match answer {
        Some(GenerationReply::Answer(answer)) => read_title(&answer),
        Some(GenerationReply::Refused(_)) | None => None,
    })
}

async fn answer_in_one_shot(
    service: &CodexService,
    prompt: &str,
    purpose: Purpose<'_>,
    deadline: Instant,
    cancel: &CancellationToken,
    mut filing: SessionUsageFiling,
) -> Result<Option<GenerationReply>, CodexError> {
    let executed = run_exec(
        service,
        prompt,
        purpose,
        deadline,
        cancel,
        &filing.provider_account_id,
    )
    .await?;
    let Some(PassExec {
        folder,
        model,
        ran,
        export,
    }) = executed
    else {
        return Ok(None);
    };
    // A clean exit flushed every record that reached the daemon, so with none collected the
    // printed counts are the only source and count nothing twice.
    let exported = export.as_ref().map_or_default(CodexExecExport::take);
    if !exported.is_empty() {
        for response in exported {
            filing.file(response.meter(), service, folder.path()).await;
        }
    } else if let Ok(printed) = &ran {
        match read_exec_turn(printed) {
            // No event states the tier, so the row is at the standard one; zero counts meter
            // nothing.
            Some(ExecTurnEnd::Completed { thread_id, counts }) => {
                let delta = CopyTurnMeter::new(thread_id, model.as_deref(), None).meter(counts);
                if let Some(delta) = delta {
                    filing.file(delta, service, folder.path()).await;
                }
            }
            // A failed turn and one that printed no end state no counts.
            Some(ExecTurnEnd::Failed) | None => {}
        }
    }
    if let Err(error) = ran {
        if matches!(purpose, Purpose::Generate(_)) {
            let timed_out = matches!(error, CodexCommandError::DeadlinePassed { .. });
            return generation_failure(error, timed_out);
        }
        tracing::info!(
            error = &error as &(dyn std::error::Error + 'static),
            "codex's one-shot pass gave no name"
        );
        return Ok(None);
    }
    if cancel.is_cancelled() {
        return Ok(None);
    }
    // The answer is read from its file, since the pass prints more than the answer.
    match tokio::fs::read_to_string(folder.path().join(ANSWER_FILE_NAME)).await {
        Ok(answer) => Ok(Some(GenerationReply::Answer(answer))),
        Err(error) if matches!(purpose, Purpose::Generate(_)) => Err(CodexError::Transport {
            detail: "Codex did not write its answer.".to_owned(),
            cause: Some(Box::new(error)),
        }),
        Err(error) => {
            tracing::info!(
                error = &error as &(dyn std::error::Error + 'static),
                "codex's one-shot pass wrote no answer"
            );
            Ok(None)
        }
    }
}

// The one-shot pass's `codex exec` on `provider_account_id`, run to its end within `deadline`;
// `None` with nothing launched once it passed or `cancel` fired first. Once launched, a cancel no
// longer reaches it. Fails as `name_in_one_shot` fails.
async fn run_exec(
    service: &CodexService,
    prompt: &str,
    purpose: Purpose<'_>,
    deadline: Instant,
    cancel: &CancellationToken,
    provider_account_id: &ProviderAccountId,
) -> Result<Option<PassExec>, CodexError> {
    let launch = tokio::select! {
        biased;
        () = cancel.cancelled() => return Ok(None),
        launch = compose_exec(
            service,
            purpose,
            deadline,
            provider_account_id,
        ) => launch?,
    };
    let Some(PassExecLaunch {
        folder,
        model,
        native,
        export,
    }) = launch
    else {
        return Ok(None);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() || cancel.is_cancelled() {
        return Ok(None);
    }
    // A diff may exceed the argument limit and must never appear on the command line.
    let ran = run_codex_command(
        &service.dependencies().spawner,
        native.launch,
        left,
        Some(prompt.as_bytes().to_vec()),
    )
    .await;
    Ok(Some(PassExec {
        folder,
        model,
        ran,
        export,
    }))
}

// The pass's `codex exec` on `provider_account_id` composed within `deadline`, its schema written
// into its folder; `None` once it passed. Fails as `name_in_one_shot` fails.
async fn compose_exec(
    service: &CodexService,
    purpose: Purpose<'_>,
    deadline: Instant,
    provider_account_id: &ProviderAccountId,
) -> Result<Option<PassExecLaunch>, CodexError> {
    let time_left = || deadline.saturating_duration_since(Instant::now());
    if time_left().is_zero() {
        return Ok(None);
    }
    let folder = make_pass_folder()?;
    let schema_file = folder.path().join(SCHEMA_FILE_NAME);
    let answer_file = folder.path().join(ANSWER_FILE_NAME);
    let schema = match purpose {
        Purpose::Title(_) => title_schema(),
        Purpose::Generate(request) => Value::Object(request.output_schema.clone()),
    };
    tokio::fs::write(&schema_file, schema.to_string())
        .await
        .map_err(|error| CodexError::Transport {
            detail: "The schema of Codex's pass could not be written.".to_owned(),
            cause: Some(Box::new(error)),
        })?;
    let dependencies = service.dependencies();
    let home = tokio::select! {
        () = tokio::time::sleep_until(deadline) => return Ok(None),
        home = resolve_command_home(service, Some(provider_account_id)) => home?,
    };
    let executable = tokio::select! {
        () = tokio::time::sleep_until(deadline) => return Ok(None),
        executable = dependencies.program.resolve(&home) => {
            executable.map_err(CodexError::Driver)?
        }
    };
    let server_names = list_mcp_server_names(
        dependencies,
        &executable,
        &home.kind,
        time_left().min(CODEX_SERVER_LIST_DEADLINE),
    )
    .await?;
    let mut overrides = lockdown::compose_lockdown_overrides(&server_names);
    let (model, effort) = match purpose {
        Purpose::Title(session_model) => {
            let connection = service.connection().ok();
            let title = tokio::select! {
                () = tokio::time::sleep_until(deadline) => return Ok(None),
                title = choose_title_model(connection.as_deref(), session_model) => title,
            };
            (title.model, title.effort)
        }
        Purpose::Generate(request) => {
            let target = &request.target;
            overrides.extend(generation_overrides(request));
            (
                Some(target.model.id.as_str().to_owned()),
                target.lowest_effort().map(|level| level.as_str()),
            )
        }
    };
    overrides.extend(
        model
            .clone()
            .map(|model| (MODEL_KEY.to_owned(), Value::String(model))),
    );
    overrides.extend(effort.map(|level| {
        (
            REASONING_EFFORT_KEY.to_owned(),
            Value::String(level.to_owned()),
        )
    }));
    let telemetry = compose_exec_telemetry(
        &dependencies.exports,
        &home.kind,
        dependencies.telemetry_target.port().map(Arc::as_ref),
        provider_account_id,
    )
    .map_err(|error| CodexError::Transport {
        detail: "The telemetry token of Codex's pass could not be minted.".to_owned(),
        cause: Some(Box::new(error)),
    })?;
    let mut arguments = telemetry.exec_switches(&home.kind);
    arguments.extend(lockdown::write_exec_overrides(overrides));
    arguments.extend([
        "exec".to_owned(),
        "--ephemeral".to_owned(),
        "--skip-git-repo-check".to_owned(),
        "--sandbox".to_owned(),
        "read-only".to_owned(),
        "--output-schema".to_owned(),
        schema_file.to_string_lossy().into_owned(),
        "--output-last-message".to_owned(),
        answer_file.to_string_lossy().into_owned(),
        // Its events as lines, the turn's counts among them.
        "--json".to_owned(),
        "-".to_owned(),
    ]);
    let mut native =
        compose_codex_native_launch(&dependencies.data_folder, &executable, arguments).await?;
    folder.path().clone_into(&mut native.launch.working_folder);
    let export = telemetry.launched(&mut native.launch.environment);
    Ok(Some(PassExecLaunch {
        folder,
        model,
        native,
        export,
    }))
}
