//! The catalog an agent's tool allowlist names from, for one provider binding: the provider's own
//! built-in tools from its descriptor, the daemon's callback tools a spawn of it is offered and the
//! configured tool servers. A name none of the three lists has left the catalog, and resolution
//! refuses it with the catalog's names beside it.

use sidekicks_contracts::agent::definition::ToolName;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::ProviderDescriptor;

use crate::tools::group::{AgentTool, AgentToolGroup};

/// The allowlisted names no source of the catalog lists, and every name the catalog does list,
/// which the `allowlistUnrealizable` refusal carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnlistedTools {
    /// The allowlisted names no source lists, in the allowlist's order; at least one.
    pub tool_names: BoundedVec<ToolName, 1, { usize::MAX }>,
    /// Every name the catalog lists for the binding: the built-in tools in the descriptor's order,
    /// then the callback tools, then the configured tool servers.
    pub supported_tool_names: Vec<ToolName>,
}

/// Checks `allowlist` against the catalog of the provider `descriptor` describes (which the caller
/// reads through the provider registry): its built-in tools, those of `callback_tools` a spawn of
/// it is offered, and `tool_server_names`, the names the configured tool servers' catalog lists as
/// an allowlist spells them; `None` when every name is listed. Names are compared as stored, in the
/// provider's own spelling.
pub fn find_unlisted_tools(
    allowlist: &[ToolName],
    descriptor: &ProviderDescriptor,
    callback_tools: &[AgentTool],
    tool_server_names: &[ToolName],
) -> Option<UnlistedTools> {
    let offered = AgentToolGroup::session(callback_tools, descriptor.own_wake_up_tool);
    let built_in_names = descriptor.built_in_tools.iter().map(|&(name, _)| name);
    let callback_names = offered.tools.iter().map(|tool| tool.description.name);
    let own_names: Vec<&str> = built_in_names.chain(callback_names).collect();
    let is_listed =
        |name: &ToolName| own_names.contains(&name.as_str()) || tool_server_names.contains(name);
    let unlisted: Vec<ToolName> = allowlist
        .iter()
        .filter(|name| !is_listed(name))
        .cloned()
        .collect();
    let tool_names = BoundedVec::new(unlisted)?;
    let supported_tool_names = own_names
        .into_iter()
        .map(|name| {
            FreeFormText::new(name.to_owned()).expect("a built-in or callback tool's name fits")
        })
        .chain(tool_server_names.iter().cloned())
        .collect();
    Some(UnlistedTools {
        tool_names,
        supported_tool_names,
    })
}
