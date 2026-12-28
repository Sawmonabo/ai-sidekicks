//! Bind a fresh attempt to the exact inventory row. The launch link belongs
//! only on stdout. The service reports the result separately on the live feed.

use std::io::Write;

use futures::FutureExt as _;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::mcp::event::{McpSubscribe, McpSubscribeEmission};
use sidekicks_contracts::mcp::governance::{McpServerSignIn, McpServerSignInOutcome};
use sidekicks_contracts::mcp::server::requests::McpServerSignInRequest;
use sidekicks_contracts::mcp::server::{McpServerBindingId, McpServerBindingRef};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};

use super::{CommandClient, list, watch, write_line};
use crate::commands::one_line;
use crate::exit_codes::ExitCode;

/// A local reason for having no result, distinct from a service-reported failure.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum NoResult {
    NotListed,
    Unconfirmed,
}

/// Start once and wait for this attempt. Propagate cancellation, service and output failures.
pub(super) async fn login(
    client: &CommandClient<'_>,
    selected: &McpServerBindingId,
    output: &mut impl Write,
) -> anyhow::Result<ExitCode> {
    let Some(binding) = list::lookup(client, selected).await? else {
        return NoResult::NotListed.report(client, selected, output);
    };
    let key = ClientUuid::new(mint_uuid_v7().to_string())?;
    let (_, mut feed) = client.subscribe::<McpSubscribe>(&EmptyPayload {}).await?;
    let has_link = {
        let reply = client
            .call::<McpServerSignIn>(&request(binding, key.clone()))
            .await?;
        if client.cancel.is_cancelled() {
            return Err(ClientError::Canceled.into());
        }
        if let Some(url) = &reply.authorization_url {
            let line = client.render(&reply, |_| Ok(one_line(url.as_str())))?;
            write_line(output, &line)?;
        }
        reply.authorization_url.is_some()
    };
    loop {
        let next = client.next(&mut feed);
        // A saved acknowledgment omits the single-use link. Its completion may
        // predate this subscription, so only consider notices already received.
        let update = if has_link {
            next.await?
        } else {
            next.now_or_never().transpose()?.flatten()
        };
        let Some(update) = update else { break };
        let McpSubscribeEmission::GovernanceEvent(event) = update else {
            continue;
        };
        // A malformed completion can contain private fields. Never echo a parser's input.
        let Ok(completion) = watch::sign_in(&event) else {
            break;
        };
        if let Some(result) = completion
            && result.client_idempotency_key == key
            && result.server_binding_id == *selected
        {
            let line = client.render(&result, |item| Ok(watch::completion(item)))?;
            write_line(output, &line)?;
            return Ok(match result.outcome {
                McpServerSignInOutcome::Success => ExitCode::Success,
                McpServerSignInOutcome::Failure => ExitCode::NoPermission,
            });
        }
    }
    NoResult::Unconfirmed.report(client, selected, output)
}

impl NoResult {
    fn report(
        self,
        client: &CommandClient<'_>,
        selected: &McpServerBindingId,
        output: &mut impl Write,
    ) -> anyhow::Result<ExitCode> {
        let (message, exit) = match self {
            Self::NotListed => (
                "Server not listed. Check sidekicks mcp list --json for the current ID",
                ExitCode::NoInput,
            ),
            Self::Unconfirmed => (
                "Sign-in unconfirmed. Check the server before starting a new sign-in",
                ExitCode::TemporaryFailure,
            ),
        };
        let result = serde_json::json!({ "serverBindingId": selected, "reason": self });
        write_line(output, &client.render(&result, |_| Ok(message.into()))?)?;
        Ok(exit)
    }
}

// Direct login resolves the current sign-in owner when the command runs.
fn request(
    binding: McpServerBindingRef,
    client_idempotency_key: ClientUuid,
) -> McpServerSignInRequest {
    macro_rules! keyed {
        ($($scope:ident { $($field:ident),* }),+ $(,)?) => {
            match binding {
                $(McpServerBindingRef::$scope { provider, server_name, $($field,)* } =>
                    McpServerSignInRequest::$scope {
                        provider, server_name, $($field,)* client_idempotency_key,
                        observed_sign_in: None,
                    },)+
            }
        };
    }
    keyed!(
        User {},
        Project { scope_ref, place },
        Local { scope_ref, place },
        Plugin { scope_ref },
        Connector { scope_ref },
        Managed {},
    )
}
