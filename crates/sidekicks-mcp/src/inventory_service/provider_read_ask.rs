//! What one inventory read asks a provider's driver for, in the four shapes its callers ask.

use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_provider::driver::mcp_server::read::{McpPluginCheck, McpProbeScope};

use crate::binding::store::McpBindingLanding;

/// What one read asks a provider's driver for: whether to read again what it keeps, which bindings
/// to probe, a change's row to lay over what the store keeps, and whether to ask for the
/// provider's own verdict on each plugin.
pub(super) struct McpProviderReadAsk<'landing> {
    /// Whether the driver reads again what it keeps between reads.
    pub(super) is_refresh: bool,
    /// The one binding whose sign-in decision must be current for this command.
    pub(super) sign_in_check: Option<&'landing McpServerBindingRef>,
    /// The bindings the driver probes.
    pub(super) probe: McpProbeScope,
    /// A change's row, laid over what the store keeps, for an answer read before it commits.
    pub(super) landing: Option<McpBindingLanding<'landing>>,
    /// Whether the driver reads its provider's own verdict on each plugin.
    pub(super) asks_plugin_verdicts: bool,
    /// Selected plugin bindings that need a current decision before use.
    pub(super) plugin_checks: Vec<McpPluginCheck>,
}

impl<'landing> McpProviderReadAsk<'landing> {
    /// A page's read: nothing read again and nothing probed, with the plugin verdicts.
    pub(super) fn page() -> Self {
        Self {
            is_refresh: false,
            sign_in_check: None,
            probe: McpProbeScope::None,
            landing: None,
            asks_plugin_verdicts: true,
            plugin_checks: Vec::new(),
        }
    }

    /// A refresh that runs its provider's probe: what the driver keeps read again and every
    /// binding probed, with the plugin verdicts.
    pub(super) fn refresh() -> Self {
        Self {
            is_refresh: true,
            probe: McpProbeScope::EveryBinding,
            ..Self::page()
        }
    }

    /// A read of the declarations alone, with no plugin verdict.
    pub(super) fn declarations() -> Self {
        Self {
            asks_plugin_verdicts: false,
            ..Self::page()
        }
    }

    /// A change's answer, with `landing`'s row laid over what the store keeps and no plugin
    /// verdict, whose read may start a provider process.
    pub(super) fn change_answer(landing: Option<McpBindingLanding<'landing>>) -> Self {
        Self {
            landing,
            ..Self::declarations()
        }
    }
}
