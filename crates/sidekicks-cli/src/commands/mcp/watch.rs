//! Follow only the live feed. A new connection cannot resume the same feed,
//! so never hide a gap behind a resubscription.

use std::io::Write;

use futures::StreamExt as _;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::mcp::event::{McpSubscribe, McpSubscribeEmission};
use sidekicks_contracts::mcp::governance::{McpServerSignInOutcome, McpServerStatusChangedNotice};
use sidekicks_contracts::method_descriptor::EmptyPayload;

use super::list::{binding, status_text};
use super::{CommandClient, write_line};
use crate::commands::one_line;
use crate::exit_codes::CommandFailure;

/// Flush each notice immediately. Cancellation drops just this subscription.
/// Propagate a lost feed, interruption or failed output.
pub(super) async fn watch(
    client: &CommandClient<'_>,
    output: &mut impl Write,
) -> anyhow::Result<()> {
    let (_, mut feed) = tokio::select! {
        biased;
        () = client.cancel.cancelled() => return Err(ClientError::Canceled.into()),
        opened = async {
            client.client.subscribe::<McpSubscribe>(&EmptyPayload {}).await
        } => CommandClient::received(opened)?,
    };
    loop {
        let result = tokio::select! {
            biased;
            () = client.cancel.cancelled() => return Err(ClientError::Canceled.into()),
            update = feed.next() => {
                CommandClient::received(update.ok_or(CommandFailure::McpWatchEnded)?)?
            }
        };
        write_line(output, &client.render(&result, |item| Ok(notice(item)))?)?;
    }
}

fn notice(item: &McpSubscribeEmission) -> String {
    match item {
        McpSubscribeEmission::ConfigChanged(changed) => {
            format!("Settings changed · {}", binding(&changed.binding()))
        }
        McpSubscribeEmission::StatusChanged(changed) => status(changed),
        McpSubscribeEmission::GovernanceEvent(event) => {
            let envelope = event.as_envelope();
            let Ok(SessionEvent::McpServerSignInCompleted(result)) =
                SessionEvent::from_envelope(envelope)
            else {
                return format!("MCP event · {}", one_line(envelope.event_type.as_str()));
            };
            let outcome = match result.outcome {
                McpServerSignInOutcome::Success => "Signed in",
                McpServerSignInOutcome::Failure => "Sign-in failed",
            };
            let scope: &'static str = result.scope.into();
            let line = format!(
                "{outcome} · {} · {} · {scope} · {}",
                result.provider,
                one_line(result.server_name.as_str()),
                result.server_binding_id.as_str()
            );
            with_reason(line, result.failure_reason.as_deref())
        }
    }
}

fn status(changed: &McpServerStatusChangedNotice) -> String {
    use McpServerStatusChangedNotice::{MachineProbe, SessionEnded, SessionFeed};
    let source = match changed {
        MachineProbe { .. } => "Machine probe".to_owned(),
        SessionEnded {
            session_id,
            binding_id,
            ..
        } => format!(
            "Session ended · {session_id} · {}",
            one_line(binding_id.as_str())
        ),
        SessionFeed {
            session_id,
            binding_id,
            ..
        } => format!("Session · {session_id} · {}", one_line(binding_id.as_str())),
    };
    let (MachineProbe {
        provider,
        server_name,
        server_binding_id,
        status,
        failure_reason,
        ..
    }
    | SessionEnded {
        provider,
        server_name,
        server_binding_id,
        status,
        failure_reason,
        ..
    }
    | SessionFeed {
        provider,
        server_name,
        server_binding_id,
        status,
        failure_reason,
        ..
    }) = changed;
    let line = format!(
        "{source} · {provider} · {} · {} · {}",
        one_line(server_name.as_str()),
        server_binding_id.as_str(),
        status_text(*status)
    );
    with_reason(line, failure_reason.as_deref())
}

fn with_reason(line: String, reason: Option<&str>) -> String {
    match reason {
        Some(reason) => format!("{line} · {}", one_line(reason)),
        None => line,
    }
}
