//! The machine's callback tools for the agent and workflow editors.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_agent::definition::tool_catalog::{
    definition_tool_choices, index_callback_selectors,
};
use sidekicks_agent::tools::group::AgentTool;
use sidekicks_contracts::callback_tool::{
    AgentCallbackToolList, AgentCallbackToolListRequest, AgentCallbackToolListResponse,
    CallbackToolEntry,
};
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::driver::contract::error::bound_provider_words;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::tool_call_action::tool_word;

use crate::agent_tools::executor::{callback_tools, provider_callbacks};

/// Registers `agent.callbackTool.list` over `offered`, the session tools this daemon's life offers,
/// which the start registers once the tool server has fixed them. Fails the start when the method
/// is already registered.
pub(crate) fn register_callback_tool_list(
    registry: &mut MethodRegistryBuilder,
    offered: &'static [AgentTool],
    providers: Arc<ProviderRegistry>,
) -> Result<(), RegistrationError> {
    registry.register::<AgentCallbackToolList, _>(
        move |request: AgentCallbackToolListRequest, _context: HandlerContext| {
            let providers = Arc::clone(&providers);
            async move {
                if let Some(context) = request.definition {
                    return definition_tool_choices(&context, &providers, |descriptor| {
                        provider_callbacks(
                            offered,
                            Some(descriptor),
                            |tool| callback_entry(tool.description.name, tool.description.summary),
                            |tool| callback_entry(&tool.name, &tool.description),
                        )
                        .into_iter()
                        .collect()
                    });
                }
                let mut tools = callback_tools(offered)
                    .map(|(name, summary)| callback_entry(name, summary))
                    .collect::<Result<Vec<_>, _>>()?;
                index_callback_selectors(&mut tools, &providers)?;
                Ok(AgentCallbackToolListResponse {
                    tools,
                    choices: None,
                })
            }
            .boxed()
        },
    )
}

fn callback_entry(name: &str, description: &str) -> Result<CallbackToolEntry, HandlerError> {
    Ok(CallbackToolEntry {
        native_selectors: None,
        name: FreeFormText::new(name.to_owned())
            .map_err(|error| HandlerError::Internal(error.into()))?,
        label: tool_word(name).and_then(|word| bound_provider_words(word.as_str())),
        description: BoundedText::new(description.to_owned()).ok_or_else(|| {
            HandlerError::Internal("callback tool description exceeds its limit".into())
        })?,
    })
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
        let providers =
            sidekicks_provider::driver::test_registry::registry_of_first_providers(Vec::new());
        register_callback_tool_list(&mut builder, &OFFERED, std::sync::Arc::new(providers))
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
