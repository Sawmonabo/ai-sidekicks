//! The read-only inventory row, including provider verdicts, policy and redacted config.

use sidekicks_contracts::mcp::server::McpServerStatus;
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::inventory::{
    McpAnsweredInventoryEntry, McpOverrideOrigin, McpServerInventoryEntry,
    McpStoreUnavailableInventoryEntry,
};
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_provider::driver::mcp_server::read::{McpNativeSignInState, McpPluginVerdict};

use super::tool::tool_readings;
use super::{
    McpBindingKey, McpBindingRow, McpInventoryContext, McpInventoryService, failure_reason_text,
};
use crate::binding::binding_arm;
use crate::binding::store::PROJECT_SWITCH_SCOPES;
use crate::sign_in::server::InventorySignIn;

impl McpInventoryService {
    /// Apply the provider verdict and withhold write-only arguments before serialization.
    pub(super) fn entry(
        &self,
        key: &McpBindingKey,
        row: McpBindingRow,
        context: &McpInventoryContext,
        read_at: &WireInstant,
        stamp: Option<u64>,
        sign_in: InventorySignIn,
    ) -> McpServerInventoryEntry {
        let enabled = row.own_switch();
        let McpBindingRow {
            declaration,
            stored,
        } = row;
        let account = declaration.managed_account().map(|(owner, _)| owner);
        let managed = account.is_some();
        let status_reading = self.sources.tracker.inventory_reading(key, account, || {
            stamp.is_some_and(|stamp| {
                self.sources
                    .attribution
                    .is_current_read(&key.provider, stamp)
            })
        });
        let server_binding_id = key.server_binding_id();
        let native = declaration.native_sign_in();
        let observed_sign_in = sign_in
            .observed
            .filter(|_| sign_in.permitted || sign_in.can_sign_out);
        let mut config = declaration.config;
        let mut has_secret_args = false;
        if let McpServerConfigView::Stdio { args, .. } = &mut config
            && stored.as_ref().is_none_or(|stored| stored.has_secret_args)
        {
            has_secret_args = args.take().is_some();
        }
        let sign_in_by_provider = native.is_some();
        let can_sign_out = sign_in.can_sign_out;
        let is_signed_in = native.map_or(can_sign_out, |state| {
            state != McpNativeSignInState::SignedOut
        });
        let proof_of_possession_required = sign_in.requires_proof;
        let description = declaration.description;
        let display_name = declaration.display_name;
        let plugin_label = declaration.plugin_label;
        let can_sign_in = sign_in.permitted && !proof_of_possession_required;
        let kept_out_by = declaration.kept_out_by;
        let legs = (!status_reading.legs.is_empty()).then_some(status_reading.legs);
        let (status, observed_at, failure_reason) = match declaration.plugin_verdict {
            Some(McpPluginVerdict::NotLoaded { reason }) => (
                McpServerStatus::Failed,
                Some(read_at.clone()),
                failure_reason_text(&reason),
            ),
            Some(McpPluginVerdict::Unread) => {
                (McpServerStatus::Unknown, Some(read_at.clone()), None)
            }
            // A missing account report cannot override a session serving this binding.
            None if declaration.unreported_text.is_some() && (!managed || legs.is_none()) => (
                McpServerStatus::Failed,
                Some(read_at.clone()),
                declaration
                    .unreported_text
                    .as_deref()
                    .and_then(failure_reason_text),
            ),
            None => (
                status_reading.status,
                status_reading.observed_at,
                status_reading
                    .failure_text
                    .filter(|_| {
                        legs.is_none() || matches!(config, McpServerConfigView::Stdio { .. })
                    })
                    .and_then(|text| failure_reason_text(&text)),
            ),
        };
        let superseded_in = unique_places(declaration.superseded_in);
        let organization_managed = declaration.organization_managed;
        let Some(stored) = stored else {
            let binding_store_unavailable = True::default();
            // Where the per-project switch lives in the store, the driver's roots alone would read
            // as switched off nowhere else, so the member is absent.
            let disabled_in = if PROJECT_SWITCH_SCOPES.contains(&key.scope) {
                None
            } else {
                unique_places(declaration.disabled_in)
            };
            return McpServerInventoryEntry::StoreUnavailable(binding_arm!(
                McpStoreUnavailableInventoryEntry,
                declaration.binding,
                {
                    server_binding_id,
                    config,
                    status,
                    legs,
                    observed_at,
                    failure_reason,
                    superseded_in,
                    disabled_in,
                    organization_managed,
                    is_signed_in,
                    sign_in_by_provider,
                    observed_sign_in,
                    can_sign_in,
                    can_sign_out,
                    kept_out_by,
                    has_secret_args,
                    description,
                    display_name,
                    plugin_label,
                    proof_of_possession_required,
                    binding_store_unavailable,
                    enabled,
                }
            ));
        };
        let enabled = enabled.expect("a row the store answered has its own switch");
        let disabled_in = unique_places(
            declaration
                .disabled_in
                .into_iter()
                .chain(stored.switched_off_in.iter().filter_map(|project_id| {
                    // A project with no attached mount has no root to name until it has one.
                    context
                        .attached_projects
                        .iter()
                        .find(|(attached, _root)| attached == project_id)
                        .map(|(_project_id, root)| McpOverrideOrigin::Placed(root.clone()))
                }))
                .collect(),
        );
        let tools = tool_readings(
            &status_reading.tools,
            stored
                .native_tool_baseline
                .as_ref()
                .map_or(&declaration.tool_defaults, |baseline| &baseline.defaults),
            &stored.tool_overrides,
        );
        let binding_store_unavailable = None;
        McpServerInventoryEntry::Answered(binding_arm!(
            McpAnsweredInventoryEntry,
            declaration.binding,
            {
                server_binding_id,
                config,
                status,
                legs,
                observed_at,
                failure_reason,
                superseded_in,
                disabled_in,
                organization_managed,
                is_signed_in,
                sign_in_by_provider,
                observed_sign_in,
                can_sign_in,
                can_sign_out,
                kept_out_by,
                has_secret_args,
                description,
                display_name,
                plugin_label,
                proof_of_possession_required,
                binding_store_unavailable,
                enabled,
                tools,
            }
        ))
    }
}

/// `places` without repeats, in their first order; absent where none is left.
fn unique_places(
    places: Vec<McpOverrideOrigin>,
) -> Option<UniqueList<McpOverrideOrigin, 1, { usize::MAX }>> {
    let mut unique: Vec<McpOverrideOrigin> = Vec::with_capacity(places.len());
    for place in places {
        if !unique.contains(&place) {
            unique.push(place);
        }
    }
    UniqueList::new(unique)
}
