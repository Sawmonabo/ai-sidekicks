//! Recorded workflow processes. The shell parser sees only the author's line and placeholders.
//! The approval check sees the command about to run and a separate, scrubbed rendering.

use std::collections::HashMap;
use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::process::Stdio;
use std::sync::Arc;

use futures::future::BoxFuture;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{
    EnvironmentNameRefusalReason, EnvironmentValueMeasure, environment_name_refusal,
};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::workflow::definition::expression_template::{
    TemplatePart, TemplateText, read_template,
};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepProcessExit;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::wsl::WslStream;
use sidekicks_platforms::{
    ChildExit, ChildTree, EnvironmentValueLimits, PathRules, Spawner, command_from_argv,
    command_shell, read_child_exit, read_environment_value_limits, shell_line_argv,
};
use sidekicks_policy::shell_commands::fills::{
    CommandLineFills, FILL_VARIABLE_PREFIX, FillRefusal, fill_variable_name, shell_expansion_limit,
    shell_line_over_limit,
};
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_policy::shell_commands::shell_grammar_for_program;
use sidekicks_provider::driver::child_records::{
    DaemonChildRecords, RecordedChild, spawn_recorded_child,
};
use sidekicks_provider::driver::command_sandbox::{
    GuestStepServices, SandboxCommand, SandboxInput, SandboxRequest, StepCommands,
    TEMPORARY_FOLDER_VARIABLES,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::process_exit::compose_process_exit;
use sidekicks_provider::spawn_environment::{
    ProviderEnvironmentRequest, ReservedEnvironmentNames, SessionEnvironment,
    build_conversation_command_environment, build_project_command_environment,
};
use sidekicks_std::output_tail::OutputTail;
use sidekicks_workflow::engine::ports::{
    PortError, StepCommand, StepDeclined, StepLaunch, StepProcess, StepProcessEnd,
    StepProcessLauncher,
};
use sidekicks_workflow::runs::step_action::{StepAction, StepActionCheck, StepActionVerdict};
use sidekicks_workflow::secrets::redaction::RunRedaction;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::daemon::machine_settings::file::MachineSettingsFile;

mod distribution;
mod limits;
use limits::{check_environment, check_start, too_large};

enum Drivers {
    Local(Arc<ProviderRegistry>, Arc<MachineSettingsFile>),
    Guest(HashMap<ProviderId, Arc<dyn StepCommands>>),
}

impl Drivers {
    fn lookup(&self, id: &ProviderId) -> Result<Arc<dyn StepCommands>, PortError> {
        match self {
            Self::Local(providers, _) => Ok(providers.lookup(id)?),
            Self::Guest(drivers) => drivers
                .get(id)
                .cloned()
                .ok_or_else(|| "The workflow provider is unavailable in this distribution.".into()),
        }
    }
    fn descriptor(
        &self,
        id: &ProviderId,
    ) -> Result<&'static sidekicks_provider::driver::ProviderDescriptor, PortError> {
        match self {
            Self::Local(providers, _) => Ok(providers.descriptor(id)?),
            Self::Guest(_) => crate::provider_table::descriptor_of(id.as_str())
                .ok_or_else(|| "The workflow provider is unavailable in this distribution.".into()),
        }
    }
}

/// The command and program launcher shared by the engine's step drivers.
pub(super) struct StepLauncher {
    providers: Drivers,
    spawner: Spawner,
    records: Arc<dyn DaemonChildRecords>,
    shell_lines: Arc<ShellLineReadingBound>,
    base_environment: sidekicks_platforms::LoginEnvironment,
    reserved_names: ReservedEnvironmentNames,
}

impl StepLauncher {
    /// Uses the current login environment and the providers' own shell selections.
    pub(super) fn new(
        providers: Arc<ProviderRegistry>,
        settings: Arc<MachineSettingsFile>,
        spawner: Spawner,
        records: Arc<dyn DaemonChildRecords>,
        shell_lines: Arc<ShellLineReadingBound>,
        base_environment: sidekicks_platforms::LoginEnvironment,
    ) -> Self {
        let descriptors = providers
            .drivers()
            .map(|(id, _)| providers.descriptor(id).expect("the driver is registered"))
            .collect::<Vec<_>>();
        let reserved_names = ReservedEnvironmentNames::of_providers(&descriptors);
        Self {
            providers: Drivers::Local(providers, settings),
            spawner,
            records,
            shell_lines,
            base_environment,
            reserved_names,
        }
    }

    /// Uses each driver's registered sandbox over the distribution's own process services.
    pub(super) fn in_distribution(services: GuestStepServices) -> io::Result<Self> {
        let drivers = crate::provider_table::PROVIDER_REGISTRATIONS
            .iter()
            .map(|provider| {
                (
                    provider.descriptor.provider_id(),
                    (provider.guest_steps)(services.clone()),
                )
            })
            .collect();
        Ok(Self {
            providers: Drivers::Guest(drivers),
            spawner: services.spawner,
            records: services.records,
            shell_lines: Arc::new(ShellLineReadingBound::new(
                sidekicks_platforms::read_command_argument_limit()?,
            )),
            base_environment: services.environment,
            reserved_names: ReservedEnvironmentNames::of_providers(
                crate::provider_table::PROVIDERS,
            ),
        })
    }

    /// Keeps the provider's sandbox and the recorded child in the same distribution.
    pub(super) async fn serve_stdio(
        &self,
        provider: &ProviderId,
        stream: WslStream,
    ) -> io::Result<()> {
        let driver = self.providers.lookup(provider).map_err(io::Error::other)?;
        sidekicks_provider::wsl::serve_sandboxed_stdio(
            stream,
            driver.as_ref(),
            &self.spawner,
            &self.records,
        )
        .await
    }

    fn environment(&self, launch: &StepLaunch) -> Result<Vec<(String, String)>, PortError> {
        let session = SessionEnvironment {
            base: &self.base_environment.snapshot(),
            every_project_rows: &[],
            project_rows: &launch.environment_rows,
            reserved_names: &self.reserved_names,
            rules: PathRules::NATIVE,
        };
        let mut environment = match &launch.provider {
            Some(id) => build_conversation_command_environment(&ProviderEnvironmentRequest {
                session,
                descriptor: self.providers.descriptor(id)?,
                deny_env_vars: &[],
                credential_homes: &[],
            })?,
            None => build_project_command_environment(&session),
        };
        for (name, value) in &launch.environment {
            if matches!(
                environment_name_refusal(name),
                Some(
                    EnvironmentNameRefusalReason::NotAName | EnvironmentNameRefusalReason::SetByApp
                )
            ) || self
                .reserved_names
                .names()
                .iter()
                .any(|reserved| reserved.eq_ignore_ascii_case(name))
                || name.to_ascii_uppercase().starts_with(FILL_VARIABLE_PREFIX)
            {
                return Err("A step environment variable has an invalid or reserved name.".into());
            }
            set_variable(&mut environment, name.clone(), value);
        }
        Ok(environment)
    }

    async fn shell(
        &self,
        launch: &StepLaunch,
        template: &str,
        fills: &[SecretString],
        environment: &mut Vec<(String, String)>,
        limits: EnvironmentValueLimits,
    ) -> Result<Vec<OsString>, PortError> {
        let shell = match &launch.provider {
            Some(id) => self.providers.lookup(id)?.command_shell(),
            None => command_shell(),
        }
        .map_err(|error| unknown_shell(error.to_string()))?;
        let grammar = shell_grammar_for_program(&shell).ok_or_else(|| {
            unknown_shell(format!("The shell {} is not recognized.", shell.display()))
        })?;
        let shell_limit = shell_expansion_limit(grammar);
        for (index, value) in fills.iter().enumerate() {
            set_variable(environment, fill_variable_name(index + 1), value);
        }
        check_environment(environment, limits, shell_limit)?;
        let (line, shown_line) = match read_template(template)? {
            TemplateText::Literal(text) => (text.to_owned(), text.to_owned()),
            TemplateText::Expression(template) => {
                let mut values = fills.iter();
                let mut shown_line = String::new();
                for part in template.parts() {
                    match part {
                        TemplatePart::Text(text) => shown_line.push_str(text),
                        TemplatePart::Expression(_) => {
                            shown_line.push_str(
                                values
                                    .next()
                                    .expect("the evaluator returned one value per fill")
                                    .expose_secret(),
                            );
                        }
                    }
                }
                let command = CommandLineFills::new(&template);
                let private_names = launch
                    .environment
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>();
                let variables = std::mem::take(environment);
                let (line, variables) = self
                    .shell_lines
                    .read(command.line_length(), move |reader| {
                        let pairs = variables
                            .iter()
                            .map(|(key, value)| (key.as_str(), value.as_str()))
                            .collect::<Vec<_>>();
                        let private_names =
                            private_names.iter().map(String::as_str).collect::<Vec<_>>();
                        let line = command.fill_for_launch(reader, grammar, &pairs, &private_names);
                        (line, variables)
                    })
                    .await?;
                *environment = variables;
                let line = match line {
                    Err(error) if error.refusal == FillRefusal::ExpandedLineTooLong => {
                        return Err(too_large(
                            "total",
                            shell_limit.expect("only a bounded shell refuses expansion"),
                            EnvironmentValueMeasure::Utf16Units,
                        )
                        .into());
                    }
                    result => result?,
                };
                (line, shown_line)
            }
        };
        if let Some(bound) = shell_limit {
            let pairs = environment
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect::<Vec<_>>();
            if shown_line.encode_utf16().count() > bound
                || shell_line_over_limit(grammar, &line, &pairs)
            {
                return Err(too_large("total", bound, EnvironmentValueMeasure::Utf16Units).into());
            }
        }
        let argv = shell_line_argv(&shell, &line, !fills.is_empty());
        let action = StepAction::Command {
            line,
            shown_line: launch.redaction.scrub(&shown_line).into_owned(),
        };
        Self::approve(launch, action).await?;
        Ok(argv)
    }

    async fn approve(launch: &StepLaunch, action: StepAction) -> Result<(), PortError> {
        let verdict = launch
            .approval
            .check_step_action(StepActionCheck {
                session_id: launch.session_id,
                step: launch.step.clone(),
                requested_by: launch.requested_by.clone(),
                level: launch.permission_level,
                action,
                provider: launch.provider.clone(),
                cancel: launch.cancel.clone(),
                admission: launch.admission.clone(),
            })
            .await?;
        match verdict {
            StepActionVerdict::Allowed => Ok(()),
            StepActionVerdict::Declined { words, at } => Err(StepDeclined { words, at }.into()),
            StepActionVerdict::Refused { reason } => Err(reason.into()),
        }
    }

    async fn start(
        &self,
        launch: StepLaunch,
        guest_command: Option<String>,
    ) -> Result<RunningProcess, PortError> {
        let limits = read_environment_value_limits()?;
        let mut environment = self.environment(&launch)?;
        let (argv, temporary_folder) = match launch.command {
            StepCommand::Shell {
                ref template,
                ref fills,
            } => (
                self.shell(&launch, template, fills, &mut environment, limits)
                    .await?,
                None,
            ),
            StepCommand::Git(approved) => (approved.prepare(&mut environment).await?, None),
            StepCommand::Program(approved) => {
                let (argv, folder) = approved.into_parts();
                (argv, Some(folder))
            }
        };
        let mut scratch = None;
        let temporary_folder = if let Some(path) = temporary_folder {
            path
        } else {
            let folder = tokio::task::spawn_blocking(tempfile::tempdir).await??;
            let path = folder.path().to_path_buf();
            scratch = Some(folder);
            path
        };
        if launch.cancel.is_cancelled() {
            return Err("The step was canceled before it started.".into());
        }
        for name in TEMPORARY_FOLDER_VARIABLES {
            set_variable(
                &mut environment,
                name.to_owned(),
                &SecretString::from(temporary_folder.to_string_lossy().as_ref()),
            );
        }
        check_environment(&environment, limits, None)?;
        let sandboxed = launch.permission_level == PermissionLevel::Sandboxed;
        let sandbox_failure = |message: String| {
            let detail = launch.redaction.scrub(&message);
            DomainError::new(
                format!("The provider sandbox could not start. {detail}"),
                RefusalCode::WorkflowSandboxUnavailable,
            )
            .with_detail(json!({ "provider": launch.provider, "detail": detail }))
        };
        let SandboxCommand {
            mut command,
            input,
            overlay,
            lease,
        } = if sandboxed {
            let provider = launch
                .provider
                .as_ref()
                .ok_or_else(|| sandbox_failure("The workflow needs a provider.".to_owned()))?;
            let driver = self.providers.lookup(provider)?;
            let wrap = driver.sandbox_command(SandboxRequest {
                guest_command,
                argv,
                environment,
                temporary_folder,
                working_folder: launch.working_folder.clone(),
                input: SandboxInput::Step(launch.input),
            });
            tokio::select! {
                () = launch.cancel.cancelled() => {
                    return Err("The step was canceled before it started.".into());
                }
                result = wrap => result.map_err(|error| sandbox_failure(error.to_string()))?,
            }
        } else {
            let mut command = command_from_argv(&argv);
            command.env_clear().envs(environment);
            SandboxCommand {
                command,
                input: launch.input,
                overlay: None,
                lease: None,
            }
        };
        command
            .current_dir(&launch.working_folder)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let result = spawn_recorded_child(
            &self.spawner,
            &self.records,
            command,
            None,
            None,
            move |command, intent| {
                if let Some(overlay) = overlay {
                    overlay(command, intent.nonce());
                }
                check_start(command, limits).map_err(io::Error::other)?;
                if let Some(caller) = launch.caller {
                    caller.admit().map_err(io::Error::other)?;
                }
                Ok(())
            },
        )
        .await;
        let recorded = match result {
            Ok(recorded) => recorded,
            Err(error)
                if error
                    .get_ref()
                    .is_some_and(<dyn Error + Send + Sync + 'static>::is::<DomainError>) =>
            {
                return Err(error.into_inner().expect("the failure carries a refusal"));
            }
            Err(error) if sandboxed => return Err(sandbox_failure(error.to_string()).into()),
            Err(error) => return Err(error.into()),
        };
        let process_id = recorded.child.id().expect("the child was recorded by id");
        let cancel = launch.cancel.child_token();
        let guard = cancel.clone().drop_guard();
        let task = tokio::spawn(async move {
            let result = finish_child(recorded, input, cancel).await;
            drop(lease);
            if let Some(folder) = scratch {
                tokio::task::spawn_blocking(move || folder.close()).await??;
            }
            result
        });
        Ok(RunningProcess {
            process_id: Some(process_id),
            task,
            guard,
            redaction: launch.redaction,
        })
    }
}

impl StepProcessLauncher for StepLauncher {
    fn spawner(&self) -> Result<&Spawner, PortError> {
        Ok(&self.spawner)
    }

    fn launch(&self, launch: StepLaunch) -> BoxFuture<'_, Result<Box<dyn StepProcess>, PortError>> {
        Box::pin(async move {
            let process = if let Some(place) =
                sidekicks_workspace::wsl::distribution_place(launch.place.as_ref()).cloned()
            {
                let Drivers::Local(_, settings) = &self.providers else {
                    return Err("Nested WSL launch.".into());
                };
                self.launch_in(&place, settings, launch).await?
            } else {
                self.start(launch, None).await?
            };
            Ok(Box::new(process) as Box<dyn StepProcess>)
        })
    }
}

struct RawOutput {
    exit: ChildExit,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct RunningProcess {
    process_id: Option<u32>,
    task: JoinHandle<Result<RawOutput, PortError>>,
    guard: DropGuard,
    redaction: Arc<RunRedaction>,
}

impl RunningProcess {
    async fn wait(self) -> Result<RawOutput, PortError> {
        let result = self.task.await?;
        drop(self.guard.disarm());
        result
    }
}

impl StepProcess for RunningProcess {
    fn local_process_id(&self) -> Option<u32> {
        self.process_id
    }

    fn finish(self: Box<Self>) -> BoxFuture<'static, Result<StepProcessEnd, PortError>> {
        Box::pin(async move {
            let redaction = Arc::clone(&self.redaction);
            let output = self.wait().await?;
            Ok(scrub_output(output, &redaction))
        })
    }
}

async fn finish_child(
    recorded: RecordedChild,
    input: Option<Vec<u8>>,
    cancel: CancellationToken,
) -> Result<RawOutput, PortError> {
    let mut tree = ChildTree::from_process(recorded.child);
    let result = tokio::select! {
        () = cancel.cancelled() => None,
        result = tree.read_output_until_exit(input, 40 * 1024 * 1024) => Some(result),
    };
    tree.end_tree().await?;
    recorded.record.retire().await;
    let (stdout, stderr) = result.ok_or("The step was canceled.")??;
    let status = tree.wait().await?;
    Ok(RawOutput {
        exit: read_child_exit(&status, None),
        stdout,
        stderr,
    })
}

fn scrub_output(output: RawOutput, redaction: &RunRedaction) -> StepProcessEnd {
    let RawOutput {
        exit,
        stdout,
        stderr,
    } = output;
    let scrub = |bytes: &[u8]| {
        let mut stream = redaction.stream();
        let mut result = stream.push(bytes);
        result.extend(stream.finish());
        result
    };
    let stdout = scrub(&stdout);
    let stderr = scrub(&stderr);
    let mut tail = OutputTail::<PROVIDER_FAILURE_DETAIL_MAX_LEN>::new();
    tail.push(&stdout);
    tail.push(&stderr);
    let exit = match compose_process_exit(exit, tail) {
        ProcessExit::Code(code) => WorkflowStepProcessExit::Code(code),
        ProcessExit::Signal(signal) => WorkflowStepProcessExit::Signal(signal),
        ProcessExit::Silent(_) => unreachable!("a step is never ended for silence"),
    };
    StepProcessEnd {
        exit,
        stdout,
        stderr,
    }
}

fn unknown_shell(message: String) -> DomainError {
    DomainError::new(message, RefusalCode::WorkflowStepShellUnknown)
}

fn set_variable(environment: &mut Vec<(String, String)>, name: String, value: &SecretString) {
    let key = PathRules::NATIVE.environment_name_key(&name);
    environment.retain(|(existing, _)| PathRules::NATIVE.environment_name_key(existing) != key);
    environment.push((name, value.expose_secret().to_owned()));
}
