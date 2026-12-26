//! A private question on a hosted or terminal conversation. The copy offers only file
//! reads and commands Claude Code would run without a grant. It never loads a skill pack,
//! registers callbacks or sends a message before the provider confirms its restrictions.

use std::path::Path;

use serde::Deserialize;
use sidekicks_provider::driver::session_control::RequestedEffort;
use sidekicks_provider::outbound_text::OutboundText;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use tokio_util::sync::CancellationToken;

use super::bring_up::apply_model_default;
use super::control_only::{
    CLAUDE_SHORT_PROCESS_ARGUMENTS, ClaudeShortProcess, ClaudeShortProcessArrival,
    ForwardedArrivals, strict_mcp_argument,
};
use super::initialize_reply::read_claude_initialize_declaration;
use super::one_turn::{
    ClaudeOneTurnOutcome, ClaudeOneTurnSpend, OneTurnReading, answer_short_request, end_process,
    send_turn,
};
use super::{ClaudeLaunchError, ClaudeProcessLauncher};
use crate::hooks::command_capture::CLAUDE_POWERSHELL_TOOL_NAME;
use crate::hooks::registration::CLAUDE_HELPER_TOOL_NAME;
use crate::session::process::{ClaudeCodeProcess, ClaudeProcessOutput};
use crate::session::rules::question_preapprovals;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeFlagSettings, ClaudePermissionMode, ClaudeSettingsReply,
};
use crate::session::transport::inbound::ClaudeInboundRequestEvent;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::arguments::{
    ClaudeConversationStart, NO_MCP_TOOLS, NO_SETTING_SOURCES, add_model_arguments,
    conversation_arguments,
};
use crate::spawn::settings::{
    CLAUDE_SHELL_TOOL_NAME, ClaudeLaunchSettings, compose_claude_spawn_settings,
};

/// Which launch settings and account a question inherits.
#[derive(Clone, Copy)]
pub(crate) enum QuestionSource<'a> {
    /// A hosted session retains its payer, model, effort and tool restrictions.
    Session(&'a ClaudeSpawnBoundLegs),
    /// A terminal session keeps its registry environment and working directory.
    Terminal(&'a Path),
}

/// Run one unkept copy. A stop terminates the copy, retaining spend up to the last frame.
/// A launch or policy failure sends no question and records no spend.
pub(crate) async fn run_question(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    source: QuestionSource<'_>,
    resume_handle: Option<String>,
    permissions: ClaudeFlagSettings,
    text: &OutboundText,
    stop: &CancellationToken,
) -> ClaudeOneTurnOutcome {
    let conversation = ClaudeConversationStart::Unkept { resume_handle };
    let (short, thread_id) = match start_question(
        launcher,
        executable,
        source,
        &conversation,
        permissions,
        stop,
    )
    .await
    {
        Ok(started) => started,
        Err(error) => {
            return ClaudeOneTurnOutcome {
                reply: Err(error),
                spend: None,
            };
        }
    };
    let mut spend = ClaudeOneTurnSpend {
        thread_id,
        ..ClaudeOneTurnSpend::default()
    };
    let turn = async {
        send_turn(&short.process, text, None, stop, None).await?;
        let mut reading = OneTurnReading::default();
        let mut arrivals = short.arrivals.lock().await;
        while let Some((arrival, _)) = arrivals.recv().await {
            match arrival {
                ClaudeShortProcessArrival::Frame(frame) => {
                    spend.read_frame(&frame.observation);
                    if let Some(reply) = reading.read(&frame) {
                        return reply;
                    }
                }
                ClaudeShortProcessArrival::Request(ClaudeInboundRequestEvent::Request(asked)) => {
                    if !asked.request_id.withdrawn.is_cancelled() {
                        answer_short_request(&*short.process, asked).await?;
                    }
                }
                ClaudeShortProcessArrival::Request(ClaudeInboundRequestEvent::Cancel {
                    ..
                }) => {}
                ClaudeShortProcessArrival::Overflow(error) => return Err(error),
                ClaudeShortProcessArrival::Exit => break,
            }
        }
        Err(ClaudeLaunchError::Unanswered {
            what: "the question".to_owned(),
        })
    };
    let reply = tokio::select! {
        biased;
        () = stop.cancelled() => Err(ClaudeLaunchError::TurnStopped),
        reply = turn => reply,
    };
    drop(short.arrivals);
    end_process(&short.process, stop.is_cancelled()).await;
    ClaudeOneTurnOutcome {
        reply,
        spend: Some(spend),
    }
}

async fn start_question(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    source: QuestionSource<'_>,
    conversation: &ClaudeConversationStart,
    permissions: ClaudeFlagSettings,
    stop: &CancellationToken,
) -> Result<(ClaudeShortProcess, String), ClaudeLaunchError> {
    let mut permissions = permissions.permissions.ok_or_else(unconfirmed)?;
    if !permissions.allow.is_empty() {
        return Err(unconfirmed());
    }
    let mut deny = std::mem::take(&mut permissions.deny);
    deny.extend([NO_MCP_TOOLS[1], CLAUDE_HELPER_TOOL_NAME, "Task"].map(str::to_owned));
    let (folder, session) = match source {
        QuestionSource::Session(legs) => (legs.working_directory.as_path(), Some(legs)),
        QuestionSource::Terminal(folder) => (folder, None),
    };
    let agent = session.and_then(|legs| legs.agent_settings.as_ref());
    let mut tools: Vec<_> = [
        "Read",
        "Glob",
        "Grep",
        CLAUDE_SHELL_TOOL_NAME,
        CLAUDE_POWERSHELL_TOOL_NAME,
    ]
    .into_iter()
    .filter(|name| agent.is_none_or(|agent| agent.allows_tool(name)))
    .collect();
    let mut arguments: Vec<_> = CLAUDE_SHORT_PROCESS_ARGUMENTS.map(str::to_owned).into();
    arguments.extend(
        [
            "--include-partial-messages",
            "--disable-slash-commands",
            "--await-initialize",
            "--initialize-fields=disallowedTools",
        ]
        .map(str::to_owned),
    );
    arguments.extend(NO_SETTING_SOURCES.map(str::to_owned));
    arguments.extend(
        conversation_arguments(conversation)
            .into_iter()
            .map(str::to_owned),
    );
    if let Some(legs) = session {
        add_model_arguments(&mut arguments, Some(&legs.model), legs.effort.as_ref());
    }
    // A permission rule can preapprove a shell even under dontAsk. Claude Code
    // fixes --tools at startup. Replace the idle process at most once, only when
    // its own policy reports a broader grant, and recheck before the sole turn.
    for _ in 0..2 {
        if stop.is_cancelled() {
            return Err(ClaudeLaunchError::TurnStopped);
        }
        let mut flags = arguments.clone();
        flags.extend(
            strict_mcp_argument(launcher.has_managed_mcp_file(executable).await?)
                .map(str::to_owned),
        );
        flags.extend(["--tools".to_owned(), tools.join(",")]);
        let mut launch = ClaudeShortProcess::compose_launch(
            executable,
            flags,
            folder.to_owned(),
            session.map(|legs| legs.payer.id.clone()),
            session.map(|legs| legs.payer.launch_token()),
            None,
            ClaudePermissionMode::DontAsk,
        );
        if let Some(legs) = session {
            let mut settings = compose_claude_spawn_settings(legs);
            settings.hooks = None;
            settings.disable_all_hooks = true;
            settings.permissions = Some(permissions.clone());
            launch.settings = ClaudeLaunchSettings::Daemon(Box::new(settings));
        }
        let thread_id = launch.provider_session_id.clone();
        let short = match source {
            QuestionSource::Session(_) => {
                ClaudeShortProcess::open(launcher, launch, ClaudeProcessOutput::OrderedStream)
                    .await?
            }
            QuestionSource::Terminal(_) => {
                let (listener, arrivals) = ForwardedArrivals::open();
                let process = launcher.start_prepared(launch, listener, None).await?;
                ClaudeShortProcess {
                    process,
                    arrivals: tokio::sync::Mutex::new(arrivals),
                }
            }
        };
        let before = tools.len();
        let effort = session.and_then(|legs| legs.effort.as_ref());
        let result = tokio::select! {
            () = stop.cancelled() => Err(ClaudeLaunchError::TurnStopped),
            result = restrict_question(&short.process, &deny, &mut tools, effort) => result,
        };
        if let Err(error) = result {
            short.process.terminate().await;
            return Err(error);
        }
        if tools.len() == before {
            return Ok((short, thread_id));
        }
        short.close().await;
    }
    Err(unconfirmed())
}

async fn restrict_question(
    process: &ClaudeCodeProcess,
    deny: &[String],
    tools: &mut Vec<&str>,
    effort: Option<&RequestedEffort>,
) -> Result<(), ClaudeLaunchError> {
    let mut request = ClaudeControlRequest::bare_initialize();
    if let ClaudeControlRequest::Initialize {
        disallowed_tools, ..
    } = &mut request
    {
        *disallowed_tools = Some(deny.to_vec());
    }
    let answer = process.send_initialize(request).await?;
    let response = answer.response.as_deref().ok_or_else(unconfirmed)?;
    #[derive(Deserialize)]
    struct Applied {
        disallowed_tools_applied: bool,
    }
    let applied: Applied =
        serde_json::from_str(response.get()).map_err(ClaudeLaunchError::InitializeUnreadable)?;
    let declaration = read_claude_initialize_declaration(Some(response));
    if !applied.disallowed_tools_applied
        || declaration.current_permission_mode != Some(ClaudePermissionMode::DontAsk)
    {
        return Err(unconfirmed());
    }
    apply_model_default(process, effort).await?;
    let grants = question_preapprovals(process, deny).await?;
    tools.retain(|tool| {
        !matches!(*tool, CLAUDE_SHELL_TOOL_NAME | CLAUDE_POWERSHELL_TOOL_NAME)
            || !(grants.contains(*tool) || grants.contains("*"))
    });
    if tools.contains(&CLAUDE_SHELL_TOOL_NAME) && declaration.sandbox_enabled != Some(false) {
        let answer = process
            .send_control_request(ClaudeControlRequest::GetSettings {})
            .await?;
        let settings = ClaudeSettingsReply::read(answer.response.as_deref());
        let sandbox = settings
            .effective
            .as_ref()
            .and_then(|value| value.get("sandbox"));
        let switch = |name: &str| sandbox.and_then(|value| value.get(name)?.as_bool());
        let enabled = declaration
            .sandbox_enabled
            .or_else(|| switch("enabled"))
            .ok_or_else(unconfirmed)?;
        if enabled && switch("autoAllowBashIfSandboxed") != Some(false) {
            tools.retain(|tool| *tool != CLAUDE_SHELL_TOOL_NAME);
        }
    }
    Ok(())
}

fn unconfirmed() -> ClaudeLaunchError {
    ClaudeLaunchError::Unanswered {
        what: "the read-only permission check for the question".to_owned(),
    }
}
