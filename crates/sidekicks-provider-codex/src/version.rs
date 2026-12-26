//! Read the responding Codex version from the composite initialization reply.

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::lenient_json::read_lenient;

use crate::app_server_protocol::INITIALIZE_METHOD;
use crate::session::errors::CodexError;
use crate::transport::connection::{read_codex_object, unreadable_reply};

/// The client name the daemon sends at every Codex handshake, echoed before the version.
pub(crate) const CODEX_CLIENT_NAME: &str = "ai-sidekicks-daemon";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexInitializeReply {
    #[serde(default, deserialize_with = "read_lenient")]
    user_agent: Option<String>,
}

/// An initialization result must be an object. Only the token following the echoed
/// client name identifies Codex. The agent string can also contain the client's own version.
pub(crate) fn read_reported_version(
    reply: &RawValue,
    client_name: &str,
) -> Result<DriverCliVersionReport, CodexError> {
    let reply = read_codex_object::<CodexInitializeReply>(reply.get())
        .ok_or_else(|| unreadable_reply(INITIALIZE_METHOD))?;
    let token = reply
        .user_agent
        .as_deref()
        .and_then(|agent| agent.strip_prefix(client_name))
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.split(is_ecmascript_whitespace).next());
    Ok(DriverCliVersionReport::from_reported_token(token))
}
