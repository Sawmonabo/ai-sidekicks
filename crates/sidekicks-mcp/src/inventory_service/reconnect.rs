//! Reconnect only the selected live legs. Check every leg's current scope and policy before
//! opening the first connection, including when one press spans projects or provider accounts.

use std::sync::Arc;

use sidekicks_contracts::mcp::server::inventory::{McpOverrideOrigin, McpServerLegStatus};
use sidekicks_contracts::mcp::server::requests::{
    McpServerReconnectRequest, McpServerReconnectResponse,
};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerStatus};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_workspace::working_folder::{WorkingFolderReadError, read_working_folder};

use super::McpInventoryService;
use crate::binding::resolver::{McpBindingRow, placed_root_path};
use crate::binding::store::McpBindingKey;
use crate::binding::{binding_fields, check_policy, declared_root};
use crate::client::McpClient;
use crate::errors::McpRefusal;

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
        let row = self
            .resolve_binding(&binding, driver.as_ref(), true)
            .await?;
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
                self.session_root(*session).await?;
            }
            return Err(not_running(&binding));
        }
        for leg in &targets {
            self.check_leg(leg, &row).await?;
        }

        let single = targets.len() == 1;
        let mut legs = Vec::with_capacity(targets.len());
        for mut target in targets {
            let failed = match client
                .reconnect(target.session_id, &target.binding_id, &binding)
                .await
            {
                Some(Ok(())) => false,
                Some(Err(_)) => true,
                None => match driver
                    .reconnect_mcp_server(
                        target.session_id,
                        target.binding_id.clone(),
                        binding.clone(),
                    )
                    .await
                {
                    Ok(()) => false,
                    Err(error) if single => return Err(error.into()),
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "a provider could not reconnect one server leg"
                        );
                        true
                    }
                },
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
                && (!failed || current.status == McpServerStatus::Failed)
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

    async fn session_root(&self, session: SessionId) -> Result<Option<PlacedPath>, HandlerError> {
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
        if folder.shape != SessionShape::Project {
            return Ok(None);
        }
        folder
            .repository
            .map(|repository| placed_root_path(&repository.repository_root, folder.place.as_ref()))
            .transpose()
            .map_err(|error| HandlerError::Internal(Box::new(error)))
    }

    async fn check_leg(
        &self,
        leg: &McpServerLegStatus,
        row: &McpBindingRow,
    ) -> Result<(), HandlerError> {
        let declaration = &row.declaration;
        let binding = &declaration.binding;
        let root = self.session_root(leg.session_id).await?;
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
        let account = &runtime.spawn_config.provider_account_id;
        check_policy(
            binding,
            &declaration.kept_out_by,
            root.as_ref(),
            Some(account),
        )
        .map_err(|reason| HandlerError::Refused(reason.into()))?;
        let stored = row.stored.as_ref().ok_or_else(|| {
            HandlerError::Refused(
                McpRefusal::BindingStoreUnavailable {
                    cause: None,
                    source: None,
                }
                .into(),
            )
        })?;
        let disabled = declaration.disabled_in.iter().any(|origin| match origin {
            McpOverrideOrigin::Placed(path) => Some(path) == root.as_ref(),
            McpOverrideOrigin::ManagedLayer(layer) => layer
                .provider_account_id
                .as_ref()
                .is_none_or(|id| id == account),
        });
        if row.own_switch() != Some(true)
            || disabled
            || self
                .sources
                .attribution
                .is_disabled_at(binding, root.as_ref())
            || runtime.provider_name != *binding.provider()
            || declared_root(binding).is_some_and(|project| Some(&project) != root.as_ref())
            || matches!(binding,McpServerBindingRef::Connector{scope_ref,..} if scope_ref!=account)
            || declaration.plugin_verdict.is_some()
            || root.as_ref().is_some_and(|project| {
                declaration
                    .superseded_in
                    .contains(&McpOverrideOrigin::Placed(project.clone()))
            })
            || runtime
                .spawn_config
                .tool_servers
                .as_ref()
                .is_some_and(|servers| {
                    servers
                        .iter()
                        .any(|server| server.binding == *binding && !server.is_enabled)
                })
        {
            return Err(not_running(binding));
        }
        if !stored.switched_off_in.is_empty()
            && let Some(root) = root
            && let Some(project) = self.attached_project_at(&root).await?
            && stored.switched_off_in.contains(&project)
        {
            return Err(not_running(binding));
        }
        Ok(())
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
