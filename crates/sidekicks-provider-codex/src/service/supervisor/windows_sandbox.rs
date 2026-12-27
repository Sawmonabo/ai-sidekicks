//! Windows sandbox status from the service. Unknown or malformed answers cannot rule out
//! the sandbox. Only the provider's two explicit refusals disable the level.

use serde::Deserialize;
use sidekicks_provider::driver::command_sandbox::SandboxReadiness;

use crate::app_server_protocol::WINDOWS_SANDBOX_READINESS_METHOD;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::read_codex_object;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum CodexWindowsSandboxReadiness {
    Ready,
    NotConfigured,
    UpdateRequired,
}

#[derive(Deserialize)]
struct WindowsSandboxReadinessReply {
    status: CodexWindowsSandboxReadiness,
}

impl CodexService {
    /// Read the Windows service's own setup status. Fail if it did not answer.
    pub(crate) async fn windows_sandbox_readiness(&self) -> Result<SandboxReadiness, CodexError> {
        let reply = self
            .connection()?
            .request(WINDOWS_SANDBOX_READINESS_METHOD, &())
            .await?;
        let Some(reading) = read_codex_object::<WindowsSandboxReadinessReply>(reply.get()) else {
            return Ok(SandboxReadiness::Unread);
        };
        Ok(match reading.status {
            CodexWindowsSandboxReadiness::Ready => SandboxReadiness::Ready,
            CodexWindowsSandboxReadiness::NotConfigured => {
                SandboxReadiness::refused("Windows sandbox not configured")
            }
            CodexWindowsSandboxReadiness::UpdateRequired => {
                SandboxReadiness::refused("Windows sandbox update required")
            }
        })
    }
}
