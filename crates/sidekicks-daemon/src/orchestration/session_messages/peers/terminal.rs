//! A terminal send has no app event. Its provider retains the original callback.
//! Only a retry of a waiting send can read its reply.

use sidekicks_agent::tools::session::send::{DESCRIPTION, SessionSendArguments};
use sidekicks_agent::tools::session::start::{self, SessionStartArguments};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::peer::send::PeerMessage;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::driver::import::terminal::TerminalInvocation;

use super::{
    Delivery, SessionMessageService, SessionSendError, State, submission_digest,
    terminal_message_id,
};

struct TerminalMessage {
    name: Option<String>,
    body: FreeFormText<{ usize::MAX }>,
    result: Option<String>,
}

impl SessionMessageService {
    /// Reconstruct one queued envelope after losing its in-memory copy. Missing
    /// or conflicting evidence never authorizes a send. A read error leaves it held.
    pub(super) async fn recover_terminal_message(
        &self,
        row: &Delivery,
    ) -> Result<Option<PeerMessage>, SessionSendError> {
        let binding = &row.binding;
        let route = binding.route;
        let (Some(provider), Some(native), Some(call), Some(mode)) = (
            &binding.terminal_provider,
            &binding.terminal_conversation,
            &binding.terminal_call,
            binding.terminal_level,
        ) else {
            return Ok(None);
        };
        if !binding.outgoing
            || !binding.terminal
            || row.finished
            || row.attempted
            || row.terminal_state != Some(State::Queued)
            || route.source != row.local
            || route.message_id != terminal_message_id(provider, row.local, call)
        {
            return Ok(None);
        }
        let tool = if binding.opening.is_some() {
            start::DESCRIPTION.name
        } else {
            DESCRIPTION.name
        };
        let request = TerminalInvocation {
            reference: row.local,
            conversation: native.clone(),
            call: call.clone(),
            tool: tool.to_owned(),
            include_result: false,
        };
        let Some(input) = self
            .read_terminal_message(provider, request, &binding.digest)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(PeerMessage {
            route,
            name: input.name.unwrap_or_else(|| row.local.to_string()),
            mode,
            body: input.body,
            opening: binding.opening.clone(),
            files: binding.files.clone(),
            hop_chain: Vec::new(),
        }))
    }

    /// The receipt has already identified the original submission. Missing or
    /// unreadable history leaves its disposition intact, including a refusal.
    pub(in crate::orchestration::session_messages) async fn terminal_wait_result(
        &self,
        call: &CallbackToolInvocation,
        digest: &str,
    ) -> Option<String> {
        let terminal = call.terminal.as_ref()?;
        let request = TerminalInvocation {
            reference: call.session_id,
            conversation: terminal.conversation.to_string(),
            call: call.tool_call_id.clone(),
            tool: call.tool_name.as_str().to_owned(),
            include_result: true,
        };
        match self
            .read_terminal_message(&terminal.provider, request, digest)
            .await
        {
            Ok(input) => input?.result,
            Err(_) => {
                tracing::debug!("the terminal's original wait reply could not be read");
                None
            }
        }
    }

    async fn read_terminal_message(
        &self,
        provider: &ProviderId,
        invocation: TerminalInvocation,
        digest: &str,
    ) -> Result<Option<TerminalMessage>, SessionSendError> {
        let providers = &self.directory.providers;
        let descriptor = providers.descriptor(provider)?;
        if descriptor.terminal_tool_level.is_none() || !descriptor.callback_tools_asked {
            return Ok(None);
        }
        let driver = providers.lookup(provider)?;
        let Some(reader) = driver.conversation_reader() else {
            return Ok(None);
        };

        let source = invocation.reference;
        let tool = if invocation.tool == start::DESCRIPTION.name {
            start::DESCRIPTION.name
        } else if invocation.tool == DESCRIPTION.name {
            DESCRIPTION.name
        } else {
            return Ok(None);
        };
        let Some(input) = reader.read_terminal_invocation(invocation).await? else {
            return Ok(None);
        };
        let (hash, body, wait) = if tool == start::DESCRIPTION.name {
            let Ok(request) = serde_json::from_str::<SessionStartArguments>(input.arguments.get())
            else {
                return Ok(None);
            };
            (
                submission_digest(tool, source, None, Some(provider), &request)?,
                request.message,
                request.wait,
            )
        } else {
            let Ok(request) = serde_json::from_str::<SessionSendArguments>(input.arguments.get())
            else {
                return Ok(None);
            };
            (
                submission_digest(tool, source, None, Some(provider), &request)?,
                request.message,
                request.wait,
            )
        };
        if hash != digest {
            return Ok(None);
        }
        Ok(Some(TerminalMessage {
            name: input.name,
            body,
            result: input.result.filter(|_| wait == Some(true)),
        }))
    }
}
