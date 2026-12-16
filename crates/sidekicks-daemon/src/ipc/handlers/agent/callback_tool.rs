//! `agent.callbackTool.list`: the daemon's callback tools as the allowlist picker reads them, the
//! session tools this daemon's life offers. The machine's own catalog: no session is read.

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

/// Registers `agent.callbackTool.list` over `offered`, the session tools this daemon's life offers,
/// which the start registers once the tool server has fixed them. Fails the start when the method
/// is already registered.
pub(crate) fn register_callback_tool_list(
    registry: &mut MethodRegistryBuilder,
    offered: &'static [AgentTool],
) -> Result<(), RegistrationError> {
    registry.register::<AgentCallbackToolList, _>(
        move |_: EmptyPayload, _context: HandlerContext| {
            let tools = callback_tool_entries(offered);
            async move { Ok::<_, HandlerError>(AgentCallbackToolListResponse { tools }) }.boxed()
        },
    )
}

// Each of `tools` as the picker lists it: its name, its summary line, and no label, since no
// session tool carries words of its own beyond its name.
fn callback_tool_entries(tools: &[AgentTool]) -> Vec<CallbackToolEntry> {
    tools
        .iter()
        .map(|tool| (tool.description.name, tool.description.summary))
        .chain(
            crate::agent_tools::browser::BROWSER_TOOLS
                .iter()
                .map(|tool| (tool.name.as_str(), tool.description.as_str())),
        )
        .map(|(name, description)| CallbackToolEntry {
            name: FreeFormText::new(name.to_owned())
                .expect("a session tool's name fits a provider tool name"),
            label: None,
            description: BoundedText::new(description.to_owned())
                .expect("a session tool's summary fits a provider tool description"),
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

    // The list answers each offered session tool by its name and summary and sends no `label` for
    // a tool without one, so the screen draws its name. Killed by a list of `session::TOOLS` in
    // place of the offered set, or an empty label sent.
    #[tokio::test]
    async fn an_offered_tool_without_a_label_is_listed_with_none() {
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
        assert!(
            tools[0].get("label").is_none(),
            "a tool without a label is sent without one"
        );
    }
}
