//! Follow only the live feed. A new connection cannot resume the same feed,
//! so never hide a gap behind a resubscription.

use std::io::Write;

use futures::StreamExt as _;
use sidekicks_client::error::ClientError;
use sidekicks_client::transport::subscription::Subscription;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::mcp::event::{McpGovernanceEvent, McpSubscribe, McpSubscribeEmission};
use sidekicks_contracts::mcp::governance::{
    McpServerSignInCompletedPayload, McpServerSignInOutcome, McpServerStatusChangedNotice,
};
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
    let mut feed = subscribe(client).await?;
    while let Some(result) = next(client, &mut feed).await? {
        write_line(output, &client.render(&result, |item| Ok(notice(item)))?)?;
    }
    Err(CommandFailure::McpWatchEnded.into())
}

/// Open the live feed before any sign-in request. Propagate refusal or cancellation.
pub(super) async fn subscribe(
    client: &CommandClient<'_>,
) -> anyhow::Result<Subscription<McpSubscribeEmission>> {
    let (_, feed) = tokio::select! {
        biased;
        () = client.cancel.cancelled() => return Err(ClientError::Canceled.into()),
        opened = async {
            client.client.subscribe::<McpSubscribe>(&EmptyPayload {}).await
        } => CommandClient::received(opened)?,
    };
    Ok(feed)
}

/// Read one notice or the end of the feed. Propagate stream errors and cancellation.
pub(super) async fn next(
    client: &CommandClient<'_>,
    feed: &mut Subscription<McpSubscribeEmission>,
) -> anyhow::Result<Option<McpSubscribeEmission>> {
    tokio::select! {
        biased;
        () = client.cancel.cancelled() => Err(ClientError::Canceled.into()),
        update = feed.next() => update.map(CommandClient::received).transpose(),
    }
}

fn notice(item: &McpSubscribeEmission) -> String {
    match item {
        McpSubscribeEmission::ConfigChanged(changed) => {
            format!("Settings changed · {}", binding(&changed.binding()))
        }
        McpSubscribeEmission::StatusChanged(changed) => status(changed),
        McpSubscribeEmission::GovernanceEvent(event) => {
            let Ok(Some(result)) = sign_in(event) else {
                let envelope = event.as_envelope();
                return format!("MCP event · {}", one_line(envelope.event_type.as_str()));
            };
            completion(&result)
        }
    }
}

/// Ignore unrelated governance events and distinguish an unreadable sign-in result.
pub(super) fn sign_in(
    event: &McpGovernanceEvent,
) -> Result<Option<McpServerSignInCompletedPayload>, SessionEventReadError> {
    let envelope = event.as_envelope();
    if envelope.event_type.as_str() == SessionEventType::McpServerSignInCompleted.as_str()
        && let SessionEvent::McpServerSignInCompleted(result) =
            SessionEvent::from_envelope(envelope)?
    {
        return Ok(Some(result));
    }
    Ok(None)
}

/// The service supplies the fixed failure description, never the browser's response.
pub(super) fn completion(result: &McpServerSignInCompletedPayload) -> String {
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
