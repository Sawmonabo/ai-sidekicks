//! A distribution or pasted key uses an ephemeral thread on the signed-in service.
//! Other native passes run one ephemeral `codex exec` on the home holding the account's sign-in
//! (the account's own home, also for a session on the switching home) in an empty folder of its
//! own, locked down as the title conversation is, its answer read from a file and its spend filed
//! as the session's own: each response its export to the daemon stated, or, where it exported
//! none, its printed turn's counts.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::{DirectoryIdentity, RegularFileChange, ReplacementMode, file_facts_of};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::generation::{
    GenerationReply, GenerationRequest, PassAdmission,
};
use sidekicks_std::file::run_on_blocking_thread;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    CODEX_REQUEST_TIMEOUT, CODEX_SERVER_LIST_DEADLINE, CodexConversationHome, CodexDriver,
    CodexRecorderPricing, MODEL_KEY, Pass, PassFolder, PassRequest, QuietPayer,
    REASONING_EFFORT_KEY, ReadFolder, choose_title_model, internal, list_mcp_server_names,
    lockdown, read_title, run_on_service, title_schema,
};
use crate::exec_turn::ExecTurnEnd;
use crate::service::command::child::ScratchFolder;
use crate::service::command::{
    CODEX_COMMAND_MAX_OUTPUT_BYTES, CodexCommandError, CommandHome, run_codex_pass,
};
use crate::service::home::CodexHomeKind;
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
    folder: ScratchFolder,
    /// The model the pass set, `None` for the home's default.
    model: Option<String>,
    /// Whether the command finished successfully.
    ran: Result<(), CodexCommandError>,
    /// The complete turn record, including one printed during cancellation.
    turn: Option<ExecTurnEnd>,
    /// Its export to the daemon, `None` for a pass that exports nowhere.
    export: Option<CodexExecExport>,
}

// The one-shot pass's `codex exec` before it starts: its folder, the model it sets, its launch and
// its export.
struct PassExecLaunch {
    home: CommandHome,
    folder: ReadFolder,
    model: Option<String>,
    native: CodexNativeLaunch,
    export: Option<CodexExecExport>,
}

struct IsolatedTurn {
    prompt: String,
    purpose: Pass,
    model: Option<String>,
    admission: PassAdmission,
}

#[derive(Clone, Copy)]
enum Purpose<'request> {
    Title(Option<&'request str>, &'request PassAdmission),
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
                let answer = if needs_in_memory_login(&service) {
                    let overrides = generation_overrides(&request);
                    let purpose = Pass::Generate {
                        schema: request.output_schema,
                        overrides,
                    };
                    match in_memory_pass(
                        service,
                        IsolatedTurn {
                            purpose,
                            prompt: request.prompt,
                            model: Some(request.target.model.native_id().as_str().to_owned()),
                            admission: request.admission,
                        },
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
    // Pin either row. The account's configuration can itself select a larger window.
    if let Some(window) = target.model.context_window {
        overrides.insert("model_context_window".to_owned(), Value::from(window.get()));
    }
    if let Some(effort) = target.lowest_effort() {
        overrides.insert(
            REASONING_EFFORT_KEY.to_owned(),
            Value::String(effort.as_str().to_owned()),
        );
    }
    overrides
}

fn needs_in_memory_login(service: &CodexService) -> bool {
    service.dependencies().guest.is_some()
        || matches!(service.home().kind, CodexHomeKind::ApiKeyAccount(_))
}

async fn in_memory_pass(
    service: Arc<CodexService>,
    turn: IsolatedTurn,
    filing: SessionUsageFiling,
    cancel: CancellationToken,
    deadline: Instant,
) -> Result<Option<String>, CodexError> {
    let dependencies = service.dependencies();
    let scratch = ReadFolder::create(
        &dependencies.data_folder,
        dependencies
            .guest
            .as_deref()
            .map(|home| (home, &dependencies.spawner)),
        &[crate::DESCRIPTOR.id, "one-shot"],
    )
    .await
    .map_err(CodexError::Driver)?;
    let request = PassRequest {
        admission: Some(turn.admission),
        hook: None,
        purpose: turn.purpose,
        session_id: filing.session_id,
        service,
        thread_id: None,
        folder: PassFolder::Private(scratch),
        session_model: turn.model,
        prompt: turn.prompt,
    };
    run_on_service(request, filing, cancel, deadline).await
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

/// One isolated title pass on the selected account. Use a detached thread when the
/// service holds the login in memory. Otherwise run a bounded command with its tools
/// disabled. File any spend even when the pass returns no name.
pub(super) async fn name_in_one_shot(
    service: &Arc<CodexService>,
    prompt: &str,
    session_model: Option<&str>,
    deadline: Instant,
    cancel: &CancellationToken,
    filing: SessionUsageFiling,
    admission: PassAdmission,
) -> Result<Option<String>, CodexError> {
    if needs_in_memory_login(service) {
        return in_memory_pass(
            Arc::clone(service),
            IsolatedTurn {
                prompt: prompt.to_owned(),
                purpose: Pass::Title,
                model: session_model.map(str::to_owned),
                admission,
            },
            filing,
            cancel.clone(),
            deadline,
        )
        .await;
    }
    let answer = answer_in_one_shot(
        service,
        prompt,
        Purpose::Title(session_model, &admission),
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
        mut folder,
        model,
        ran,
        turn,
        export,
    }) = executed
    else {
        return Ok(None);
    };
    // The driver owns the folder and usage through teardown even after cancellation.
    // Fall back to a complete printed record only if no export reached the daemon.
    let folder = folder.folder();
    let exported = export.as_ref().map_or_default(CodexExecExport::take);
    if !exported.is_empty() {
        for response in exported {
            filing.file(response.meter(), service, folder.path()).await;
        }
    } else {
        match turn {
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
    if cancel.is_cancelled() {
        if let Err(CodexCommandError::End(error)) = &ran {
            tracing::warn!(
                kind = ?error.kind(),
                "a canceled Codex pass could not be stopped cleanly"
            );
        }
        return Ok(None);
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
    // The answer is read from its file, since the pass prints more than the answer.
    match read_answer(folder).await {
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
// `None` before dispatch if canceled or late. Once dispatched, stop and reap on cancellation
// before returning the usage evidence. Fails as `name_in_one_shot` fails.
async fn run_exec(
    service: &CodexService,
    prompt: &str,
    purpose: Purpose<'_>,
    deadline: Instant,
    cancel: &CancellationToken,
    provider_account_id: &ProviderAccountId,
) -> Result<Option<PassExec>, CodexError> {
    let PassExecLaunch {
        home,
        folder,
        model,
        mut native,
        export,
    } = tokio::select! {
        biased;
        () = cancel.cancelled() => return Ok(None),
        () = tokio::time::sleep_until(deadline) => return Ok(None),
        launch = compose_exec(service, purpose, deadline, provider_account_id, cancel) => launch?,
    };
    let admission = match purpose {
        Purpose::Title(_, admission) => admission,
        Purpose::Generate(request) => &request.admission,
    };
    if Instant::now() >= deadline || cancel.is_cancelled() {
        return Ok(None);
    }
    native.launch.check = home.check;
    native.launch.cancel = Some(cancel.clone());
    // A diff may exceed the argument limit and must never appear on the command line.
    let mut folder = ScratchFolder::new(folder);
    let (ran, turn) = run_codex_pass(
        &service.dependencies().spawner,
        native.launch,
        deadline,
        &mut folder,
        prompt.as_bytes().to_vec(),
        admission,
    )
    .await;
    Ok(Some(PassExec {
        folder,
        model,
        ran,
        turn,
        export,
    }))
}

// Compose the pass under the caller's deadline, including its preliminary MCP command.
async fn compose_exec(
    service: &CodexService,
    purpose: Purpose<'_>,
    deadline: Instant,
    provider_account_id: &ProviderAccountId,
    cancel: &CancellationToken,
) -> Result<PassExecLaunch, CodexError> {
    let dependencies = service.dependencies();
    let mut home = CommandHome::for_payer(service, Some(provider_account_id)).await?;
    if !matches!(
        home.target.kind,
        CodexHomeKind::Account(_) | CodexHomeKind::PersonalFolder
    ) {
        return Err(CodexError::Transport {
            detail: "This Codex account needs an in-memory sign-in.".to_owned(),
            cause: None,
        });
    }
    let folder = ReadFolder::create(
        &dependencies.data_folder,
        None,
        &[crate::DESCRIPTOR.id, "one-shot"],
    )
    .await
    .map_err(CodexError::Driver)?;
    home.use_working_folder(service, &folder)?;
    let schema_file = folder.path().join(SCHEMA_FILE_NAME);
    let answer_file = folder.path().join(ANSWER_FILE_NAME);
    let schema = match purpose {
        Purpose::Title(..) => title_schema(),
        Purpose::Generate(request) => Value::Object(request.output_schema.clone()),
    };
    write_schema(&folder, schema.to_string())
        .await
        .map_err(|error| CodexError::Transport {
            detail: "The schema of Codex's pass could not be written.".to_owned(),
            cause: Some(Box::new(error)),
        })?;
    let executable = home
        .executable(dependencies, dependencies.guest.as_ref())
        .await
        .map_err(CodexError::Driver)?;
    let server_names = list_mcp_server_names(
        dependencies,
        &executable,
        &home,
        deadline.min(Instant::now() + CODEX_SERVER_LIST_DEADLINE),
        Some(cancel),
    )
    .await?;
    let mut overrides = lockdown::compose_lockdown_overrides(&server_names);
    let model = match purpose {
        Purpose::Title(session_model, _) => {
            let title = if let Ok(connection) = service.connection() {
                let payer = QuietPayer::hold(
                    service,
                    provider_account_id,
                    &connection,
                    home.check.clone(),
                )?;
                let guards = payer.guards(cancel);
                choose_title_model(
                    Some(payer.requests(&connection, &guards, deadline)),
                    session_model,
                )
                .await
            } else {
                choose_title_model(None, session_model).await
            };
            if let Some(effort) = title.effort {
                overrides.push((
                    REASONING_EFFORT_KEY.to_owned(),
                    Value::String(effort.to_owned()),
                ));
            }
            title.model
        }
        Purpose::Generate(request) => {
            overrides.extend(generation_overrides(request));
            Some(request.target.model.native_id().as_str().to_owned())
        }
    };
    overrides.extend(
        model
            .clone()
            .map(|model| (MODEL_KEY.to_owned(), Value::String(model))),
    );
    let telemetry = compose_exec_telemetry(
        &dependencies.exports,
        &home.target.kind,
        dependencies.telemetry_target.port().map(Arc::as_ref),
        provider_account_id,
    )
    .map_err(|error| CodexError::Transport {
        detail: "The telemetry token of Codex's pass could not be minted.".to_owned(),
        cause: Some(Box::new(error)),
    })?;
    let mut arguments = telemetry.exec_switches(&home.target.kind);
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
    Ok(PassExecLaunch {
        home,
        folder,
        model,
        native,
        export,
    })
}

// Publish through the selected directory. A preexisting entry cannot receive the schema.
async fn write_schema(folder: &ReadFolder, schema: String) -> io::Result<()> {
    let selected = folder.selection();
    run_on_blocking_thread(move || {
        selected.verify_entry()?;
        let created = selected.held()?.write_regular_file_while(
            selected.path(),
            Path::new(SCHEMA_FILE_NAME),
            ReplacementMode::Exact(0o600),
            |file| file.write_all(schema.as_bytes()),
            || {
                selected.verify_entry()?;
                Ok(RegularFileChange::Create)
            },
        )?;
        if !created {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        selected.verify_entry()
    })
    .await
    .map_err(io::Error::from)
}

// Read only the isolated answer in the original folder, with the command's output limit.
async fn read_answer(folder: &ReadFolder) -> io::Result<String> {
    let selected = folder.selection();
    run_on_blocking_thread(move || {
        let root = selected.path();
        let identity = DirectoryIdentity::read(root)?;
        selected.held()?.require_identity(root, identity)?;
        let (file, facts) = identity
            .open_isolated_file(root, Path::new(ANSWER_FILE_NAME))?
            .ok_or(io::ErrorKind::NotFound)?;
        if facts.size > CODEX_COMMAND_MAX_OUTPUT_BYTES as u64 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let mut answer = String::new();
        (&file).take(facts.size + 1).read_to_string(&mut answer)?;
        if answer.len() as u64 != facts.size || file_facts_of(&file)? != facts {
            return Err(io::ErrorKind::InvalidData.into());
        }
        selected.verify_entry()?;
        Ok(answer)
    })
    .await
    .map_err(io::Error::from)
}
