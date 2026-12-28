//! MCP server bindings: the store of each binding's governance row, the resolver that folds
//! each provider's reading into binding rows and keeps which binding a server name a session
//! reports resolves to, and the set of tool servers a session opens with.

use std::path::PathBuf;

use sidekicks_contracts::mcp::governance::McpServerBlockedByPolicyDetails;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::mcp::server::inventory::McpOverrideOrigin;
use sidekicks_contracts::mcp::server::policy::{McpKeepOutPolicy, McpPolicyKeepOut};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_provider::driver::mcp_server::write::McpWriteFailureWords;

use crate::errors::McpRefusal;

pub mod private;
pub mod resolver;
pub mod session_tool_servers;
pub mod store;

/// Builds the arm of `$entry`, a type with one arm per binding scope, for `$binding`, the binding's
/// identity moved into the arm beside the named locals.
macro_rules! binding_arm {
    ($entry:ident, $binding:expr, { $($member:ident),* $(,)? }) => {
        match $binding {
            ::sidekicks_contracts::mcp::server::McpServerBindingRef::User {
                provider,
                server_name,
            } => $entry::User {
                provider,
                server_name,
                $($member,)*
            },
            ::sidekicks_contracts::mcp::server::McpServerBindingRef::Project {
                provider,
                scope_ref,
                place,
                server_name,
            } => $entry::Project {
                provider,
                scope_ref,
                place,
                server_name,
                $($member,)*
            },
            ::sidekicks_contracts::mcp::server::McpServerBindingRef::Local {
                provider,
                scope_ref,
                place,
                server_name,
            } => $entry::Local {
                provider,
                scope_ref,
                place,
                server_name,
                $($member,)*
            },
            ::sidekicks_contracts::mcp::server::McpServerBindingRef::Plugin {
                provider,
                scope_ref,
                server_name,
            } => $entry::Plugin {
                provider,
                scope_ref,
                server_name,
                $($member,)*
            },
            ::sidekicks_contracts::mcp::server::McpServerBindingRef::Connector {
                provider,
                scope_ref,
                server_name,
            } => $entry::Connector {
                provider,
                scope_ref,
                server_name,
                $($member,)*
            },
            ::sidekicks_contracts::mcp::server::McpServerBindingRef::Managed {
                provider,
                server_name,
            } => $entry::Managed {
                provider,
                server_name,
                $($member,)*
            },
        }
    };
}
pub(crate) use binding_arm;

/// Extracts fields shared by all six scopes without carrying separate matches in each operation.
macro_rules! binding_fields {
    ($entry:ident, $request:expr, $($member:ident),+ $(,)?) => {
        match $request {
            $entry::User { $($member,)+ .. }
            | $entry::Project { $($member,)+ .. }
            | $entry::Local { $($member,)+ .. }
            | $entry::Plugin { $($member,)+ .. }
            | $entry::Connector { $($member,)+ .. }
            | $entry::Managed { $($member,)+ .. } => ($($member,)+)
        }
    };
}
pub(crate) use binding_fields;

/// The root a `project` or `local` binding is declared at; `None` for every other scope.
pub(crate) fn declared_root(binding: &McpServerBindingRef) -> Option<PlacedPath> {
    match binding {
        McpServerBindingRef::Project {
            scope_ref, place, ..
        }
        | McpServerBindingRef::Local {
            scope_ref, place, ..
        } => Some(PlacedPath {
            path: scope_ref.clone(),
            place: place.clone(),
        }),
        McpServerBindingRef::User { .. }
        | McpServerBindingRef::Plugin { .. }
        | McpServerBindingRef::Connector { .. }
        | McpServerBindingRef::Managed { .. } => None,
    }
}

/// The folder on this computer `root` is at: its path, or in a WSL distribution that folder's
/// Windows form.
pub(crate) fn root_folder(root: &PlacedPath) -> PathBuf {
    sidekicks_platforms::wsl::host_path(
        root.place.as_ref(),
        std::path::Path::new(root.path.as_str()),
    )
}

/// Refuses a server excluded at this root and account. A scoped restriction never becomes
/// machine-wide when a caller has no account or project.
pub(crate) fn check_policy(
    binding: &McpServerBindingRef,
    policies: &[McpPolicyKeepOut],
    root: Option<&PlacedPath>,
    account: Option<&sidekicks_contracts::provider::account::record::ProviderAccountId>,
) -> Result<(), McpRefusal> {
    if let Some(policy) = policies.iter().find(|policy| {
        policy
            .project_root
            .as_ref()
            .is_none_or(|project| Some(project) == root)
            && policy
                .provider_account_id
                .as_ref()
                .is_none_or(|id| Some(id) == account)
    }) {
        return Err(blocked_by_policy(
            binding,
            policy.policy,
            policy.origin.clone(),
            None,
        ));
    }
    Ok(())
}

/// Keep the facts the inventory or the provider's own refusal actually identified.
pub(crate) fn blocked_by_policy(
    binding: &McpServerBindingRef,
    policy: Option<McpKeepOutPolicy>,
    origin: Option<McpOverrideOrigin>,
    words: Option<&McpWriteFailureWords>,
) -> McpRefusal {
    McpRefusal::ServerBlockedByPolicy(Box::new(McpServerBlockedByPolicyDetails {
        provider: binding.provider().clone(),
        server_name: binding.server_name().clone(),
        policy,
        origin,
        provider_failure_detail: words.and_then(McpWriteFailureWords::provider_failure_detail),
    }))
}
