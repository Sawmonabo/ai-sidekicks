//! A session's name on Claude Code: one asked of Claude Code from the session's first exchange,
//! through `generate_session_title` on its live process, else in a one-turn process that keeps
//! nothing, whose spend is recorded and priced as the session's own, counted toward no run; and the
//! name the session goes by, told with `rename_session` to its live process or, at rest, to a short
//! process that resumes its conversation.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{
    NameSessionParams, NamingFirstMessage, SessionToolServer, SubagentPolicy, run_naming_pass_until,
};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_provider::port::usage_sink::MeteredUsageOwner;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::pricing::ClaudeOneTurnCharge;
use crate::session::controls::ClaudeSessionControls;
use crate::session::establishment::context::resolve_claude_spawn_context;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::restart::ended_process::ClaudeEndedConversation;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudePermissionMode, ClaudeSessionTitleReply, ClaudeTitleSource,
};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::launch::ClaudeLaunchError;
use crate::spawn::launch::bring_up::{ClaudeRunVisibility, ClaudeSessionSpawn};
use crate::spawn::launch::installed_build::ClaudeProcessStarts;
use crate::spawn::launch::one_turn::{ClaudeOneTurnOutcome, ClaudeOneTurnRequest};
use crate::spawn::legs::{
    ClaudeSpawnLegServices, ClaudeSpawnLegsRequest, build_claude_spawn_bound_legs,
};
use crate::spawn::settings::ClaudePreApprovals;

/// The model a process on a session with no live process runs on, a naming pass's among them: the
/// small model Claude Code's own title pass runs on.
const CLAUDE_RESTING_PROCESS_MODEL: &str = "haiku";

/// How long a whole naming pass may run, its title verb and its one-turn pass together: as long
/// as one request to the process may wait.
const CLAUDE_NAMING_DEADLINE: Duration = CLAUDE_REQUEST_DEADLINE;

/// Names the session from its first exchange: Claude Code's title verb on `live` where it answers
/// with a title, else a one-turn pass on `account`'s home (the account `live` runs on, else the one
/// its stored leg ran on), on `live`'s legs or the session's own folder, its spend recorded and
/// priced on `params.binding_id` as the session's own on a task of `controls`, so a cancel never
/// drops it. `None` when both gave no title, `params.cancel` fired, or the pass ran past
/// [`CLAUDE_NAMING_DEADLINE`], where its one-turn process is stopped as a cancel stops it. Fails
/// as the one-turn pass fails.
pub(crate) async fn name_claude_session(
    live: Option<&LiveClaudeSession>,
    starts: &Arc<dyn ClaudeProcessStarts>,
    sources: &ClaudeSpawnSources,
    controls: &ClaudeSessionControls,
    account: ProviderAccountId,
    params: NameSessionParams,
) -> Result<Option<String>, DriverError> {
    let cancel = params.cancel.clone();
    let deadline = Instant::now() + CLAUDE_NAMING_DEADLINE;
    run_naming_pass_until(&cancel, deadline, |stop| async move {
        draw_claude_title(live, starts, sources, controls, account, params, &stop).await
    })
    .await
}

// The title verb on `live`, else the one-turn pass, both ended by `stop`; the one turn's spend is
// recorded however it ended, before its reply is read, on a task of `controls`.
async fn draw_claude_title(
    live: Option<&LiveClaudeSession>,
    starts: &Arc<dyn ClaudeProcessStarts>,
    sources: &ClaudeSpawnSources,
    controls: &ClaudeSessionControls,
    account: ProviderAccountId,
    params: NameSessionParams,
    stop: &CancellationToken,
) -> Result<Option<String>, DriverError> {
    let description = compose_naming_description(&params.first_message, &params.first_reply);
    if let Some(live) = live {
        let asked = live
            .channel
            .send_control_request(ClaudeControlRequest::GenerateSessionTitle {
                description: description.clone(),
                persist: false,
            });
        // A build without the verb, a failure or no title takes the one-turn pass.
        let title = tokio::select! {
            () = stop.cancelled() => return Ok(None),
            answer = asked => answer.ok().and_then(|answer| {
                answer
                    .response
                    .and_then(|reply| {
                        serde_json::from_str::<ClaudeSessionTitleReply>(reply.get()).ok()
                    })
                    .and_then(|reply| reply.title)
            }),
        };
        if let Some(title) = title.as_deref().and_then(clean_title) {
            return Ok(Some(title));
        }
    }
    let text = OutboundText {
        text: compose_naming_prompt(&description),
        origin: OutboundTextOrigin::DriverCommand,
    };
    let legs = if let Some(live) = live {
        let auto_memory = sources
            .resolve_live_spawn_context(live)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .auto_memory;
        ClaudeSpawnBoundLegs {
            effort: None,
            ..super::controls::one_turn_legs(live, None, None, auto_memory)
        }
    } else {
        compose_resting_legs(
            sources,
            params.session_id,
            account.clone(),
            None,
            None,
            None,
        )
        .await?
    };
    let charge = ClaudeOneTurnCharge {
        session_id: params.session_id,
        binding_id: params.binding_id,
        owner: MeteredUsageOwner::Session,
        provider_account_id: account.clone(),
    };
    let (starts, stop) = (Arc::clone(starts), stop.clone());
    let turn = async move { run_naming_turn(&*starts, &legs, account, text, &stop).await };
    match controls.run_recorded_turn(turn, charge).await {
        Ok(reply) => Ok(clean_title(&reply.text)),
        Err(ClaudeLaunchError::TurnStopped) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Tells Claude Code the name the session goes by through `rename_session` on its live process
/// `live`. Fails as Claude Code refuses the rename or the process does not answer it.
pub(crate) async fn tell_live_claude_session_name(
    live: &LiveClaudeSession,
    name: String,
) -> Result<(), DriverError> {
    live.channel
        .send_control_request(ClaudeControlRequest::RenameSession {
            title: name,
            source: ClaudeTitleSource::Host,
            session_id: live.provider_session_id.clone(),
        })
        .await?;
    Ok(())
}

/// The conversation `provider_session_id` a session's stored leg names, at rest on
/// `provider_account_id`'s account, where its file is found: the environment that account's
/// process runs in, in `conversation_home` where the leg names the home a switch left the
/// conversation in, and the session's folder. Fails as the session's folder or stored settings
/// cannot be read.
pub(crate) async fn stored_claude_conversation(
    sources: &ClaudeSpawnSources,
    session_id: SessionId,
    provider_account_id: ProviderAccountId,
    provider_session_id: String,
    conversation_home: Option<&Path>,
) -> Result<ClaudeEndedConversation, DriverError> {
    let legs = compose_resting_legs(
        sources,
        session_id,
        provider_account_id,
        conversation_home,
        None,
        None,
    )
    .await?;
    Ok(ClaudeEndedConversation {
        provider_session_id,
        spawn_environment: legs.spawn_environment,
        working_directory: legs.working_directory,
    })
}

/// The legs of a process on a session with no live process: its folder and the home of
/// `provider_account_id`'s account, or `conversation_home` where one is given, the small model and
/// no helper, since no turn the person asked for runs on it, with `tool_servers` and
/// `execution_posture` where the process reaches the session's servers. Fails as the session's
/// folder, its stored settings or the legs cannot be composed.
pub(crate) async fn compose_resting_legs(
    sources: &ClaudeSpawnSources,
    session_id: SessionId,
    provider_account_id: ProviderAccountId,
    conversation_home: Option<&Path>,
    tool_servers: Option<Vec<SessionToolServer>>,
    execution_posture: Option<ExecutionPosture>,
) -> Result<ClaudeSpawnBoundLegs, DriverError> {
    let no_rows: ProviderRowValues = Record::default();
    let context = resolve_claude_spawn_context(
        &sources.ports.spawn_contexts,
        &sources.pool,
        session_id,
        provider_account_id,
        &no_rows,
    )
    .await
    .map_err(|error| DriverError::Internal(Box::new(error)))?
    .in_conversation_home(conversation_home);
    build_claude_spawn_bound_legs(
        ClaudeSpawnLegsRequest {
            session_id,
            model: CLAUDE_RESTING_PROCESS_MODEL.to_owned(),
            effort: None,
            execution_posture,
            subagent_policy: Some(SubagentPolicy::Disabled {}),
            auto_compact_percent: None,
            tool_servers,
            output_schema: None,
            on_mcp_server_status: None,
            command_channel: None,
            context,
            continues_interrupted_turn: false,
            resume_prompt: None,
        },
        &ClaudeSpawnLegServices::of(sources),
    )
    .await
    .map_err(|error| DriverError::Internal(Box::new(error)))
}

// One unkept turn from an empty conversation that answers with a title, and what it spent.
async fn run_naming_turn(
    starts: &dyn ClaudeProcessStarts,
    legs: &ClaudeSpawnBoundLegs,
    provider_account_id: ProviderAccountId,
    text: OutboundText,
    stop: &CancellationToken,
) -> ClaudeOneTurnOutcome {
    // A pass stopped while its legs were composed starts no process, so spends nothing.
    if stop.is_cancelled() {
        return ClaudeOneTurnOutcome {
            reply: Err(ClaudeLaunchError::TurnStopped),
            spend: None,
        };
    }
    starts
        .run_one_turn(ClaudeOneTurnRequest {
            spawn: ClaudeSessionSpawn {
                legs,
                session_rules: &[],
                step_bound: None,
                in_process_servers: None,
                path_rules: PathRules::NATIVE,
                // A title turn starts a conversation of its own, which calls no tool server.
                config_sources: None,
            },
            provider_account_id,
            resume_handle: None,
            // It needs no tool and no one watches it, so it refuses whatever would ask, in place
            // of the session's level or any `defaultMode` of the settings files.
            permission_mode: Some(ClaudePermissionMode::DontAsk),
            pre_approvals: ClaudePreApprovals::Kept,
            // No one sees it and it writes only a title, so it runs none of the person's hooks and
            // is offered no tool their allow rules could let run.
            visibility: ClaudeRunVisibility::Hidden {
                offers_tools: false,
            },
            text,
            stop: stop.clone(),
            // Its helper tool is withheld.
            message_checks: None,
        })
        .await
}

// What the session is about, as its first exchange shows it; a message of files alone is said to
// be files, so its stand-in words are not read as the person's.
fn compose_naming_description(first_message: &NamingFirstMessage, first_reply: &str) -> String {
    let opening = match first_message {
        NamingFirstMessage::Words(words) => format!("The person wrote:\n{words}"),
        NamingFirstMessage::FilesAlone(carried) => {
            format!("The person sent files with no words: {carried}.")
        }
    };
    format!("{opening}\n\nThe reply began:\n{first_reply}")
}

// The one-turn pass's message.
fn compose_naming_prompt(description: &str) -> String {
    format!(
        "Write a title of a few words for the conversation that began with this exchange. \
         Answer with the title alone, with no quotes and no other words.\n\n{description}"
    )
}

// The title's first non-blank line, its surrounding quotes and spaces taken off; `None` when
// nothing is left.
fn clean_title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let title = line
        .trim_matches(|character: char| matches!(character, '"' | '\'' | '`' | '“' | '”'))
        .trim();
    (!title.is_empty()).then(|| title.to_owned())
}
