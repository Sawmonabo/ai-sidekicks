//! Codex's capability probe: its rules and its exchange. Its one zero-turn channel is the
//! client-request methods, which the app-server's deserializer enumerates when it refuses a method
//! it does not know, asked on a connection of the probe's own that starts no conversation.

use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use sidekicks_contracts::jsonrpc::error_code::JsonRpcErrorCode;
use sidekicks_provider::assert_admissible_detection;
use sidekicks_provider::capability::probe::ProbeAdmissibilityConjunct::{
    DecisiveAtConsumptionGranularity, NonMutating, ZeroTurn,
};
use sidekicks_provider::capability::probe::{
    CapabilityDetection, CapabilityProbeExchange, CapabilityProbeRules, ProbeAnswer,
};
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::GetCapabilitiesResult;

use crate::app_server_protocol::{
    SKILLS_LIST_METHOD, THREAD_COMPACT_START_METHOD, THREAD_GOAL_CLEAR_METHOD,
    THREAD_GOAL_GET_METHOD, THREAD_GOAL_SET_METHOD, THREAD_START_METHOD, TURN_START_METHOD,
    TURN_STEER_METHOD,
};
use crate::capabilities::read_codex_capabilities;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::connection_events::DetachedConnectionEvents;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

/// What starts the deserializer's refusal of an unknown method, before its quoted name.
const UNKNOWN_VARIANT_OPENING: &str = "unknown variant `";

/// What follows the refused name, before the quoted names the deserializer accepts.
const ACCEPTED_LIST_OPENING: &str = ", expected one of ";

/// Codex's rules for the capability read.
pub(super) const CAPABILITY_PROBE_RULES: CapabilityProbeRules = CapabilityProbeRules {
    detection: detection_of,
    negative_control: "zzq/nonexistent_method",
    // Each starts a turn or a thread.
    prohibited_names: &[TURN_START_METHOD, THREAD_START_METHOD],
    classify_reply,
};

// A probed flag sends the exact methods its consumers call, each taking only the identity the
// driver already holds, so a method's acceptance decides the flag.
const fn detection_of(flag: DriverCapabilityFlag) -> CapabilityDetection {
    match flag {
        // A helper's move is a steer into its lead's waiting turn.
        DriverCapabilityFlag::Steer | DriverCapabilityFlag::HelperBackground => {
            CapabilityDetection::Probed {
                probe_names: &[TURN_STEER_METHOD],
            }
        }
        // A replacement must first read the existing goal so a failed start can restore it.
        DriverCapabilityFlag::SessionGoals => CapabilityDetection::Probed {
            probe_names: &[
                THREAD_GOAL_GET_METHOD,
                THREAD_GOAL_SET_METHOD,
                THREAD_GOAL_CLEAR_METHOD,
            ],
        },
        DriverCapabilityFlag::ContextCompaction => CapabilityDetection::Probed {
            probe_names: &[THREAD_COMPACT_START_METHOD],
        },
        DriverCapabilityFlag::ProviderCommands => CapabilityDetection::Probed {
            probe_names: &[SKILLS_LIST_METHOD],
        },
        // Using a tool server can be decided only by calling one, which spends a turn and does
        // the tool's work.
        DriverCapabilityFlag::Mcp => CapabilityDetection::Static {
            failing_conjuncts: &[ZeroTurn, NonMutating],
        },
        // Carried by the thread's lifecycle, by turn parameters a method's acceptance does not
        // prove, or by frames the provider sends, none of which the method list shows; output
        // speed's tiers are free-form words no read can decide.
        DriverCapabilityFlag::Resume
        | DriverCapabilityFlag::InteractiveRequests
        | DriverCapabilityFlag::ToolCalls
        | DriverCapabilityFlag::ReasoningStream
        | DriverCapabilityFlag::ModelMutation
        | DriverCapabilityFlag::StructuredOutput
        | DriverCapabilityFlag::Rollback
        | DriverCapabilityFlag::SessionFork
        | DriverCapabilityFlag::CallbackTools
        | DriverCapabilityFlag::Subagents
        | DriverCapabilityFlag::OutputSpeed
        | DriverCapabilityFlag::CommandBackground => CapabilityDetection::Static {
            failing_conjuncts: &[DecisiveAtConsumptionGranularity],
        },
    }
}

assert_admissible_detection!(detection_of, CAPABILITY_PROBE_RULES.prohibited_names);

/// One probe sent on a connection that started no conversation, its reply in the shape the probe's
/// classifier reads: `{ result }`, or `{ error: { code, message } }` for the service's refusal.
struct CodexCapabilityProbeExchange<'connection> {
    connection: &'connection CodexAppServerConnection,
}

/// Reads capabilities and the version on the same detached connection. Fails if the service
/// cannot start or connect, the executable path is unavailable or the capability read fails.
pub(crate) async fn probe_codex_service_capabilities(
    service: &CodexService,
) -> Result<GetCapabilitiesResult, DriverError> {
    let (connection, version) = service
        .open_detached_with_version(Arc::new(DetachedConnectionEvents))
        .await?;
    let version = version.ok_or_else(|| CodexError::Transport {
        detail: "The Codex service has no recorded executable path.".to_owned(),
        cause: None,
    })?;
    read_codex_capabilities(
        &version,
        &mut CodexCapabilityProbeExchange {
            connection: &connection,
        },
    )
    .await
}

impl CapabilityProbeExchange for CodexCapabilityProbeExchange<'_> {
    fn exchange(
        &mut self,
        probe_name: &'static str,
    ) -> BoxFuture<'_, Result<Value, Box<dyn Error + Send + Sync>>> {
        Box::pin(async move {
            match self.connection.request(probe_name, &Map::new()).await {
                Ok(result) => Ok(json!({ "result": serde_json::from_str::<Value>(result.get())? })),
                Err(CodexError::ProviderRequest { code, message, .. }) => {
                    Ok(json!({ "error": { "code": code, "message": message } }))
                }
                Err(error) => Err(error.into()),
            }
        })
    }
}

// Invalid-request refuses the probe's name only when the deserializer's message names it as the
// refused method and leaves it out of the accepted list; every unclear reply reads as accepted,
// since a wrong refusal turns a capability off.
fn classify_reply(reply: &Value, probe_name: &str) -> ProbeAnswer {
    let Some(reply) = reply.as_object() else {
        return ProbeAnswer::Unrecognized;
    };
    if reply.contains_key("result") {
        return ProbeAnswer::Accepted;
    }
    let Some(error) = reply.get("error").and_then(Value::as_object) else {
        return ProbeAnswer::Unrecognized;
    };
    let Some(code) = error.get("code").filter(|code| code.is_number()) else {
        return ProbeAnswer::Unrecognized;
    };
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if code
        .as_i64()
        .is_some_and(|code| rejects_method(code, message, probe_name))
    {
        ProbeAnswer::UnknownName
    } else {
        ProbeAnswer::Accepted
    }
}

/// Whether the service rejected this method. An invalid request can also name a rejected
/// value inside a known method.
pub(crate) fn rejects_method(code: i64, message: &str, method: &str) -> bool {
    if code == i64::from(JsonRpcErrorCode::MethodNotFound.code()) {
        return true;
    }
    if code != i64::from(JsonRpcErrorCode::InvalidRequest.code()) {
        return false;
    }
    let Some((refusal, accepted)) = message.split_once(ACCEPTED_LIST_OPENING) else {
        return false;
    };
    let refused = refusal
        .strip_prefix("Invalid request: ")
        .unwrap_or(refusal)
        .strip_prefix(UNKNOWN_VARIANT_OPENING)
        .and_then(|name| name.strip_suffix('`'));
    refused == Some(method)
        && accepted.split(", ").all(|entry| {
            entry
                .strip_prefix('`')
                .and_then(|name| name.strip_suffix('`'))
                .is_some_and(|name| !name.is_empty() && !name.contains('`') && name != method)
        })
}
