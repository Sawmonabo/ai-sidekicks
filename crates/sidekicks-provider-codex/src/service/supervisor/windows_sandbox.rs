//! The service's answer to whether it may run a sandboxed command on Windows.

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::PathRules;

use crate::app_server_protocol::WINDOWS_SANDBOX_READINESS_METHOD;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::read_codex_object;

/// What `windowsSandbox/readiness` says of the service's sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodexWindowsSandboxReadiness {
    /// The sandbox runs commands.
    Ready,
    /// It is not set up, or the reply named a status this daemon does not know.
    NotConfigured,
    /// It needs an update first.
    UpdateRequired,
}

// The member of a `windowsSandbox/readiness` reply the read reads.
#[derive(Deserialize)]
struct WindowsSandboxReadinessReply {
    status: Option<Box<RawValue>>,
}

impl CodexService {
    /// Why the service cannot yet run sandboxed commands. Only the Windows service requires
    /// setup. Fails when it cannot answer the readiness request.
    pub(crate) async fn sandbox_unavailable_reason(
        &self,
    ) -> Result<Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>, CodexError> {
        if self.dependencies().guest.is_some() || PathRules::NATIVE != PathRules::Windows {
            return Ok(None);
        }
        let reply = self
            .connection()?
            .request(WINDOWS_SANDBOX_READINESS_METHOD, &())
            .await?;
        let reason = match read_windows_sandbox_readiness(&reply) {
            CodexWindowsSandboxReadiness::Ready => return Ok(None),
            CodexWindowsSandboxReadiness::NotConfigured => "Windows sandbox not configured",
            CodexWindowsSandboxReadiness::UpdateRequired => "Windows sandbox update required",
        };
        Ok(Some(
            FreeFormText::new(reason.to_owned()).expect("a short sandbox status"),
        ))
    }
}

/// The readiness a `windowsSandbox/readiness` reply names.
fn read_windows_sandbox_readiness(reply: &RawValue) -> CodexWindowsSandboxReadiness {
    let status = read_codex_object::<WindowsSandboxReadinessReply>(reply.get())
        .and_then(|reply| reply.status)
        .and_then(|status| serde_json::from_str::<String>(status.get()).ok());
    match status.as_deref() {
        Some("ready") => CodexWindowsSandboxReadiness::Ready,
        Some("updateRequired") => CodexWindowsSandboxReadiness::UpdateRequired,
        Some(_) | None => CodexWindowsSandboxReadiness::NotConfigured,
    }
}
