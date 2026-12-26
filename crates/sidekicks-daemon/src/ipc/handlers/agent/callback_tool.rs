//! The machine's callback tools for the agent and workflow editors.

use futures::FutureExt as _;
use sidekicks_agent::tools::group::AgentTool;
use sidekicks_contracts::callback_tool::{
    AgentCallbackToolList, AgentCallbackToolListResponse, CallbackToolEntry,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::driver::contract::error::bound_provider_words;
use sidekicks_provider::tool_call_action::tool_word;

use crate::agent_tools::executor::callback_tools;

/// Registers `agent.callbackTool.list` over `offered`, the session tools this daemon's life offers,
/// which the start registers once the tool server has fixed them. Fails the start when the method
/// is already registered.
pub(crate) fn register_callback_tool_list(
    registry: &mut MethodRegistryBuilder,
    offered: &'static [AgentTool],
) -> Result<(), RegistrationError> {
    registry.register::<AgentCallbackToolList, _>(
        move |_: EmptyPayload, _context: HandlerContext| {
            async move {
                Ok(AgentCallbackToolListResponse {
                    tools: callback_tool_entries(offered)?,
                })
            }
            .boxed()
        },
    )
}

fn callback_tool_entries(tools: &[AgentTool]) -> Result<Vec<CallbackToolEntry>, HandlerError> {
    callback_tools(tools)
        .map(|(name, description)| {
            Ok(CallbackToolEntry {
                name: FreeFormText::new(name.to_owned())
                    .map_err(|error| HandlerError::Internal(error.into()))?,
                label: tool_word(name).and_then(|word| bound_provider_words(word.as_str())),
                description: BoundedText::new(description.to_owned()).ok_or_else(|| {
                    HandlerError::Internal("callback tool description exceeds its limit".into())
                })?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sidekicks_agent::tools::group::AgentTool;
    use sidekicks_agent::tools::session;
    use sidekicks_ipc::call_fixtures::{context, request};
    use sidekicks_ipc::registry::{Dispatch as _, MethodRegistryBuilder, Reply};

    use super::register_callback_tool_list;

    /// One session tool, offered alone.
    static OFFERED: [AgentTool; 1] = [session::TOOLS[0]];

    #[tokio::test]
    async fn the_picker_gets_the_offered_tool_name_and_its_transcript_word() {
        let mut builder = MethodRegistryBuilder::new();
        register_callback_tool_list(&mut builder, &OFFERED)
            .expect("agent.callbackTool.list registers once");
        let registry = builder.freeze();

        let Ok(Reply::Result(answer)) = registry
            .dispatch(
                request("agent.callbackTool.list", Some(&json!({}))),
                context(1),
            )
            .await
        else {
            panic!("the list answers");
        };
        let answer: serde_json::Value =
            serde_json::from_slice(&answer.json).expect("the answer is JSON");
        let tools = answer["tools"].as_array().expect("the answer lists tools");
        assert!(
            !tools
                .iter()
                .any(|tool| tool["name"] == session::TOOLS[1].description.name)
        );
        assert_eq!(tools[0]["name"], session::TOOLS[0].description.name);
        assert_eq!(
            tools[0]["description"],
            session::TOOLS[0].description.summary
        );
        assert_eq!(tools[0]["label"], "SessionList");
    }
}
