//! Reconnect only the selected live legs. Check every leg's current scope and policy before
//! opening the first connection, including when one press spans projects or provider accounts.

use std::sync::Arc;

use sidekicks_contracts::mcp::server::inventory::{McpOverrideOrigin, McpServerLegStatus};
use sidekicks_contracts::mcp::server::requests::{
    McpServerReconnectRequest, McpServerReconnectResponse,
};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerStatus};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::mcp_server::read::{McpLegRequest, McpLiveLeg, McpPluginLaunch};
use sidekicks_provider::port::tool_server_route::FrontedConnection;
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_workspace::working_folder::{WorkingFolderReadError, read_working_folder};

use super::{McpBindingRead, McpInventoryService, collect_plugin_checks};
use crate::binding::resolver::placed_root_path;
use crate::binding::store::McpBindingKey;
use crate::binding::{binding_fields, declared_root};
use crate::client::McpClient;
use crate::errors::McpRefusal;

#[derive(PartialEq)]
struct SessionRoots {
    project: Option<PlacedPath>,
    working: Option<PlacedPath>,
}

#[derive(PartialEq)]
struct LegScope {
    roots: SessionRoots,
    account: ProviderAccountId,
    disabled: bool,
    live: Option<McpLiveLeg>,
}

impl McpInventoryService {
    /// Reopens each matching leg through its current owner. Refuses an unlisted server,
    /// a retired connection, or a policy that rules out any requested leg.
    pub async fn reconnect(
        &self,
        client: &Arc<McpClient>,
        request: &McpServerReconnectRequest,
    ) -> Result<McpServerReconnectResponse, HandlerError> {
        let binding = request.binding();
        let (session_id, binding_id) =
            binding_fields!(McpServerReconnectRequest, request, session_id, binding_id);
        let driver = self
            .sources
            .providers
            .lookup(binding.provider())
            .map_err(|_| {
                HandlerError::Refused(
                    McpRefusal::ServerNotFound {
                        binding: Box::new(binding.clone()),
                    }
                    .into(),
                )
            })?;
        let key = McpBindingKey::of(&binding);
        let targets: Vec<_> = self
            .sources
            .tracker
            .reading(&key)
            .legs
            .into_iter()
            .filter(|leg| {
                session_id.is_none_or(|session| leg.session_id == session)
                    && binding_id.as_ref().is_none_or(|id| leg.binding_id == *id)
            })
            .collect();
        if targets.is_empty() {
            if let Some(session) = session_id {
                self.session_roots(*session).await?;
            }
            return Err(not_running(&binding));
        }
        let selected = matches!(&binding, McpServerBindingRef::Plugin { .. })
            && driver.session_mcp_servers().is_some();
        let fronts = targets
            .iter()
            .map(|leg| {
                client
                    .registered_front(leg.session_id, &leg.binding_id, &binding)
                    .map_err(|_| not_running(&binding))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut context = self.read_context().await?;
        let mut scopes = Vec::new();
        let mut checks = Vec::new();
        for leg in &targets {
            let scope = self.leg_scope(leg, &binding, driver.as_ref()).await?;
            if scope.live.is_some()
                && let Some(working) = &scope.roots.working
            {
                if scope
                    .roots
                    .project
                    .as_ref()
                    .is_some_and(|root| root.place != working.place)
                {
                    return Err(not_running(&binding));
                }
                context.include(working);
            }
            if selected {
                collect_plugin_checks(
                    &mut checks,
                    &binding,
                    None,
                    scope.roots.project.as_ref(),
                    scope.roots.working.as_ref(),
                    false,
                );
            }
            scopes.push(scope);
        }
        let result = self
            .resolve_binding(&binding, driver.as_ref(), context, true, &checks)
            .await;
        for ((leg, scope), front) in targets.iter().zip(&scopes).zip(&fronts) {
            if &self.leg_scope(leg, &binding, driver.as_ref()).await? != scope
                || front
                    .as_ref()
                    .is_some_and(|server| !server.is_registered(&leg.binding_id))
            {
                return Err(not_running(&binding));
            }
        }
        let read = result?;
        if !self
            .sources
            .attribution
            .is_current_read(binding.provider(), read.stamp)
        {
            return Err(not_running(&binding));
        }
        // Check all current selections before changing the first connection. An unavailable
        // catalog must not permanently retire a server whose grant may still be valid.
        let mut prepared = Vec::new();
        for ((leg, scope), front) in targets.iter().zip(&scopes).zip(&fronts) {
            let selection = self
                .check_leg(scope, &read, driver.as_ref())
                .map_err(|reason| HandlerError::Refused(reason.into()))?;
            let replace = match front {
                Some(server) => !server
                    .matches_revision()
                    .await
                    .map_err(|_| {
                        HandlerError::Refused(
                            McpRefusal::ServerConfigUnreadable {
                                binding: Box::new(binding.clone()),
                            }
                            .into(),
                        )
                    })?
                    .ok_or_else(|| not_running(&binding))?,
                None => false,
            };
            if &self.leg_scope(leg, &binding, driver.as_ref()).await? != scope
                || front
                    .as_ref()
                    .is_some_and(|server| !server.is_registered(&leg.binding_id))
            {
                return Err(not_running(&binding));
            }
            prepared.push((selection, replace));
        }

        let single = targets.len() == 1;
        let mut legs = Vec::with_capacity(targets.len());
        for (((mut target, scope), front), (selection, replace)) in
            targets.into_iter().zip(scopes).zip(fronts).zip(prepared)
        {
            let current = self.leg_scope(&target, &binding, driver.as_ref()).await;
            let held = current.as_ref().ok() == Some(&scope)
                && self
                    .sources
                    .attribution
                    .is_current_read(binding.provider(), read.stamp)
                && front
                    .as_ref()
                    .is_none_or(|server| server.is_registered(&target.binding_id));
            let failed = if !held {
                if legs.is_empty() {
                    return Err(not_running(&binding));
                }
                true
            } else if let Some(server) = front.as_ref().filter(|_| !replace) {
                server.reconnect(&target.binding_id).await.is_err()
            } else {
                if let Some(server) = front {
                    server.retire();
                }
                let leg = McpLegRequest {
                    session: target.session_id,
                    registration: target.binding_id.clone(),
                    binding: binding.clone(),
                    selection,
                };
                match driver.reconnect_mcp_server(leg, scope.live).await {
                    Ok(()) => false,
                    Err(error) if single => return Err(error.into()),
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "a provider could not reconnect one server leg"
                        );
                        true
                    }
                }
            };
            let current = self
                .sources
                .tracker
                .reading(&key)
                .legs
                .into_iter()
                .find(|leg| {
                    leg.binding_id == target.binding_id && leg.session_id == target.session_id
                });
            if let Some(current) = current
                && (!failed
                    || matches!(
                        current.status,
                        McpServerStatus::Failed | McpServerStatus::NeedsAuth
                    ))
            {
                legs.push(current);
            } else {
                target.status = McpServerStatus::Failed;
                target.failed_reason = None;
                target.observed_at = Some(WireInstant::now());
                legs.push(target);
            }
        }
        Ok(McpServerReconnectResponse { legs })
    }

    async fn session_roots(&self, session: SessionId) -> Result<SessionRoots, HandlerError> {
        let folder = self
            .sources
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, DatabaseReadError>(read_working_folder(connection, &session))
            })
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
            .map_err(|error| match error {
                WorkingFolderReadError::Refused(reason) => HandlerError::Refused(reason),
                WorkingFolderReadError::Database(source) => {
                    HandlerError::Internal(Box::new(source))
                }
            })?;
        let placed = |path: &std::path::Path| {
            placed_root_path(path, folder.place.as_ref())
                .map_err(|error| HandlerError::Internal(Box::new(error)))
        };
        let project = if folder.shape == SessionShape::Project {
            folder
                .repository
                .as_ref()
                .map(|repo| placed(&repo.repository_root))
                .transpose()?
        } else {
            None
        };
        let working = folder.working_folder.as_deref().map(placed).transpose()?;
        Ok(SessionRoots { project, working })
    }

    async fn leg_scope(
        &self,
        leg: &McpServerLegStatus,
        binding: &McpServerBindingRef,
        driver: &dyn ProviderDriver,
    ) -> Result<LegScope, HandlerError> {
        let mut roots = self.session_roots(leg.session_id).await?;
        if driver.session_mcp_servers().is_some() {
            let live = driver
                .mcp_live_leg(McpLegRequest {
                    session: leg.session_id,
                    registration: leg.binding_id.clone(),
                    binding: binding.clone(),
                    selection: None,
                })
                .ok_or_else(|| not_running(binding))?;
            if live.project != roots.project {
                return Err(not_running(binding));
            }
            roots.working = Some(live.folder.clone());
            return Ok(LegScope {
                roots,
                account: live.account.clone(),
                disabled: !live.enabled,
                live: Some(live),
            });
        }
        let binding_id = leg.binding_id.clone();
        let runtime = self
            .sources
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, DatabaseReadError>(read_binding(connection, &binding_id))
            })
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
            .ok_or_else(|| not_running(binding))?;
        if runtime.provider_name != *binding.provider() {
            return Err(not_running(binding));
        }
        let disabled = runtime
            .spawn_config
            .tool_servers
            .as_ref()
            .is_some_and(|servers| {
                servers
                    .iter()
                    .any(|server| server.binding == *binding && !server.is_enabled)
            });
        Ok(LegScope {
            roots,
            account: runtime.spawn_config.provider_account_id,
            disabled,
            live: None,
        })
    }

    fn check_leg(
        &self,
        scope: &LegScope,
        read: &McpBindingRead,
        driver: &dyn ProviderDriver,
    ) -> Result<Option<McpPluginLaunch>, McpRefusal> {
        let row = &read.row;
        let declaration = &row.declaration;
        let binding = &declaration.binding;
        let account = &scope.account;
        let root = scope.roots.project.as_ref();
        let selected = self.selected_server(read, driver, root, Some(account), false)?;
        let working = scope
            .roots
            .working
            .as_ref()
            .filter(|_| selected.is_some())
            .or(root);
        let current = if let Some((principal, path)) = selected.as_ref().zip(working)
            && working != root
        {
            self.checkout_selection(read, driver, principal, path, Some(account), false)?
        } else {
            None
        };
        let plugin = selected.as_ref().and_then(|server| server.plugin.as_ref());
        let active = current
            .as_ref()
            .or(selected.as_ref())
            .and_then(|server| server.plugin.as_ref());
        let stored = row
            .stored
            .as_ref()
            .ok_or(McpRefusal::BindingStoreUnavailable {
                cause: None,
                source: None,
            })?;
        let applies = |origin: &McpOverrideOrigin| match origin {
            McpOverrideOrigin::Placed(path) => Some(path) == root || Some(path) == working,
            McpOverrideOrigin::ManagedLayer(layer) => layer
                .provider_account_id
                .as_ref()
                .is_none_or(|id| id == account),
        };
        if scope.disabled
            || row.own_switch() != Some(true)
            || declaration.disabled_in.iter().any(applies)
            || declared_root(binding).is_some_and(|project| Some(&project) != root)
            || matches!(
                binding,
                McpServerBindingRef::Connector { scope_ref, .. } if scope_ref != account
            )
            || declaration.plugin_verdict.is_some()
            || (selected.is_none() && declaration.superseded_in.iter().any(applies))
            || read
                .context
                .attached_projects
                .iter()
                .any(|(id, path)| Some(path) == root && stored.switched_off_in.contains(id))
        {
            return Err(McpRefusal::ServerNotRunning {
                binding: Box::new(binding.clone()),
            });
        }
        if let (Some(root), Some(folder)) = (
            selected
                .as_ref()
                .and_then(|server| server.declared.as_ref()),
            current.as_ref().and_then(|server| server.declared.as_ref()),
        ) && !root.tool_defaults.permits_selection(&folder.tool_defaults)
        {
            return Err(McpRefusal::ServerNotRunning {
                binding: Box::new(binding.clone()),
            });
        }
        if let (Some(root), Some(active)) = (plugin, active)
            && (root.receipt != active.receipt
                || !root.tool_defaults.permits_selection(&active.tool_defaults))
        {
            return Err(McpRefusal::ServerNotRunning {
                binding: Box::new(binding.clone()),
            });
        }
        Ok(active.cloned())
    }
}

fn not_running(binding: &McpServerBindingRef) -> HandlerError {
    HandlerError::Refused(
        McpRefusal::ServerNotRunning {
            binding: Box::new(binding.clone()),
        }
        .into(),
    )
}
