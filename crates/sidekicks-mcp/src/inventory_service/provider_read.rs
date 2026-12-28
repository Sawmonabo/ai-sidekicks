//! Joins driver observations and stored governance without exposing an old argument list
//! under a replacement binding's privacy settings.

use std::collections::HashMap;
use std::error::Error;
use std::mem;

use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::mcp_server::read::McpServersReadRequest;

use super::{
    McpInventoryContext, McpInventoryError, McpInventoryService, McpProviderReadAsk,
    McpProviderRows, McpUnreadConfig, provider_account_ids,
};
use crate::binding::resolver::{McpAccountsAsked, McpBindingRow, resolve_binding_rows};
use crate::binding::store::McpBindingKey;
use crate::errors::McpRefusal;

impl McpInventoryService {
    /// The emulated private entries attached to this provider's requested roots.
    pub(super) async fn private_bindings(
        &self,
        provider: &ProviderId,
        roots: &[PlacedPath],
    ) -> Result<Vec<McpServerBindingRef>, McpRefusal> {
        if roots.is_empty()
            || !self
                .sources
                .providers
                .descriptor(provider)
                .is_ok_and(|descriptor| descriptor.is_mcp_local_scope_emulated)
        {
            return Ok(Vec::new());
        }
        let mut bindings = self
            .sources
            .store
            .private_bindings(provider)
            .await
            .map_err(|error| McpRefusal::BindingStoreUnavailable {
                cause: None,
                source: Some(Box::new(error)),
            })?;
        bindings.retain(|binding| {
            crate::binding::declared_root(binding).is_some_and(|root| roots.contains(&root))
        });
        Ok(bindings)
    }

    /// Reads one provider, then joins each declaration with its exact governance row.
    pub(super) async fn read_resolved_rows(
        &self,
        provider: &ProviderId,
        driver: &dyn ProviderDriver,
        context: &McpInventoryContext,
        ask: McpProviderReadAsk<'_>,
    ) -> Result<McpProviderRows<McpBindingRow>, McpInventoryError> {
        let McpProviderReadAsk {
            is_refresh,
            sign_in_check,
            probe,
            landing,
            asks_plugin_verdicts,
            plugin_checks,
        } = ask;
        let provider_account_ids = provider_account_ids(provider, context)?;
        let attached_roots = context.attached_roots();
        // A configuration change can finish (or remove the whole binding) while a driver
        // reads it. Read both ends of the interval before exposing any command arguments.
        let before = match self.sources.store.read_provider_bindings(provider).await {
            Ok(stored) => Some(stored),
            Err(error) if asks_plugin_verdicts => {
                tracing::warn!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not read MCP argument masks before the provider read"
                );
                None
            }
            Err(error) => {
                return Err(McpRefusal::BindingStoreUnavailable {
                    cause: None,
                    source: Some(Box::new(error)),
                }
                .into());
            }
        };
        let private = if before.is_some() {
            match self.private_bindings(provider, &attached_roots).await {
                Ok(bindings) => Some(bindings),
                Err(error) if asks_plugin_verdicts => {
                    tracing::warn!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "serving observable MCP servers without private bindings"
                    );
                    None
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let store_available = private.is_some();
        let request = McpServersReadRequest {
            attached_roots,
            provider_account_ids,
            is_refresh,
            sign_in_check: sign_in_check.cloned(),
            asks_plugin_verdicts,
            plugin_checks,
            probe,
            emulated_local_bindings: private.unwrap_or_default(),
        };
        let stamp = self.sources.attribution.stamp_read();
        let mut reading =
            driver
                .read_mcp_servers(request)
                .await
                .map_err(|source| McpInventoryError::Driver {
                    provider: provider.clone(),
                    source,
                })?;
        // Moved, not copied: the tracker keeps each probed server's tools and nothing below reads
        // the probe's readings.
        let probes = mem::take(&mut reading.probe_readings);
        let stored = if store_available {
            match self.sources.store.read_provider_bindings(provider).await {
                Ok(mut stored) => {
                    if let Some(landing) = &landing {
                        stored.record(landing);
                    }
                    Some(stored)
                }
                Err(error) if asks_plugin_verdicts => {
                    tracing::warn!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not read MCP governance after the provider read"
                    );
                    None
                }
                Err(error) => {
                    return Err(McpRefusal::BindingStoreUnavailable {
                        cause: None,
                        source: Some(Box::new(error)),
                    }
                    .into());
                }
            }
        } else {
            None
        };
        let attribution = &self.sources.attribution;
        if stored.is_some() {
            attribution.replace_provider_loaded(
                provider,
                driver.project_mcp_servers().as_deref(),
                &reading,
                McpAccountsAsked::Asked,
                stamp,
            );
        }
        let rows: Vec<(McpBindingKey, McpBindingRow)> =
            resolve_binding_rows(&reading, stored.as_ref())
                .into_iter()
                .map(|mut row| {
                    let key = McpBindingKey::of(&row.declaration.binding);
                    if let (Some(before), Some(after), Some(record)) =
                        (&before, &stored, &mut row.stored)
                    {
                        let replaced = landing.as_ref().is_some_and(|change| {
                            change.binding == &row.declaration.binding
                                && change.has_secret_args.is_some()
                        });
                        record.has_secret_args |= before.secret_revision != after.secret_revision
                            || (!replaced
                                && before
                                    .bindings
                                    .get(&key)
                                    .is_some_and(|record| record.has_secret_args));
                    }
                    (key, row)
                })
                .collect();
        let connectors: Vec<_> = reading
            .account_servers
            .iter()
            .filter(|entry| {
                entry.declarations.is_none()
                    && !reading
                        .failed_accounts
                        .iter()
                        .any(|failed| failed.provider_account_id == entry.provider_account_id)
            })
            .map(|entry| entry.provider_account_id.clone())
            .collect();
        let unread = McpUnreadConfig {
            stamp: stored.is_some().then_some(stamp),
            roots: reading.failed_roots,
            accounts: reading.failed_accounts,
            connectors,
            config_files: reading.refused_config_files,
        };
        if stored.is_some() {
            let listed = rows
                .iter()
                .map(|(key, row)| {
                    let owner = row.declaration.managed_account().map(|(owner, _)| owner);
                    ((key, owner), &row.declaration)
                })
                .collect::<HashMap<_, _>>();
            // A later read without a probe can confirm this same declaration.
            // Only the newest declaration set can prove that a source is gone.
            self.sources.tracker.record_probes(
                provider,
                stamp,
                probes.into_iter().filter(|probe| {
                    listed
                        .get(&(
                            &McpBindingKey::of(&probe.binding),
                            probe.managed_account.as_ref(),
                        ))
                        .and_then(|row| attribution.probe_since(row))
                        .is_some_and(|since| stamp >= since)
                }),
                || attribution.is_current_read(provider, stamp),
                |key, account, observed| {
                    if let Some(row) = listed.get(&(key, account)) {
                        attribution
                            .probe_since(row)
                            .is_some_and(|since| observed >= since)
                    } else {
                        key.binding_ref()
                            .is_some_and(|binding| unread.may_declare(&binding))
                            && account.is_none_or(|owner| {
                                context.accounts.iter().any(|home| {
                                    home.provider == provider.as_str()
                                        && home.account_id == owner.as_str()
                                })
                            })
                    }
                },
            );
        }
        if is_refresh {
            driver.reread_live_mcp_statuses().await;
        }
        Ok((rows, unread, reading.server_policy.provider_policies))
    }
}
