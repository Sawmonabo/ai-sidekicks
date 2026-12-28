//! The payer, working directory and requests of one ephemeral conversation.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::text::is_within_length;
use sidekicks_provider::account::read_folder::ReadFolder;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{CODEX_SMALL_MODEL, CODEX_SMALL_MODEL_EFFORT, Pass, lockdown};
use crate::app_server_protocol::{
    AskForApproval, SandboxMode, THREAD_START_METHOD, ThreadSource, ThreadStartParams,
};
use crate::attachments::compose_codex_text_input;
use crate::capabilities::{find_codex_model_row, read_codex_turn_catalog};
use crate::config_read::{CodexConfigRead, read_codex_config};
use crate::service::command::CommandHome;
use crate::service::command_line::compose_own_thread_unload;
use crate::service::home::CodexHomeKind;
use crate::service::process::{LaunchFolders, ServiceLaunchCheck};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::session::errors::CodexError;
use crate::thread::settings::CodexTurnStartParams;
use crate::thread::settings::memories::{
    CODEX_LEGACY_MEMORIES_FEATURE_KEY, is_codex_legacy_memories_key_set,
};
use crate::thread::view::{read_thread, read_thread_sandbox_type};
use crate::transport::connection::{CodexAppServerConnection, CodexRequests};

/// What a title conversation is started from, as Codex names its own title pass's.
const TITLE_THREAD_SOURCE: &str = "thread_title";

/// The sandbox a title conversation's start must answer it runs under.
const READ_ONLY_SANDBOX_TYPE: &str = "readOnly";

/// The model and effort a title turn runs on.
pub(crate) struct TitleModel {
    /// The model, `None` for the home's default.
    pub(crate) model: Option<String>,
    /// The effort, `None` for the model's own.
    pub(crate) effort: Option<&'static str>,
}

/// Keep a private working folder selected through both starts and the turn.
pub(super) enum PassFolder {
    /// The existing session's project.
    Session(PathBuf),
    /// A fresh directory for an isolated pass.
    Private(ReadFolder),
}

impl PassFolder {
    /// The working directory sent to Codex.
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Session(path) => path,
            Self::Private(folder) => folder.path(),
        }
    }
}

/// Keep the same primary connection and payer through the detached turn's end or interruption.
pub(crate) struct QuietPayer {
    _lease: CodexTurnLease,
    disconnected: CancellationToken,
    payment: Option<CancellationToken>,
    key: Option<CancellationToken>,
    check: Option<ServiceLaunchCheck>,
}

impl QuietPayer {
    /// Select the original home before waiting for service startup.
    pub(super) async fn prepare(
        service: &CodexService,
        account: &ProviderAccountId,
        folder: &PassFolder,
    ) -> Result<Self, CodexError> {
        let mut home = CommandHome::for_payer(service, Some(account)).await?;
        if let PassFolder::Private(folder) = folder {
            home.use_working_folder(service, folder)?;
        }
        service
            .ensure_started(service.dependencies().startup_timeout)
            .await?;
        let primary = service.connection()?;
        Self::hold(service, account, &primary, home.check)
    }

    /// A personal terminal has no managed payer. Otherwise require the original account.
    pub(crate) fn hold(
        service: &CodexService,
        account: &ProviderAccountId,
        primary: &CodexAppServerConnection,
        check: Option<ServiceLaunchCheck>,
    ) -> Result<Self, CodexError> {
        let (lease, payment) = if service.home().kind == CodexHomeKind::PersonalFolder {
            (service.lease_turn(), None)
        } else {
            let lease = service.hold_payer(account, primary)?;
            let payment = service
                .current_payment(account, primary)
                .filter(|_| {
                    check
                        .as_ref()
                        .is_some_and(|check| check.admission.is_some() && !check.is_withdrawn())
                })
                .ok_or_else(|| CodexError::Transport {
                    detail: "The Codex account is no longer available for this request.".to_owned(),
                    cause: None,
                })?;
            (lease, Some(payment))
        };
        Ok(Self {
            _lease: lease,
            disconnected: primary.disconnected(),
            payment,
            key: service.dependencies().switching.key_start(service, account),
            check,
        })
    }

    /// A registration can be withdrawn before its service starts to retire.
    pub(crate) fn guards<'a>(&'a self, stop: &'a CancellationToken) -> Vec<&'a CancellationToken> {
        let mut guards = vec![stop, &self.disconnected];
        guards.extend(self.payment.as_ref());
        if let Some(check) = &self.check {
            guards.push(&check.withdrawing);
            guards.extend(check.admission.as_deref());
        }
        guards
    }

    /// Replacing a key prevents new starts while accepted turns retain their receipts.
    pub(crate) fn start_guards<'a>(
        &'a self,
        stop: &'a CancellationToken,
    ) -> Vec<&'a CancellationToken> {
        let mut guards = self.guards(stop);
        guards.extend(self.key.as_ref());
        guards
    }

    /// Use the same writer check for every setup request and both starts.
    pub(crate) fn requests<'a>(
        &'a self,
        connection: &'a CodexAppServerConnection,
        guards: &'a [&'a CancellationToken],
        deadline: Instant,
    ) -> CodexRequests<'a> {
        CodexRequests::selected(
            connection,
            guards,
            self.check.as_ref().map(|check| &check.folders),
            deadline,
        )
    }
}

impl CommandHome {
    /// Personal folders have no account directory to select alongside the private one.
    pub(super) fn use_working_folder(
        &mut self,
        service: &CodexService,
        folder: &ReadFolder,
    ) -> Result<(), CodexError> {
        if self.target.kind == CodexHomeKind::PersonalFolder {
            self.check = Some(service.launch_check_for(LaunchFolders::Read(folder.selection())));
            Ok(())
        } else {
            self.use_folder(folder)
        }
    }
}

/// Turns off hooks and tool servers for a short-lived thread that must unload on unsubscribe.
/// Fails if Codex cannot list its configuration in this folder.
pub(crate) async fn compose_quiet_thread_config<'a>(
    connection: impl Into<CodexRequests<'a>>,
    folder: &Path,
) -> Result<Map<String, Value>, CodexError> {
    let config = read_codex_config::<Map<String, Value>>(connection, Some(folder), false).await?;
    Ok(quiet_thread_config_from_read(&config))
}

/// Apply the same lockdown when a durable copy needs this read for its generation policy.
pub(crate) fn quiet_thread_config_from_read(
    config: &CodexConfigRead<Map<String, Value>>,
) -> Map<String, Value> {
    let server_names = lockdown::read_config_server_names(&config.config);
    let mut overrides = lockdown::compose_lockdown_overrides(&server_names);
    if is_codex_legacy_memories_key_set(config) {
        overrides.push((
            CODEX_LEGACY_MEMORIES_FEATURE_KEY.to_owned(),
            Value::Bool(false),
        ));
    }
    overrides.push(compose_own_thread_unload());
    overrides.into_iter().collect()
}

/// Read the tool configuration before choosing a model. The same payer must still
/// own the subsequent thread start, and Codex must confirm a read-only sandbox.
pub(crate) async fn start_quiet_thread<T>(
    requests: CodexRequests<'_>,
    service: &CodexService,
    folder: &Path,
    session_model: Option<&str>,
    pass: Option<&Pass>,
    register: impl FnOnce(&str) -> T,
) -> Result<(String, Box<serde_json::value::RawValue>, TitleModel, T), CodexError> {
    let mut config = compose_quiet_thread_config(requests, folder).await?;
    let choice = if matches!(pass, Some(Pass::Title)) {
        choose_title_model(Some(requests), session_model).await
    } else {
        TitleModel {
            model: session_model.map(str::to_owned),
            effort: None,
        }
    };
    if let Some(Pass::Generate { overrides, .. }) = pass {
        config.extend(overrides.clone());
    }
    let agent = matches!(pass, Some(Pass::Agent));
    if agent {
        config.insert(
            crate::thread::settings::SHELL_TOOL_FEATURE_KEY.to_owned(),
            Value::Bool(true),
        );
    }
    // Its frames reach the service's own connection too, held until it is marked.
    let claim = service.begin_thread_claim();
    let params = ThreadStartParams {
        model: choice.model.clone(),
        model_provider: pass
            .is_none()
            .then(|| crate::config_read::OPENAI_PROVIDER_ID.to_owned()),
        cwd: Some(folder.to_string_lossy().into_owned()),
        ephemeral: Some(true),
        sandbox: Some(SandboxMode::ReadOnly),
        approval_policy: Some(AskForApproval::Never),
        runtime_workspace_roots: (!agent).then(Vec::new),
        environments: (!agent).then(Vec::new),
        dynamic_tools: Some(Vec::new()),
        selected_capability_roots: Some(Vec::new()),
        thread_source: matches!(pass, Some(Pass::Title))
            .then(|| ThreadSource(TITLE_THREAD_SOURCE.to_owned())),
        config: Some(config),
        ..ThreadStartParams::default()
    };
    let reply = requests.request(THREAD_START_METHOD, &params).await?;
    let thread_id = read_thread(&reply, THREAD_START_METHOD)?.id;
    // A window start retains its exact billing thread for late exports. Check
    // that ID before either registry keeps it and before sending a paid turn.
    if pass.is_none() && !is_within_length(&thread_id, 1, EVENT_FIELD_MAX_LEN) {
        return Err(CodexError::Transport {
            detail: "Codex's window-start thread ID does not fit the usage record.".to_owned(),
            cause: None,
        });
    }
    // Codex can report a warm-up even if its sandbox or model fails admission.
    let registration = register(&thread_id);
    claim.mark_own(thread_id.clone());
    if read_thread_sandbox_type(&reply).as_deref() != Some(READ_ONLY_SANDBOX_TYPE) {
        return Err(CodexError::Transport {
            detail: "Codex did not start the temporary conversation read-only.".to_owned(),
            cause: None,
        });
    }
    Ok((thread_id, reply, choice, registration))
}

/// A single text turn under the temporary thread's lockdown.
pub(crate) fn compose_quiet_turn(
    thread_id: String,
    prompt: String,
    effort: Option<&str>,
    output_schema: Option<Value>,
) -> CodexTurnStartParams {
    CodexTurnStartParams {
        additional_context: None,
        cyber_access_program: None,
        skill_pack: Arc::default(),
        thread_id,
        input: vec![compose_codex_text_input(prompt)],
        approvals_reviewer: None,
        collaboration_mode: None,
        model: None,
        client_user_message_id: None,
        turn_trigger: None,
        root_turn_id: None,
        output_schema,
        effort: effort.map(|effort| effort.parse().expect("a built-in effort")),
        service_tier: None,
        service_tier_for_turn: None,
        // The turn keeps the thread's original environment.
        environments: None,
    }
}

/// Picks Codex's small model when listed, otherwise the supplied model or its own default.
pub(crate) async fn choose_title_model(
    connection: Option<CodexRequests<'_>>,
    session_model: Option<&str>,
) -> TitleModel {
    let is_offered = match connection {
        Some(connection) => match read_codex_turn_catalog(connection, None, None).await {
            Ok((models, _)) => find_codex_model_row(&models, CODEX_SMALL_MODEL)
                .is_some_and(|row| row.native_id().as_str() == CODEX_SMALL_MODEL),
            Err(error) => {
                tracing::info!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "Codex’s model catalog could not be read for a short turn"
                );
                false
            }
        },
        None => false,
    };
    if is_offered {
        return TitleModel {
            model: Some(CODEX_SMALL_MODEL.to_owned()),
            effort: Some(CODEX_SMALL_MODEL_EFFORT),
        };
    }
    TitleModel {
        model: session_model.map(str::to_owned),
        effort: None,
    }
}
