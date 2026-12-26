//! Reads only the version that this Claude Code process reports.

use serde::Deserialize;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;

use crate::session::errors::ClaudeSessionError;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::inbound::read_object;

#[derive(Deserialize)]
struct BinaryVersion {
    version: String,
}

sidekicks_provider::lenient_object!(BinaryVersion);

/// A failed control request remains an error. A successful reply without a usable version
/// identifies no build, regardless of any other version-shaped text in the reply.
pub(crate) async fn read_reported_version(
    channel: &dyn ClaudeProcessChannel,
) -> Result<DriverCliVersionReport, ClaudeSessionError> {
    let answer = channel
        .send_control_request(ClaudeControlRequest::GetBinaryVersion {})
        .await?;
    let token = answer
        .response
        .and_then(|reply| read_object::<BinaryVersion>(reply.get()))
        .map(|reply| reply.version);
    Ok(DriverCliVersionReport::from_reported_token(
        token.as_deref(),
    ))
}
