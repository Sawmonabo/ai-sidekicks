//! An organization binding has one inventory row. An operation on a live server
//! instead needs the declaration its own account supplied.

use std::collections::HashMap;
use std::mem;

use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::mcp_server::read::McpServerDeclaration;

use super::{McpBindingKey, McpBindingRead, McpBindingRow};
use crate::binding::check_policy;
use crate::errors::McpRefusal;

/// A declaration tied to one account can authorize only that account. Preserve
/// a policy refusal even when the provider also omitted the server from its load.
pub(crate) fn permitted_source<'a>(
    declaration: &'a McpServerDeclaration,
    readable: &[ProviderAccountId],
) -> Option<Result<&'a ProviderAccountId, McpRefusal>> {
    let (account, loaded) = declaration.managed_account()?;
    let binding = &declaration.binding;
    Some(
        check_policy(binding, &declaration.kept_out_by, None, Some(account)).and_then(|()| {
            if loaded && readable.contains(account) {
                Ok(account)
            } else {
                Err(McpRefusal::ServerConfigUnreadable {
                    binding: Box::new(binding.clone()),
                })
            }
        }),
    )
}

/// Prefer a permitted, loaded declaration over a masked status. Selection and
/// account id break ties independently of the order of the provider's reply.
pub(crate) fn preference<'a>(
    declaration: &'a McpServerDeclaration,
    readable: &[ProviderAccountId],
    selected: Option<&ProviderAccountId>,
) -> (bool, bool, bool, &'a str) {
    let Some((account, _)) = declaration.managed_account() else {
        return (false, false, false, "");
    };
    let denied = permitted_source(declaration, readable).is_some_and(|result| result.is_err());
    let incomplete = declaration.managed_revision().is_none()
        || match declaration.config {
            McpServerConfigView::Http { .. } | McpServerConfigView::Sse { .. } => {
                declaration.sign_in_endpoint().is_none()
            }
            McpServerConfigView::Unknown { .. } => true,
            McpServerConfigView::Stdio { .. } | McpServerConfigView::Ws { .. } => false,
        };
    (
        denied,
        incomplete,
        Some(account) != selected,
        account.as_str(),
    )
}

/// Keep the preferred declaration intact, including its private endpoint identity.
/// Account-scoped exclusions from the other reports still belong on the same row.
pub(super) fn inventory_rows(
    rows: Vec<(McpBindingKey, McpBindingRow)>,
    readable: &[ProviderAccountId],
    selected: Option<&ProviderAccountId>,
) -> Vec<(McpBindingKey, McpBindingRow)> {
    let mut positions = HashMap::<McpBindingKey, usize>::new();
    let mut listed = Vec::<(McpBindingKey, McpBindingRow)>::with_capacity(rows.len());
    for (key, mut row) in rows {
        if row.declaration.managed_account().is_some() {
            if let Some(&index) = positions.get(&key) {
                let kept = &mut listed[index].1.declaration;
                let other = &mut row.declaration;
                if preference(other, readable, selected) < preference(kept, readable, selected) {
                    mem::swap(kept, other);
                }
                for policy in other.kept_out_by.drain(..) {
                    if policy.provider_account_id.is_some() && !kept.kept_out_by.contains(&policy) {
                        kept.kept_out_by.push(policy);
                    }
                }
                continue;
            }
            positions.insert(key.clone(), listed.len());
        }
        listed.push((key, row));
    }
    listed
}

impl McpBindingRead {
    /// Calls and reconnects cannot substitute another account for a missing declaration.
    pub(super) fn row_for(
        &self,
        account: Option<&ProviderAccountId>,
    ) -> Result<&McpBindingRow, McpRefusal> {
        std::iter::once(&self.row)
            .chain(&self.other_accounts)
            .find(|row| {
                row.declaration
                    .managed_account()
                    .is_none_or(|(owner, _)| Some(owner) == account)
            })
            .ok_or_else(|| McpRefusal::ServerNotRunning {
                binding: Box::new(self.row.declaration.binding.clone()),
            })
    }
}
