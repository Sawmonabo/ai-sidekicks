//! The figures a session's creation reads from one process that keeps nothing, started in the
//! session's own folder on its model: what `/output-style` and `/advisor` print typed with no
//! argument, the reply reserve, and the context window of the session's model and of each catalog
//! model not read yet. A figure Claude Code refuses is absent, never guessed.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use tokio::time::Instant;

use crate::event_normalizer::is_claude_result_frame_kind;
use crate::handshake_register::commands::ClaudeCommands;
use crate::session::context_reading::claude_window_model_id;
use crate::session::errors::ClaudeSessionError;
use crate::session::process::{ClaudeCodeProcess, ClaudeProcessOutput};
use crate::session::reply_reserve::{
    CLAUDE_AUTO_COMPACT_WINDOW_KEY, CLAUDE_MAX_OUTPUT_TOKENS_KEY,
    CLAUDE_RESERVE_READ_MAXIMUM_OUTPUT_TOKENS, CLAUDE_SMALLEST_COMPACT_WINDOW_TOKENS,
};
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeContextUsageDetail, ClaudeControlRequest, ClaudeFlagSettings, ClaudePermissionMode,
    ClaudeSettingsReply,
};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::inbound::ClaudeInboundRequestEvent;
use crate::session::transport::readings::{
    ClaudeCommandChoicesReading, ClaudeCreationFiguresReading, ClaudeLocalCommandReply,
    ClaudeModelContextRead, ClaudeReplyReserveReads, ClaudeSessionFolderReadRequest,
};
use crate::session::transport::user_message::{
    ClaudeContinueWrite, ClaudeWriteAttempt, compose_claude_user_frame,
};
use crate::spawn::launch::control_only::{
    ClaudeShortProcess, ClaudeShortProcessArrival, ClaudeShortProcessMessage,
    read_claude_context_usage,
};
use crate::spawn::launch::initialize_reply::read_claude_initialize_declaration;
use crate::spawn::launch::one_turn::answer_short_request;
use crate::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher};
use crate::turn_evidence::classify_claude_turn_evidence;
use crate::version::read_reported_version;

// The members of a frame a command's reply is read from.
#[derive(Deserialize)]
struct CommandReplyFrame {
    #[serde(default)]
    local_command_outcome: Option<Value>,
}

/// Reads the choices Settings offers without changing models or running the model checks that
/// a session uses to learn their windows. Fails as a start, control read or local command does.
pub(crate) async fn read_claude_settings_choices(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    place: &ClaudeSessionFolderReadRequest,
) -> Result<ClaudeCommandChoicesReading, ClaudeLaunchError> {
    let commands = Arc::new(ClaudeCommands::default());
    let short = start_figure_read(launcher, executable, place, Some(&commands)).await?;
    let read = read_choices(&short, &commands).await;
    short.close().await;
    read.map(|(choices, _)| choices)
}

async fn read_choices(
    short: &ClaudeShortProcess,
    commands: &Arc<ClaudeCommands>,
) -> Result<(ClaudeCommandChoicesReading, ClaudeInitializeDeclaration), ClaudeLaunchError> {
    let read = async {
        let initialize = short.initialize().await?;
        let mut declaration = read_claude_initialize_declaration(initialize.as_deref());
        commands.initialize(declaration.commands.take());
        let choices = read_commands(
            short,
            commands,
            std::mem::take(&mut declaration.output_styles),
        )
        .await?;
        Ok((choices, declaration))
    }
    .await;
    // Remaining model and reserve reads wait only for control replies.
    short.finish_arrivals().await?;
    read
}

async fn read_commands(
    short: &ClaudeShortProcess,
    listed: &Arc<ClaudeCommands>,
    output_style_names: Vec<String>,
) -> Result<ClaudeCommandChoicesReading, ClaudeLaunchError> {
    let answer = short
        .process
        .send_control_request(ClaudeControlRequest::GetSettings {})
        .await?;
    let settings = ClaudeSettingsReply::read(answer.response.as_deref());
    // One at a time, since each command is answered by its own `result`.
    Ok(ClaudeCommandChoicesReading {
        build_version: read_reported_version(&*short.process).await?,
        effective_output_style: settings.effective_text("outputStyle").map(str::to_owned),
        effective_advisor_model: settings.effective_text("advisorModel").map(str::to_owned),
        output_style_names,
        output_style: print_local_command(short, "output-style", listed).await?,
        advisor: print_local_command(short, "advisor", listed).await?,
    })
}

async fn start_figure_read(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    place: &ClaudeSessionFolderReadRequest,
    commands: Option<&Arc<ClaudeCommands>>,
) -> Result<ClaudeShortProcess, ClaudeLaunchError> {
    let launch = ClaudeShortProcess::compose_launch(
        executable,
        launcher
            .compose_isolated_read_arguments(executable, Some(&place.model))
            .await?,
        place.working_directory.clone(),
        Some(place.provider_account_id.clone()),
        None,
        None,
        ClaudePermissionMode::Default,
    );
    let output = if commands.is_some() {
        ClaudeProcessOutput::OrderedStream
    } else {
        ClaudeProcessOutput::ControlReplies
    };
    ClaudeShortProcess::open_with_commands(launcher, launch, output, commands.cloned()).await
}

/// Reads a session's creation figures from one process that keeps nothing, in `place`'s folder on
/// its model, skipping the context reads of `read_models`. Fails as the start or a request does,
/// or when a command runs a model turn or goes unanswered.
pub(crate) async fn read_claude_creation_figures(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    place: &ClaudeSessionFolderReadRequest,
    read_models: HashSet<String>,
) -> Result<ClaudeCreationFiguresReading, ClaudeLaunchError> {
    let commands = Arc::new(ClaudeCommands::default());
    let short = start_figure_read(launcher, executable, place, Some(&commands)).await?;
    let read = async {
        let (commands, declaration) = read_choices(&short, &commands).await?;
        let reply_reserve_reads = read_reply_reserve(&short).await?;
        // A refusal may leave a temporary cap in place. Only a completed sequence
        // removes both reserve keys before the model windows are read.
        let context_reads = match &reply_reserve_reads {
            ClaudeReplyReserveReads::Read { .. } => {
                read_context_windows(&short, &place.model, read_models, &declaration).await?
            }
            ClaudeReplyReserveReads::Refused { .. } => Vec::new(),
        };
        Ok::<_, ClaudeLaunchError>(ClaudeCreationFiguresReading {
            commands,
            reply_reserve_reads,
            context_reads,
        })
    }
    .await;
    short.close().await;
    read
}

/// Reads the reply reserve of `place`'s model from its own process that keeps nothing. Fails as
/// the start or `initialize` does; a refusal on the way is the answer.
pub(crate) async fn read_claude_reply_reserve(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    place: &ClaudeSessionFolderReadRequest,
) -> Result<ClaudeReplyReserveReads, ClaudeLaunchError> {
    let short = start_figure_read(launcher, executable, place, None).await?;
    let read = async {
        short.initialize().await?;
        read_reply_reserve(&short).await
    }
    .await;
    short.close().await;
    Ok(read?)
}

/// The `env` of a flag-settings patch that sets `pairs` over the settings `document`'s own, an
/// empty value putting the document's back, or none.
pub(crate) fn compose_environment_patch(
    document: &BTreeMap<Cow<'static, str>, String>,
    pairs: &[(&str, &str)],
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = document
        .iter()
        .map(|(key, value)| (key.clone().into_owned(), value.clone()))
        .collect();
    for &(key, value) in pairs {
        let value = match value {
            "" => document.get(key).cloned().unwrap_or_default(),
            value => value.to_owned(),
        };
        env.insert(key.to_owned(), value);
    }
    env
}

// Two context reads on the window key's window, the second with the maximum reply key added, and
// both keys removed after, so nothing the process does later is capped. Each patch carries the
// settings document's whole `env` with its keys over it, since a patch's `env` replaces the
// document's, and a removed key goes back to the document's value. A refusal is the answer.
async fn read_reply_reserve(
    short: &ClaudeShortProcess,
) -> Result<ClaudeReplyReserveReads, ClaudeSessionError> {
    let window = CLAUDE_SMALLEST_COMPACT_WINDOW_TOKENS.to_string();
    let maximum_output = CLAUDE_RESERVE_READ_MAXIMUM_OUTPUT_TOKENS.to_string();
    let document = short.process.document_environment();
    let environment = |pairs: &[(&str, &str)]| ClaudeControlRequest::ApplyFlagSettings {
        settings: ClaudeFlagSettings {
            env: Some(compose_environment_patch(document, pairs)),
            ..ClaudeFlagSettings::default()
        },
    };
    let steps = [
        environment(&[(CLAUDE_AUTO_COMPACT_WINDOW_KEY, &window)]),
        ClaudeControlRequest::GetContextUsage {
            detail: ClaudeContextUsageDetail::Summary,
        },
        environment(&[
            (CLAUDE_AUTO_COMPACT_WINDOW_KEY, &window),
            (CLAUDE_MAX_OUTPUT_TOKENS_KEY, &maximum_output),
        ]),
        ClaudeControlRequest::GetContextUsage {
            detail: ClaudeContextUsageDetail::Summary,
        },
        environment(&[
            (CLAUDE_AUTO_COMPACT_WINDOW_KEY, ""),
            (CLAUDE_MAX_OUTPUT_TOKENS_KEY, ""),
        ]),
    ];
    let mut reports = Vec::with_capacity(2);
    for step in steps {
        let is_usage_read = matches!(step, ClaudeControlRequest::GetContextUsage { .. });
        match short.process.send_control_request(step).await {
            Ok(answer) if is_usage_read => reports.push(answer.response),
            Ok(_) => {}
            Err(ClaudeSessionError::ControlRequestRefused {
                subtype,
                provider_error,
                ..
            }) => {
                return Ok(ClaudeReplyReserveReads::Refused {
                    detail: format!("{}: {provider_error}", subtype.as_str()),
                });
            }
            Err(error) => return Err(error),
        }
    }
    let mut reports = reports.into_iter();
    Ok(ClaudeReplyReserveReads::Read {
        window_only: reports.next().flatten(),
        with_maximum_output: reports.next().flatten(),
    })
}

// The context read of the process's own model, then of each catalog model by its full id, never
// an alias, each moved to with `set_model`, which costs Claude Code's one-token model check; a
// refused move or read keeps no window.
async fn read_context_windows(
    short: &ClaudeShortProcess,
    model: &str,
    mut read_models: HashSet<String>,
    declaration: &ClaudeInitializeDeclaration,
) -> Result<Vec<ClaudeModelContextRead>, ClaudeSessionError> {
    let mut reads = Vec::new();
    let initial = claude_window_model_id(declaration, model);
    let models = declaration
        .models
        .iter()
        .filter_map(|offered| offered.resolved_model.as_deref());
    for resolved_model in std::iter::once(initial.as_str()).chain(models) {
        if !read_models.insert(resolved_model.to_owned()) {
            continue;
        }
        let moved = if resolved_model == initial {
            true
        } else {
            match short
                .process
                .send_control_request(ClaudeControlRequest::SetModel {
                    model: resolved_model.to_owned(),
                })
                .await
            {
                Ok(_) => true,
                Err(ClaudeSessionError::ControlRequestRefused { .. }) => false,
                Err(error) => return Err(error),
            }
        };
        let usage = if moved {
            read_claude_context_usage(&*short.process).await?
        } else {
            None
        };
        let read = ClaudeModelContextRead::from_reply(
            declaration,
            Some(resolved_model.to_owned()),
            usage.as_deref(),
        );
        if let Some((measured, _)) = &read.measured {
            read_models.insert(measured.clone());
        }
        reads.push(read);
    }
    Ok(reads)
}

// Sends `/<command>` for Claude Code to run, unmarked so it runs, and answers the text of its
// `result` with the outcome Claude Code stamped on its reply. A reply showing a model turn is
// refused, since its text is the model's.
async fn print_local_command(
    short: &ClaudeShortProcess,
    command: &'static str,
    listed: &Arc<ClaudeCommands>,
) -> Result<ClaudeLocalCommandReply, ClaudeLaunchError> {
    let unavailable = || ClaudeLocalCommandReply {
        is_listed: false,
        text: None,
        outcome: None,
    };
    let Some(is_listed) = listed.local_command(command) else {
        return Ok(unavailable());
    };
    let mut frame = compose_claude_user_frame(
        &OutboundText {
            text: format!("/{command}"),
            origin: OutboundTextOrigin::DriverCommand,
        },
        mint_uuid_v7().to_string(),
        Vec::new(),
    );
    let commands = Arc::clone(listed);
    frame.continuation = Some(ClaudeContinueWrite::new(
        None,
        move || commands.local_command(command) == Some(is_listed),
        |_| {},
    ));
    let mut arrivals = short.arrivals.lock().await;
    // Read concurrently so an exit during the write is observed. A withdrawn
    // command cannot have a result to wait for.
    let write = async {
        match short.process.write_user_frame(frame).await {
            ClaudeWriteAttempt::Written => Ok(()),
            ClaudeWriteAttempt::Failed { cause, .. } => Err(ClaudeLaunchError::from(
                ClaudeSessionError::InputUnwritable(cause),
            )),
        }
    };
    let ((), (result, outcome)) = tokio::try_join!(
        write,
        read_command_reply(&short.process, &mut arrivals, command)
    )?;
    if !classify_claude_turn_evidence(&result)
        .observations
        .is_empty()
    {
        return Err(ClaudeLaunchError::CommandRanTurn { command });
    }
    Ok(ClaudeLocalCommandReply {
        is_listed,
        text: result
            .get("result")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned),
        outcome,
    })
}

// Waits for the command's `result` within the request deadline, keeping the last outcome stamped
// on a frame before it and answering each request the process holds meanwhile, as one no one
// watches answers it. Fails as an answer cannot be written.
async fn read_command_reply(
    process: &ClaudeCodeProcess,
    arrivals: &mut tokio::sync::mpsc::Receiver<ClaudeShortProcessMessage>,
    command: &'static str,
) -> Result<(Value, Option<String>), ClaudeLaunchError> {
    let unanswered = || ClaudeLaunchError::Unanswered {
        what: format!("/{command}"),
    };
    let deadline = Instant::now() + CLAUDE_REQUEST_DEADLINE;
    let mut outcome = None;
    loop {
        let arrival = tokio::time::timeout_at(deadline, arrivals.recv())
            .await
            .map_err(|_elapsed| unanswered())?;
        let frame = match arrival.map(|(arrival, _)| arrival) {
            Some(ClaudeShortProcessArrival::Frame(frame)) => frame,
            Some(ClaudeShortProcessArrival::Request(ClaudeInboundRequestEvent::Request(asked))) => {
                answer_short_request(process, asked).await?;
                continue;
            }
            Some(ClaudeShortProcessArrival::Request(ClaudeInboundRequestEvent::Cancel {
                ..
            })) => continue,
            Some(ClaudeShortProcessArrival::Overflow(error)) => return Err(error),
            Some(ClaudeShortProcessArrival::Exit) | None => return Err(unanswered()),
        };
        let stamped = serde_json::from_str::<CommandReplyFrame>(&frame.text)
            .ok()
            .and_then(|read| read.local_command_outcome)
            .and_then(|stamp| stamp.get("kind").and_then(Value::as_str).map(str::to_owned))
            .filter(|kind| !kind.is_empty());
        outcome = stamped.or(outcome);
        if is_claude_result_frame_kind(&frame.observation.frame_kind)
            && frame.observation.subagent_id.is_none()
        {
            let result = serde_json::from_str(&frame.text).unwrap_or(Value::Null);
            return Ok((result, outcome));
        }
    }
}
