//! A declaration read can overtake a probe. Keep an index into the current
//! declarations so an unchanged source can still accept the probe's answer.

use std::collections::HashMap;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_provider::driver::mcp_server::read::{
    McpAccountServers, McpAccountSignIn, McpServerDeclaration,
};
use sidekicks_std::mutex_lock::lock;

use super::{McpAttributionRoots, McpAttributionTable};
use crate::binding::store::McpBindingKey;

type Source = (McpBindingKey, Option<ProviderAccountId>);

#[derive(Debug, Default)]
pub(super) struct ProbeSources(HashMap<Source, Position>);

#[derive(Debug)]
struct Position {
    account: Option<usize>,
    row: usize,
    since: u64,
}

impl McpAttributionTable {
    /// The earliest read that could have observed this exact current declaration.
    /// The source can outlive many reads that did not ask for observations.
    pub(crate) fn probe_since(&self, declaration: &McpServerDeclaration) -> Option<u64> {
        lock(&self.roots).probe_since(&source(declaration), declaration)
    }
}

impl McpAttributionRoots {
    pub(super) fn index_probe_sources(
        &mut self,
        provider: &ProviderId,
        config: Option<&[McpServerDeclaration]>,
        accounts: Option<&[McpAccountServers]>,
    ) {
        let mut next = ProbeSources::default();
        let mut index = |account, rows: &[McpServerDeclaration], previous: Option<&u64>| {
            for (row, declaration) in rows.iter().enumerate() {
                let key = source(declaration);
                // The previous contrary report rules out earlier probes, including
                // a report that omitted a source since added back under the same name.
                let since = self
                    .probe_since(&key, declaration)
                    .unwrap_or_else(|| previous.map_or(0, |stamp| stamp + 1));
                next.0.insert(
                    key,
                    Position {
                        account,
                        row,
                        since,
                    },
                );
            }
        };
        if let Some(rows) =
            config.or_else(|| self.config_declarations.get(provider).map(Vec::as_slice))
        {
            index(None, rows, self.applied_stamps.get(provider));
        }
        if let Some(accounts) =
            accounts.or_else(|| self.account_declared.get(provider).map(Vec::as_slice))
        {
            for (account, servers) in accounts.iter().enumerate() {
                if let Some(rows) = &servers.declarations {
                    index(
                        Some(account),
                        rows,
                        self.applied_account_stamps.get(provider),
                    );
                }
            }
        }
        self.probe_sources.insert(provider.clone(), next);
    }

    fn probe_since(&self, key: &Source, declaration: &McpServerDeclaration) -> Option<u64> {
        let provider = &key.0.provider;
        let position = self.probe_sources.get(provider)?.0.get(key)?;
        let rows = match position.account {
            Some(index) => self
                .account_declared
                .get(provider)?
                .get(index)?
                .declarations
                .as_ref()?,
            None => self.config_declarations.get(provider)?,
        };
        let current = rows.get(position.row)?;
        // Descriptions, live sign-in state, plugin verdicts and project policy
        // can change without changing which process or address was observed.
        (current.config == declaration.config
            && current.managed_account() == declaration.managed_account()
            && current.managed_revision() == declaration.managed_revision()
            && current.sign_in_settings == declaration.sign_in_settings
            && current.sign_in_endpoint() == declaration.sign_in_endpoint()
            && selected(current) == selected(declaration))
        .then_some(position.since)
    }
}

impl ProbeSources {
    pub(super) fn retire(&mut self, key: &McpBindingKey, next: u64) {
        for ((binding, _), position) in &mut self.0 {
            if binding == key {
                position.since = next;
            }
        }
    }
}

fn source(row: &McpServerDeclaration) -> Source {
    (
        McpBindingKey::of(&row.binding),
        row.managed_account().map(|(owner, _)| owner.clone()),
    )
}

fn selected(row: &McpServerDeclaration) -> Option<&ProviderAccountId> {
    match row.account_sign_in.as_ref()? {
        McpAccountSignIn::Reported { selected, .. } => selected.as_ref(),
        McpAccountSignIn::Managed { .. } | McpAccountSignIn::Unread => None,
    }
}
