//! Local sessions use the same directory, message queue and event log as the app.
//! Read private requests in the invoking shell and keep their destinations and keys intact.

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::run::control::AgentQueueItemCreate;
use sidekicks_contracts::run::queue::hand_back::QueueItemHandBackKind;
use sidekicks_contracts::run::queue::{AgentQueueItemCreateResponse, QueueItemNotDeliveredKind};
use sidekicks_contracts::session::directory::{SessionCreate, SessionCreateResponse};
use sidekicks_contracts::session::event_cursor::EventCursor;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionRead, SessionReadRequest};
use sidekicks_platforms::wsl::GuestCli;

use super::input::request;
use super::{CommandClient, one_line, write_line};
use crate::command_context::CommandContext;
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::ExitCode;

mod snapshot;
mod watch;

/// Commands for local sessions and their messages.
#[derive(Debug, Args)]
pub(crate) struct SessionArgs {
    /// Write the result as JSON. Watch writes one frame per line.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: SessionCommand,
}

#[derive(Debug, Subcommand)]
enum SessionCommand {
    /// List all sessions and their IDs, including archived sessions.
    List,
    /// Show a session, its live runs and transcript cursors.
    Show {
        /// Copy the ID from session list.
        #[arg(value_parser = SessionId::new)]
        session_id: SessionId,
    },
    /// Create a session from a session.create JSON request.
    Create {
        /// Private file or - for piped input. Use a fresh clientIdempotencyKey per session.
        file: PathBuf,
    },
    /// Queue a message from an agent.queueItem.create JSON request.
    Send {
        /// Private file or - for piped input. Use a fresh clientIdempotencyKey per message.
        file: PathBuf,
    },
    /// Follow a session from the start of its log. Ctrl-C stops watching.
    Watch {
        /// Copy the ID from session list.
        #[arg(value_parser = SessionId::new)]
        session_id: SessionId,
        /// Resume after a cursor from watch or show.
        #[arg(long, value_name = "CURSOR", value_parser = cursor, allow_negative_numbers = true)]
        after: Option<EventCursor>,
    },
}

/// Report a snapshot or receipt, or follow one subscription. Propagate input,
/// connection, interruption and output errors. Never retry a mutation here.
pub(crate) fn run_session_command<Output: Write, ErrorOutput: Write>(
    args: &SessionArgs,
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let output = &mut context.stdout;
    run_connected(
        &context.instance,
        guest,
        MissingGateway::Start,
        async |connection, cancel| {
            let client = CommandClient {
                guest,
                client: connection.client(),
                cancel,
                json: args.json,
            };
            let result = match &args.command {
                SessionCommand::List => snapshot::list(&client).await?,
                SessionCommand::Show { session_id } => {
                    let read = SessionReadRequest {
                        session_id: *session_id,
                    };
                    let reply = client.call::<SessionRead>(&read).await?;
                    client.render(&reply, |reply| Ok(snapshot::show(reply)))?
                }
                SessionCommand::Create { file } => {
                    let reply = submit::<SessionCreate>(&client, file).await?;
                    client.render(&reply, |reply| Ok(created(reply)))?
                }
                SessionCommand::Send { file } => {
                    let receipt = submit::<AgentQueueItemCreate>(&client, file).await?;
                    let (line, exit) = delivery(&receipt);
                    write_line(output, &client.render(&receipt, |_| Ok(line))?)?;
                    return Ok(exit);
                }
                SessionCommand::Watch { session_id, after } => {
                    watch::watch(&client, *session_id, after.clone(), output).await?;
                    return Ok(ExitCode::Success);
                }
            };
            write_line(output, &result)?;
            Ok(ExitCode::Success)
        },
    )
}

// An unanswered write may have committed. Only the caller can decide to
// repeat the original request with its key after checking the session.
async fn submit<M: Method + 'static>(
    client: &CommandClient<'_>,
    file: &Path,
) -> anyhow::Result<M::Result> {
    let input = request::<M>(client, file).await?;
    if client.cancel.is_cancelled() {
        return Err(ClientError::Canceled.into());
    }
    match client.client.call_current::<M>(&input, client.cancel).await {
        Err(error @ (ClientError::Unavailable { .. } | ClientError::Reply { .. })) => {
            Err(anyhow::Error::new(error).context(
                "Result unconfirmed. Check the session before repeating the same request \
                 with its original clientIdempotencyKey",
            ))
        }
        reply => CommandClient::received(reply),
    }
}

fn cursor(value: &str) -> Result<EventCursor, &'static str> {
    EventCursor::new(value.to_owned()).ok_or("Use a cursor from session watch or session show")
}

fn created(reply: &SessionCreateResponse) -> String {
    let action = if reply.is_replay {
        "Existing session"
    } else {
        "Created"
    };
    let state: &'static str = reply.state.into();
    let provider = one_line(reply.lead.provider_name.as_str());
    let model = if reply.use_provider_model.is_some() {
        "Provider default".to_owned()
    } else {
        one_line(reply.lead.model_id.as_str())
    };
    format!(
        "{action} · {} · {state} · {provider} · {model}",
        reply.session_id
    )
}

// A repeated key answers with the item's current state. Never report that a
// returned or withdrawn message was just queued, or treat it as this command's Ctrl-C.
fn delivery(receipt: &AgentQueueItemCreateResponse) -> (String, ExitCode) {
    use AgentQueueItemCreateResponse as Item;

    match receipt {
        Item::Queued { queue_item_id, .. } => {
            (format!("Queued · {queue_item_id}"), ExitCode::Success)
        }
        Item::Admitted { queue_item_id, .. } => {
            (format!("Admitted · {queue_item_id}"), ExitCode::Success)
        }
        Item::Superseded { queue_item_id, .. } => (
            format!("Superseded · {queue_item_id}"),
            ExitCode::Configuration,
        ),
        Item::Canceled { queue_item_id, .. } => (
            format!("Canceled · {queue_item_id}"),
            ExitCode::Configuration,
        ),
        Item::NotDelivered {
            queue_item_id,
            not_delivered_reason,
            ..
        } => {
            let kind: &'static str = QueueItemNotDeliveredKind::from(not_delivered_reason).into();
            (
                format!("Not delivered · {queue_item_id} · {kind}"),
                ExitCode::TemporaryFailure,
            )
        }
        Item::HandedBack {
            queue_item_id,
            handed_back_reason,
            ..
        } => {
            let kind: &'static str = QueueItemHandBackKind::from(handed_back_reason).into();
            (
                format!("Handed back · {queue_item_id} · {kind}"),
                ExitCode::Configuration,
            )
        }
    }
}
