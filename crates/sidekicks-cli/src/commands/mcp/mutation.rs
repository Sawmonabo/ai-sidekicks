//! Each request carries its own retry key. Send it once and report the saved
//! result separately from any failures in live sessions or during reload.

use std::io::{self, IsTerminal as _, Write};
use std::path::Path;

use sidekicks_contracts::mcp::governance::McpServerDelete;
use sidekicks_contracts::mcp::server::McpApplicationGrade;
use sidekicks_contracts::mcp::server::requests::{
    McpLiveApplicationOutcome, McpLiveApplicationResult, McpServerMutationResponse,
    McpToolOverrideMutationResponse,
};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::wire::attachment::parse_received;
use sidekicks_contracts::wire::text::FreeFormText;

use super::CommandClient;
use super::list::{binding, server};
use crate::commands::input::read_request;
use crate::commands::one_line;
use crate::confirmation::{ConfirmationArgs, confirm};
use crate::exit_codes::CommandFailure;

async fn request<M: Method + 'static>(
    client: &CommandClient<'_>,
    file: &Path,
) -> anyhow::Result<M::Params> {
    if file == Path::new("-") && io::stdin().is_terminal() {
        return Err(CommandFailure::McpInputTerminal.into());
    }
    read_request(M::DESCRIPTOR.method, file, client.cancel, |bytes| {
        parse_received::<M::Params>(bytes, Vec::new())
    })
    .await
}

/// Submit one change and render its receipt. Propagate input, write and encoding failures.
pub(super) async fn apply<M: Method + 'static>(
    client: &CommandClient<'_>,
    file: &Path,
    describe: fn(&M::Result) -> String,
) -> anyhow::Result<String> {
    let input = request::<M>(client, file).await?;
    let reply = client.call::<M>(&input).await?;
    client.render(&reply, |result| Ok(describe(result)))
}

/// Confirm the selected binding and remove it. Return no result on a decline
/// and propagate input, confirmation, write and encoding failures.
pub(super) async fn remove(
    client: &CommandClient<'_>,
    file: &Path,
    confirmation: &ConfirmationArgs,
    prompt: &mut impl Write,
) -> anyhow::Result<Option<String>> {
    let input = request::<McpServerDelete>(client, file).await?;
    let selected = binding(&input.binding());
    let question = format!(
        "Remove {selected} and its tool approval rules? Removing the last server at this address signs it out."
    );
    if !confirm(&question, confirmation, prompt, client.cancel).await? {
        return Ok(None);
    }
    let reply = client.call::<McpServerDelete>(&input).await?;
    client
        .render(&reply, |result| {
            Ok(application(
                format!("Removed · {selected}"),
                result.applied,
                result.live_results.as_deref(),
                result.reload_failure.as_ref().map(FreeFormText::as_str),
            ))
        })
        .map(Some)
}

/// Describe a saved declaration or switch and any live update failures.
pub(super) fn saved(result: &McpServerMutationResponse) -> String {
    application(
        format!("Saved · {}", server(&result.server)),
        result.applied,
        result.live_results.as_deref(),
        result.reload_failure.as_ref().map(FreeFormText::as_str),
    )
}

fn application(
    summary: String,
    applied: McpApplicationGrade,
    sessions: Option<&[McpLiveApplicationResult]>,
    reload_failure: Option<&str>,
) -> String {
    let mut lines = vec![format!("{summary} · {}", grade(applied))];
    for session in sessions.unwrap_or_default() {
        let outcome = match session.outcome {
            McpLiveApplicationOutcome::Applied => "applied",
            McpLiveApplicationOutcome::Failed => "failed",
        };
        let mut parts = vec![
            session.session_id.to_string(),
            one_line(session.binding_id.as_str()),
            outcome.to_owned(),
        ];
        if let Some(code) = &session.error_code {
            parts.push(one_line(code));
        }
        if let Some(detail) = &session.detail {
            parts.push(one_line(detail));
        }
        lines.push(parts.join(" · "));
    }
    finish(lines, reload_failure)
}

/// Each setting has its own application grade.
pub(super) fn tool_result(reply: &McpToolOverrideMutationResponse) -> String {
    let mut lines = vec![format!("Saved tool settings · {}", server(&reply.server))];
    let applied = &reply.applied;
    if let Some(enabled) = applied.enabled {
        lines.push(format!("Tool switch · {}", grade(enabled)));
    }
    if let Some(approval) = applied.approval_mode {
        lines.push(format!("Approval mode · {}", grade(approval)));
    }
    if applied.idempotency_class.is_some() {
        lines.push(format!(
            "Interrupted calls · {}",
            grade(McpApplicationGrade::DaemonEnforced)
        ));
    }
    finish(
        lines,
        reply.reload_failure.as_ref().map(FreeFormText::as_str),
    )
}

fn finish(mut lines: Vec<String>, reload_failure: Option<&str>) -> String {
    if let Some(reason) = reload_failure {
        lines.push(format!("Reload unconfirmed · {}", one_line(reason)));
    }
    lines.join("\n")
}

fn grade(applied: McpApplicationGrade) -> &'static str {
    match applied {
        McpApplicationGrade::LiveReconcile => "live update",
        McpApplicationGrade::UserConfigWrite => "saved in provider settings",
        McpApplicationGrade::NextRun => "takes effect next run",
        McpApplicationGrade::DaemonEnforced => "enforced now by the service",
    }
}
