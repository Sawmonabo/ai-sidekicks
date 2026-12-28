//! A Codex session's name: drawn from its first exchange in one short pass of Codex's own, on a
//! throwaway, read-only conversation with no tool, MCP server or hook, on the session's service
//! where its conversation is live, else on the session's current payer. Codex receives it through
//! `thread/name/set`, so its own session list shows it. A conversation the person's own terminal
//! already named keeps that name. What a pass spends is recorded and priced as the session's own,
//! counted toward no run, on the binding of its first completed run.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::generation::PassAdmission;
use sidekicks_provider::driver::contract::hook_command::{HookModelRequest, hook_decision_schema};
use sidekicks_provider::driver::session_control::{
    NameSessionParams, NamingFirstMessage, run_naming_pass_until,
};
use sidekicks_provider::port::agent_hook::HookDispatch;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{CodexDriver, internal};
use crate::app_server_protocol::{THREAD_NAME_SET_METHOD, TURN_START_METHOD, ThreadSetNameParams};
use crate::output_speed::read_codex_declared_tier;
use crate::pricing::CodexRecorderPricing;
use crate::service::home::{CodexConversationHome, CodexHomeKind, CodexServiceKind};
use crate::service::supervisor::CodexService;
use crate::session::detached_conversation::{
    CodexDetachedFrames, CodexDetachedReceiver, file_received_usage, read_detached_turn,
    stop_detached_turn,
};
use crate::session::errors::CodexError;
use crate::session::side_questions::copy_turn::{
    CopyTurn, CopyTurnFailure, CopyTurnMeter, SessionUsageFiling,
};
use crate::thread::view::{read_turn_id, request_thread_reading};
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexRequests, read_codex_object,
};

pub(crate) mod lockdown;

pub(crate) use crate::mcp::inspection::list_mcp_server_names;
mod one_shot;
mod quiet;
use quiet::{PassFolder, choose_title_model};
pub(crate) use quiet::{
    QuietPayer, compose_quiet_thread_config, compose_quiet_turn, quiet_thread_config_from_read,
    start_quiet_thread,
};

/// The longest answer a pass reads a title from, in UTF-8 bytes; a longer one names nothing.
const TITLE_ANSWER_MAX_BYTES: usize = 8 * 1024;

/// How long `codex mcp list` may take to name the servers a one-shot `codex exec` disables, well
/// inside the pass's own bound.
pub(crate) const CODEX_SERVER_LIST_DEADLINE: Duration = Duration::from_secs(10);

/// How long a whole naming pass may run, its pass on the live service and its one-shot pass
/// together.
const CODEX_NAMING_DEADLINE: Duration = Duration::from_secs(90);

/// The small model the daemon picks for its own short calls, a conversation's title and a
/// window-start turn, where the account's model list offers it.
pub(crate) const CODEX_SMALL_MODEL: &str = "gpt-5.6-luna";

/// The effort the daemon's short calls ask of the small model.
pub(crate) const CODEX_SMALL_MODEL_EFFORT: &str = "low";

/// The config key of the model, which a one-shot `codex exec` sets as an override.
pub(crate) const MODEL_KEY: &str = "model";

/// The config key of the model's effort, which a one-shot `codex exec` sets as an override.
pub(crate) const REASONING_EFFORT_KEY: &str = "model_reasoning_effort";

/// The words the pass names the session by.
const TITLE_INSTRUCTIONS: &str = "Name this coding session from its first exchange below, in at \
                                  most six words, as a title would read. Answer with the title \
                                  alone.";

#[derive(Deserialize)]
struct TitleAnswer {
    title: String,
}

/// The output and read access of an isolated turn.
#[derive(PartialEq, Eq)]
pub(crate) enum Pass {
    /// A session name.
    Title,
    /// A decision without tools.
    Prompt,
    /// A decision with read access.
    Agent,
    /// Structured text outside the project, using the selected model's own window and effort.
    Generate {
        /// The output the caller expects.
        schema: Map<String, Value>,
        /// Model settings for this pass alone.
        overrides: Map<String, Value>,
    },
}

/// One short-lived turn on the session's provider service.
struct PassRequest {
    purpose: Pass,
    /// Isolated passes recheck their payer after preparing the account's service.
    admission: Option<PassAdmission>,
    /// The original hook grant, rechecked before sending the private prompt.
    hook: Option<HookDispatch>,
    /// The session, whose tier the title conversation's start declares.
    session_id: SessionId,
    /// The service the pass runs on, whose region its spend is priced in.
    service: Arc<CodexService>,
    /// The session's conversation, whose given name a joined service is asked for; `None` where
    /// none is stored.
    thread_id: Option<String>,
    /// The folder whose config the title conversation is read and started under: the session's
    /// own where it is live, else a scratch folder of the pass's.
    folder: PassFolder,
    /// The session's model, which the title turn runs on where the small title model is not
    /// offered; `None` at rest, where the home's default runs.
    session_model: Option<String>,
    /// The pass's prompt.
    prompt: String,
}

/// How a title conversation's start went: a name the conversation already had, or the
/// conversation started with the effort its turn runs at.
enum TitleThread {
    /// The person's own terminal named the conversation.
    Named(String),
    /// A throwaway conversation started.
    Started {
        /// The conversation's meter, at the model and tier its start named.
        meter: Box<CopyTurnMeter>,
        /// The effort its turn runs at, `None` on the session's own model.
        effort: Option<&'static str>,
    },
}

// The model a title conversation's start answers it runs.
#[derive(Deserialize)]
struct StartedTitleThread {
    model: Option<String>,
}

impl CodexDriver {
    /// Executes a check on a detached connection to the requesting account. The pass has
    /// no hooks or MCP servers and never touches the agent's conversation.
    pub(crate) async fn run_hook_model(
        &self,
        request: HookModelRequest,
    ) -> Result<String, DriverError> {
        let parts = self.parts()?;
        let dispatch = request.dispatch;
        let check = || {
            dispatch
                .check()
                .map_err(|reason| DriverError::Internal(reason.into()))
        };
        check()?;
        let service = tokio::select! {
            biased;
            () = dispatch.cancel.cancelled() => {
                return Err(DriverError::Internal("The hook was canceled.".into()));
            }
            started = async {
                let service = self.registry.session_service(
                    request.session_id,
                    &dispatch.account,
                    CodexConversationHome::Account,
                ).await?;
                check()?;
                service.ensure_started(service.dependencies().startup_timeout).await?;
                Ok::<_, DriverError>(service)
            } => started?,
        };
        check()?;
        let filing = SessionUsageFiling {
            usage: Arc::clone(&parts.ports.usage),
            session_id: request.session_id,
            binding_id: request.binding_id,
            provider_account_id: dispatch.account.clone(),
            pricing: CodexRecorderPricing::new(Arc::clone(&parts.pricing)),
        };
        let pass = PassRequest {
            admission: None,
            hook: Some(dispatch.clone()),
            purpose: if request.is_agent {
                Pass::Agent
            } else {
                Pass::Prompt
            },
            session_id: request.session_id,
            service,
            thread_id: None,
            folder: PassFolder::Session(request.working_folder),
            session_model: Some(request.model),
            prompt: request.prompt,
        };
        let turn = run_on_service(pass, filing, dispatch.cancel, dispatch.deadline);
        self.tasks
            .spawn(turn)
            .await
            .map_err(internal)??
            .ok_or_else(|| DriverError::Internal("The hook ended without a model answer.".into()))
    }

    /// The session's name from its first exchange, drawn on the service of the account the
    /// session runs on: a name the person's own terminal gave its conversation first, else a pass
    /// there, on its live conversation's service, or at rest on its account's service, started
    /// for the pass in a scratch folder of its own; with a failed pass or no name, a one-shot pass
    /// of Codex's program on that account. `None` when both gave no name, the session never ran,
    /// once `cancel` fired, or once the pass ran past [`CODEX_NAMING_DEADLINE`], its turn then
    /// stopped as a cancel stops it. What either pass spent is recorded on `params.binding_id` as
    /// the session's own, each pass on a task of the driver's, so a cancel never drops it. Fails as
    /// the session pieces cannot be composed, the stored leg cannot be read, the one-shot pass's
    /// launch cannot be composed or the MCP servers it disables cannot be listed.
    pub(crate) async fn name_session(
        &self,
        params: NameSessionParams,
    ) -> Result<Option<String>, DriverError> {
        let parts = self.parts()?;
        let session_id = params.session_id;
        let filing = |provider_account_id: &ProviderAccountId| SessionUsageFiling {
            usage: Arc::clone(&parts.ports.usage),
            session_id,
            binding_id: params.binding_id.clone(),
            provider_account_id: provider_account_id.clone(),
            pricing: CodexRecorderPricing::new(Arc::clone(&parts.pricing)),
        };
        let cancel = params.cancel.clone();
        // One deadline over both passes: the one-shot pass gets what the one on the service left.
        let deadline = Instant::now() + CODEX_NAMING_DEADLINE;
        let prompt = compose_title_prompt(&params.first_message, &params.first_reply);
        // The one-shot pass runs on the session's own account, live or at rest.
        let (service, session_model, account) = if let Some(conversation) =
            self.sessions.views.conversation(session_id)
        {
            let request = PassRequest {
                admission: None,
                hook: None,
                purpose: Pass::Title,
                session_id,
                service: Arc::clone(&conversation.service),
                thread_id: Some(conversation.thread_id),
                folder: PassFolder::Session(conversation.working_directory),
                session_model: Some(conversation.model.clone()),
                prompt: prompt.clone(),
            };
            let account = conversation.provider_account_id;
            let pass = run_on_service(request, filing(&account), cancel.clone(), deadline);
            if let Some(name) = self.draw_on_service(session_id, pass).await {
                return Ok(Some(name));
            }
            (conversation.service, Some(conversation.model), account)
        } else {
            let leg = tokio::select! {
                () = cancel.cancelled() => return Ok(None),
                () = tokio::time::sleep_until(deadline) => return Ok(None),
                leg = self.read_session_leg(session_id) => leg?,
            };
            // A session that never ran has no exchange to name.
            let Some(leg) = leg else {
                return Ok(None);
            };
            let home = CodexConversationHome::checked(&leg.runtime_metadata)?;
            let (account, thread_id) = (leg.spawn_config.provider_account_id, leg.resume_handle);
            let service = tokio::select! {
                () = cancel.cancelled() => return Ok(None),
                () = tokio::time::sleep_until(deadline) => return Ok(None),
                service = self.registry.session_service(session_id, &account, home) => service?,
            };
            // Started now, as the rename that follows would start it.
            let started = tokio::select! {
                () = cancel.cancelled() => return Ok(None),
                () = tokio::time::sleep_until(deadline) => return Ok(None),
                started = service.ensure_started(service.dependencies().startup_timeout) => {
                    started
                }
            };
            match started {
                Ok(()) => {
                    let (service, prompt) = (Arc::clone(&service), prompt.clone());
                    let (filing, cancel) = (filing(&account), cancel.clone());
                    let pass = async move {
                        let dependencies = service.dependencies();
                        let scratch = ReadFolder::create(
                            &dependencies.data_folder,
                            dependencies
                                .guest
                                .as_deref()
                                .map(|home| (home, &dependencies.spawner)),
                            &[crate::DESCRIPTOR.id, "naming"],
                        )
                        .await
                        .map_err(CodexError::Driver)?;
                        let request = PassRequest {
                            admission: None,
                            hook: None,
                            purpose: Pass::Title,
                            session_id,
                            service,
                            thread_id,
                            folder: PassFolder::Private(scratch),
                            session_model: None,
                            prompt,
                        };
                        run_on_service(request, filing, cancel, deadline).await
                    };
                    if let Some(name) = self.draw_on_service(session_id, pass).await {
                        return Ok(Some(name));
                    }
                }
                Err(error) => tracing::info!(
                    error = &error as &(dyn std::error::Error + 'static),
                    %session_id,
                    "a resting codex session's service did not start for its naming pass"
                ),
            }
            (service, None, account)
        };
        // The fallback is a new paid call. A login can change while its scratch folder,
        // server list or detached connection is being prepared.
        loop {
            let selected = tokio::select! {
                () = cancel.cancelled() => return Ok(None),
                () = tokio::time::sleep_until(deadline) => return Ok(None),
                payer = self.title_payer(session_id, &service, &account) => payer?,
            };
            let check = async {
                tokio::select! {
                    () = cancel.cancelled() => Ok(false),
                    () = tokio::time::sleep_until(deadline) => Ok(false),
                    payer = self.title_payer(session_id, &service, &account) => {
                        Ok::<_, DriverError>(payer? == selected)
                    }
                }
            };
            let prepare = |admission| async {
                let target = if service.home().kind == CodexHomeKind::Switching {
                    tokio::select! {
                        () = cancel.cancelled() => return Ok(None),
                        () = tokio::time::sleep_until(deadline) => return Ok(None),
                        target = self.registry.session_service(
                            session_id, &selected, CodexConversationHome::Account,
                        ) => target?,
                    }
                } else {
                    Arc::clone(&service)
                };
                let filing = filing(&selected);
                let prompt = prompt.clone();
                let model = session_model.clone();
                let cancel = cancel.clone();
                let one_shot = self.tasks.spawn(async move {
                    one_shot::name_in_one_shot(
                        &target,
                        &prompt,
                        model.as_deref(),
                        deadline,
                        &cancel,
                        filing,
                        admission,
                    )
                    .await
                });
                Ok::<_, DriverError>(one_shot.await.map_err(internal)??)
            };
            if let Some(named) = PassAdmission::run(check, prepare).await? {
                return named;
            }
            if cancel.is_cancelled() || Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }

    async fn title_payer(
        &self,
        session: SessionId,
        service: &CodexService,
        pinned: &ProviderAccountId,
    ) -> Result<ProviderAccountId, DriverError> {
        if service.home().kind != CodexHomeKind::Switching {
            return Ok(pinned.clone());
        }
        // A replacement can own the live session by the time the first pass ends.
        let live = self.sessions.views.conversation(session);
        let current = live.as_ref().map_or(service, |view| view.service.as_ref());
        current
            .dependencies()
            .switching
            .wait_for_held_switch_to_land()
            .await;
        if live.is_some()
            && let Some(payer) = current.provider_account_id()
        {
            return Ok(payer);
        }
        // A resting conversation's binding can move even when its service stays down.
        self.read_session_leg(session)
            .await?
            .map(|leg| leg.spawn_config.provider_account_id)
            .ok_or_else(crate::account::switch::changed_service)
    }

    /// Tells Codex the name the session goes by: on its live conversation, else on its stored
    /// one, on the service of the account its leg ran on, started for the call; a session that
    /// never ran has no conversation to name and answers at once. Fails as the stored leg cannot be
    /// read, the service cannot start, or Codex refuses the name, an archived conversation among
    /// them.
    pub(crate) async fn tell_session_name(
        &self,
        session_id: SessionId,
        name: String,
        is_automatic: bool,
    ) -> Result<(), DriverError> {
        let Some((service, thread_id)) = self.session_conversation(session_id).await? else {
            return Ok(());
        };
        let connection = service.connection()?;
        // A terminal can have named the conversation while the pass was running.
        if is_automatic
            && terminal_name(&service, &connection, &thread_id)
                .await?
                .is_some()
        {
            return Ok(());
        }
        connection
            .request(
                THREAD_NAME_SET_METHOD,
                &ThreadSetNameParams { name, thread_id },
            )
            .await?;
        Ok(())
    }

    // The lead's stored Codex conversation, if it has run here.
    pub(super) async fn read_session_leg(
        &self,
        session_id: SessionId,
    ) -> Result<Option<RuntimeBinding>, DriverError> {
        self.ports
            .run_engine
            .require_port()
            .map_err(internal)?
            .read_session_leg(session_id, crate::DESCRIPTOR.provider_id(), None)
            .await
            .map_err(DriverError::Internal)
    }

    // The name `pass` drew on a service, run on a task of its own, so a caller that stops waiting
    // still has its turn stopped and what it spent recorded; `None`, logged, where it failed.
    async fn draw_on_service(
        &self,
        session_id: SessionId,
        pass: impl Future<Output = Result<Option<String>, CodexError>> + Send + 'static,
    ) -> Option<String> {
        match self.tasks.spawn(pass).await {
            Ok(Ok(named)) => named,
            Ok(Err(error)) => {
                tracing::info!(
                    error = &error as &(dyn std::error::Error + 'static),
                    %session_id,
                    "a codex session's name could not be drawn on its service"
                );
                None
            }
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    %session_id,
                    "a codex session's naming pass on its service ended unfinished"
                );
                None
            }
        }
    }
}

// The session's first message and the reply, under the naming instructions; a message of files
// alone is said to be files, so its stand-in words are not read as the person's.
fn compose_title_prompt(first_message: &NamingFirstMessage, first_reply: &str) -> String {
    let opening = match first_message {
        NamingFirstMessage::Words(words) => format!("The person's message:\n{words}"),
        NamingFirstMessage::FilesAlone(carried) => {
            format!("The person sent files with no message: {carried}.")
        }
    };
    format!("{TITLE_INSTRUCTIONS}\n\n{opening}\n\nThe reply:\n{first_reply}")
}

// The schema the pass's answer meets: one title.
fn title_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "title": { "type": "string" } },
        "required": ["title"],
        "additionalProperties": false,
    })
}

// The title an answer holds, trimmed; `None` for one that holds none or runs past the cap.
fn read_title(answer: &str) -> Option<String> {
    if answer.len() > TITLE_ANSWER_MAX_BYTES {
        return None;
    }
    let title = serde_json::from_str::<TitleAnswer>(answer.trim())
        .ok()?
        .title;
    let title = title.trim();
    (!title.is_empty()).then(|| title.to_owned())
}

// Only the person's own service may hold a name their terminal gave.
async fn terminal_name(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> Result<Option<String>, CodexError> {
    if service.kind() != CodexServiceKind::Joined {
        return Ok(None);
    }
    Ok(
        request_thread_reading(connection, thread_id, CODEX_REQUEST_TIMEOUT)
            .await?
            .and_then(|reading| reading.name),
    )
}

// The name the person's own terminal gave a joined service's conversation, else one drawn on a
// throwaway conversation of `request`'s service over a connection of its own, its spend filed
// through `filing`; `None` once `cancel` fired or `deadline` passed.
async fn run_on_service(
    request: PassRequest,
    mut filing: SessionUsageFiling,
    cancel: CancellationToken,
    deadline: Instant,
) -> Result<Option<String>, CodexError> {
    let (events, frames) = CodexDetachedFrames::new();
    let (payer, connection) = tokio::select! {
        biased;
        () = cancel.cancelled() => return Ok(None),
        () = tokio::time::sleep_until(deadline) => return Ok(None),
        ready = async {
            let service = &request.service;
            // A switching home may have accepted a new login since the session view was read.
            let _lease = if service.home().kind == CodexHomeKind::Switching {
                let lease = service.dependencies().switching.lease_copy_turn(service).await?;
                filing.provider_account_id = service.provider_account_id()
                    .ok_or_else(crate::account::switch::changed_service)
                    .map_err(CodexError::Driver)?;
                Some(lease)
            } else {
                None
            };
            let payer = QuietPayer::prepare(
                service, &filing.provider_account_id, &request.folder,
            ).await?;
            let connection = request.service.open_detached_connection(events).await?;
            Ok::<_, CodexError>((payer, connection))
        } => ready?,
    };
    let result = run_pass(
        connection, frames, &request, &payer, filing, &cancel, deadline,
    )
    .await;
    if let PassFolder::Private(folder) = request.folder {
        let verified = folder.verify().await;
        folder.remove().await;
        verified.map_err(CodexError::Driver)?;
    }
    result
}

// The answer from `request`'s conversation over `connection`, whose notifications arrive on
// `frames`, as `start_pass_thread` starts it, each usage reading filed through `filing`; `None`
// once `cancel` fired or `deadline` passed, either of which stops its turn and files what it
// received by then. The connection is let go of as the pass ends, which ends its ephemeral
// conversation, so the service can unload it.
async fn run_pass(
    connection: CodexAppServerConnection,
    mut frames: CodexDetachedReceiver,
    request: &PassRequest,
    payer: &QuietPayer,
    mut filing: SessionUsageFiling,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<Option<String>, CodexError> {
    let (connection, frames, filing) = (&connection, &mut frames, &mut filing);
    run_naming_pass_until(cancel, deadline, |stop| async move {
        run_pass_until_stopped(connection, frames, request, payer, filing, &stop, deadline).await
    })
    .await
}

// `run_pass` until `stop` fires: a turn the pass leaves before it ends is stopped first, one
// stopped during its start once the start named it, and the readings it received are filed.
async fn run_pass_until_stopped(
    connection: &CodexAppServerConnection,
    frames: &mut CodexDetachedReceiver,
    request: &PassRequest,
    payer: &QuietPayer,
    filing: &mut SessionUsageFiling,
    stop: &CancellationToken,
    deadline: Instant,
) -> Result<Option<String>, CodexError> {
    let overflow = frames.overflow();
    let mut guards = payer.start_guards(stop);
    guards.push(&overflow);
    let requests = payer.requests(connection, &guards, deadline);
    let requests = match &request.hook {
        Some(dispatch) => requests.for_hook(dispatch)?,
        None => requests,
    };
    let started = tokio::select! {
        biased;
        () = stop.cancelled() => return Ok(None),
        started = start_pass_thread(connection, request, requests) => started?,
    };
    let (mut meter, effort) = match started {
        TitleThread::Named(name) => return Ok(Some(name)),
        TitleThread::Started { meter, effort } => (meter, effort),
    };
    if let Some(admission) = &request.admission
        && (!admission.admit().await || stop.is_cancelled())
    {
        return Ok(None);
    }
    // Yield setup to a new login. The isolated fallback waits outside this turn lease.
    if request.service.home().kind == CodexHomeKind::Switching
        && request
            .service
            .dependencies()
            .switching
            .held_login()
            .is_some()
    {
        return Ok(None);
    }
    let title_thread_id = meter.thread_id.clone();
    let (service, folder) = (&*request.service, request.folder.path());
    // Each exported response on the pass's thread is filed where its stream files.
    service
        .dependencies()
        .exports
        .copy_thread(service.id(), &title_thread_id, filing, folder);
    let mut turn = compose_quiet_turn(
        title_thread_id.clone(),
        request.prompt.clone(),
        effort,
        match &request.purpose {
            Pass::Title => Some(title_schema()),
            Pass::Generate { schema, .. } => Some(Value::Object(schema.clone())),
            Pass::Prompt | Pass::Agent => Some(Value::Object(hook_decision_schema())),
        },
    );
    if let Some(dispatch) = &request.hook {
        // Codex may resolve an alias at thread start. Send the saved handler's
        // original selection on the paid turn as well.
        turn.model.clone_from(&request.session_model);
        if stop.is_cancelled() || dispatch.check().is_err() {
            return Ok(None);
        }
    }
    let start = async {
        let reply = requests.request(TURN_START_METHOD, &turn).await?;
        read_turn_id(&reply, TURN_START_METHOD)
    };
    let started = frames
        .await_start(connection, &title_thread_id, start, stop.cancelled())
        .await;
    let turn_id = match started {
        Ok(Some(id)) => id,
        result => {
            file_received_usage(frames, &mut meter, filing, service, folder).await;
            return result;
        }
    };
    let read = read_detached_turn(
        frames,
        &mut meter,
        filing,
        service,
        folder,
        stop.cancelled(),
    );
    let Some(read) = read.await else {
        stop_detached_turn(connection, &title_thread_id, async { Ok(turn_id) }).await;
        file_received_usage(frames, &mut meter, filing, service, folder).await;
        frames.check()?;
        return Ok(None);
    };
    if request.purpose != Pass::Title && !CopyTurn::is_completed(read.turn.as_ref()) {
        let failure = CopyTurnFailure::of(read.turn.as_ref().and_then(|turn| turn.error.as_ref()));
        return Err(CodexError::Transport {
            detail: failure.to_string(),
            cause: Some(Box::new(failure)),
        });
    }
    Ok(if request.purpose == Pass::Title {
        read.answer.as_deref().and_then(read_title)
    } else {
        read.answer
    })
}

// A name a joined service's conversation already has, else a throwaway conversation started over
// `connection` that runs read-only on the small title model where the account's catalog offers
// it, with no environment, tool, MCP server, hook or feature, unloaded as soon as its connection
// drops and marked the driver's own on the service, so its frames reach no session and are no
// fault. Fails closed when the config naming the MCP servers cannot be read or the start does not
// answer read-only.
async fn start_pass_thread(
    connection: &CodexAppServerConnection,
    request: &PassRequest,
    requests: CodexRequests<'_>,
) -> Result<TitleThread, CodexError> {
    if let Some(thread_id) = &request.thread_id
        && let Some(given) = terminal_name(&request.service, connection, thread_id).await?
    {
        return Ok(TitleThread::Named(given));
    }
    let (thread_id, reply, title_model, ()) = start_quiet_thread(
        requests,
        &request.service,
        request.folder.path(),
        request.session_model.as_deref(),
        Some(&request.purpose),
        |_| (),
    )
    .await?;
    // Codex resolves the model from the conversation's config, so its start names what it runs.
    let model = read_codex_object::<StartedTitleThread>(reply.get())
        .and_then(|started| started.model)
        .or(title_model.model);
    let declared_tier = read_codex_declared_tier(request.session_id, &reply);
    Ok(TitleThread::Started {
        meter: Box::new(CopyTurnMeter::new(
            thread_id,
            model.as_deref(),
            declared_tier.as_ref(),
        )),
        effort: title_model.effort,
    })
}

#[cfg(test)]
mod tests;
