//! A terminal send has no app event. Recover the input of the admitted provider
//! callback only, never an unverified destination chosen from the message text.

use sidekicks_agent::tools::session::send::{DESCRIPTION, SessionSendArguments};
use sidekicks_agent::tools::session::start::{self, SessionStartArguments};
use sidekicks_contracts::session::peer::send::PeerMessage;
use sidekicks_provider::driver::import::terminal::TerminalInvocation;

use super::{
    Delivery, SessionMessageService, SessionSendError, State, submission_digest,
    terminal_message_id,
};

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
        let providers = &self.directory.providers;
        let descriptor = providers.descriptor(provider)?;
        if descriptor.terminal_tool_level.is_none() || !descriptor.callback_tools_asked {
            return Ok(None);
        }
        let driver = providers.lookup(provider)?;
        let Some(reader) = driver.conversation_reader() else {
            return Ok(None);
        };

        let tool = if binding.opening.is_some() {
            start::DESCRIPTION.name
        } else {
            DESCRIPTION.name
        };
        let Some(input) = reader
            .read_terminal_invocation(TerminalInvocation {
                reference: row.local,
                conversation: native.clone(),
                call: call.clone(),
                tool: tool.to_owned(),
            })
            .await?
        else {
            return Ok(None);
        };
        let (hash, body) = if binding.opening.is_some() {
            let Ok(request) = serde_json::from_str::<SessionStartArguments>(input.arguments.get())
            else {
                return Ok(None);
            };
            (
                submission_digest(tool, row.local, None, Some(provider), &request)?,
                request.message,
            )
        } else {
            let Ok(request) = serde_json::from_str::<SessionSendArguments>(input.arguments.get())
            else {
                return Ok(None);
            };
            (
                submission_digest(tool, row.local, None, Some(provider), &request)?,
                request.message,
            )
        };
        if hash != binding.digest {
            return Ok(None);
        }
        Ok(Some(PeerMessage {
            route,
            name: input.name.unwrap_or_else(|| row.local.to_string()),
            mode,
            body,
            opening: binding.opening.clone(),
            files: binding.files.clone(),
            hop_chain: Vec::new(),
        }))
    }
}
