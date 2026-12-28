//! The switch of a binding: in the provider's own config where the provider keeps it, settled as
//! every write to that config is; for a project, where the provider keeps a project's switch of
//! the person's own servers, through the provider's own switch, read back; else in the daemon's
//! store, committed with its receipt and no provider call, its config-changed notice sent once the
//! commit lands.

use std::error::Error;

use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::inventory::{
    McpAnsweredInventoryEntry, McpOverrideOrigin, McpServerInventoryEntry,
};
use sidekicks_contracts::mcp::server::requests::{
    McpLiveApplicationOutcome, McpServerEnabledUpdateRequest, McpServerMutationResponse,
};
use sidekicks_contracts::mcp::server::{McpApplicationGrade, McpServerBindingRef};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::project_servers::ProjectMcpServers;
use sidekicks_provider::driver::mcp_server::write::McpServerWrite;

use super::{
    McpMutationParts, McpMutationService, McpMutationStart, McpOperation, McpReceiptOperation,
    ROW_UNREAD_BEFORE_WRITE_WORDS, before_digest, bindings_of, observe_before, response_of,
    response_value,
};
use crate::binding::store::{
    McpBindingKey, PROJECT_SWITCH_SCOPES, enabled_override_statement, project_switch_statements,
};
use crate::binding::{declared_root, root_folder};
use crate::errors::McpRefusal;
use crate::mutation::preflight::{McpMutationCheck, check_mutation};
use crate::mutation::receipts::{McpIntentReceipt, McpReceiptKey};
use crate::mutation::reconciler::McpIntentSettlement;
use crate::mutation::saved_answer::McpSavedAnswer;
use crate::mutation::settle::{commit_refusal, saved_value, store_unavailable};

/// Where a switch the daemon keeps lives: its own switch over the binding, or its switch of a
/// provider's own server in one project.
enum McpDaemonSwitch {
    /// The daemon's switch over the binding.
    Binding,
    /// The daemon's switch of a connector or an organization's server in the project `project_id`,
    /// whose root the request named.
    Project {
        /// The project's root, as the request named it.
        root: PlacedPath,
        /// The project, which the switch is kept under so it follows the project's folder.
        project_id: ProjectId,
    },
}

impl McpMutationService {
    /// Switches `request`'s binding on or off: in the provider's config where it keeps the switch;
    /// for a project, the root the request names or the one the binding is declared at, through
    /// the provider's own switch where it keeps a project's switch of the person's servers; else
    /// in the daemon's own store with no provider call, where such a provider's switch for runs
    /// also reaches its live sessions. Refuses as [`Self::delete`] does, with the
    /// provider's refusal where its project switch did not land, and with
    /// [`McpRefusal::ProjectNotFound`] where a per-project switch names a root no attached project
    /// is at.
    pub async fn set_enabled(
        &self,
        request: McpServerEnabledUpdateRequest,
    ) -> Result<McpServerMutationResponse, DomainError> {
        let binding = request.binding();
        let (idempotency_key, wanted, project_root) = switch_parts(&request);
        let operation = McpOperation::SetEnabled;
        let (receipt_key, request_digest, _hold) = match self
            .start(
                McpReceiptOperation::Mutation(operation),
                idempotency_key,
                &request,
                &binding,
            )
            .await?
        {
            McpMutationStart::Answered(answer) => return response_of(answer),
            McpMutationStart::Fresh {
                receipt_key,
                request_digest,
                hold,
            } => (receipt_key, request_digest, hold),
        };
        let _binding_hold = self
            .parts
            .binding_locks
            .acquire(McpBindingKey::of(&binding))
            .await;
        let read = self.parts.read_declarations(&binding).await?;
        let check = McpMutationCheck::SetEnabled { binding: &binding };
        check_mutation(
            &check,
            self.parts.descriptor(&binding),
            &bindings_of(&read.declarations),
            &read.unread,
        )?;
        let key = McpBindingKey::of(&binding);
        let mut intent = McpIntentReceipt {
            idempotency_key: idempotency_key.clone(),
            operation: operation.method().to_owned(),
            binding: key,
            request_digest,
            selection_digest: None,
            before_digest: None,
            after_digest: None,
            wanted_enabled: Some(wanted),
            project_root: None,
            tool_change: None,
            has_secret_args: None,
        };
        let driver = self.parts.driver(&binding)?;
        if let Some(project_servers) = driver.project_mcp_servers()
            && let Some(root) = project_root.clone().or_else(|| declared_root(&binding))
        {
            // Only an attached project's root is switched, as the daemon's own switch requires.
            self.parts.attached_project_at(&binding, &root).await?;
            intent.project_root = Some(root.clone());
            let answer = self
                .parts
                .commit_provider_project_switch(
                    intent,
                    &receipt_key,
                    &binding,
                    wanted,
                    &root,
                    &*project_servers,
                )
                .await?;
            return response_of(answer);
        }
        let daemon_switch = match project_root {
            Some(root) => Some(McpDaemonSwitch::Project {
                project_id: self.parts.attached_project_at(&binding, &root).await?,
                root,
            }),
            None => read
                .declarations
                .iter()
                .any(|declaration| {
                    declaration.binding == binding && declaration.is_switch_kept_by_daemon
                })
                .then_some(McpDaemonSwitch::Binding),
        };
        if let Some(daemon_switch) = daemon_switch {
            let is_for_runs = matches!(daemon_switch, McpDaemonSwitch::Binding);
            let mut answer = self
                .parts
                .commit_daemon_switch(&intent, &binding, wanted, daemon_switch)
                .await?;
            // Keep the durable grade if even one affected session needs a new process.
            if is_for_runs && let Some(project_servers) = driver.project_mcp_servers() {
                let results = project_servers.switch_for_runs(binding, wanted).await;
                if !results.is_empty() {
                    if results
                        .iter()
                        .all(|leg| leg.outcome == McpLiveApplicationOutcome::Applied)
                    {
                        answer.applied = McpApplicationGrade::LiveReconcile;
                    }
                    answer.live_results = Some(results);
                    self.parts
                        .record_live_answer(&intent, response_value(&answer))
                        .await;
                }
            }
            return Ok(answer);
        }
        let before = observe_before(driver, &binding).await?;
        intent.before_digest = before_digest(
            &receipt_key,
            idempotency_key,
            &intent.binding,
            &before,
            &binding,
        )?;
        let write = McpServerWrite::SetEnabled {
            binding,
            is_enabled: wanted,
        };
        let answer = self
            .parts
            .write_and_settle(operation, driver, intent, &receipt_key, write, before)
            .await?;
        response_of(answer)
    }
}

impl McpMutationParts {
    /// Whether the daemon keeps the switch `intent` changes: a provider's own server switched per
    /// project where its provider keeps no project's switch itself, or a binding its declaration
    /// says so of; `None` where the provider is not registered or the declarations cannot be
    /// read. A binding no longer declared reads as not, so the observe tells it is gone.
    pub(super) async fn is_switch_kept_by_daemon(&self, intent: &McpIntentReceipt) -> Option<bool> {
        // A provider that keeps a project's switch itself took it, never the daemon.
        if PROJECT_SWITCH_SCOPES.contains(&intent.binding.scope) {
            return self
                .driver_of_intent(intent)
                .map(|driver| driver.project_mcp_servers().is_none());
        }
        match self
            .inventory
            .read_declarations(&intent.binding.provider, None)
            .await
        {
            Ok(read) => Some(read.declarations.iter().any(|declaration| {
                declaration.is_switch_kept_by_daemon
                    && McpBindingKey::of(&declaration.binding) == intent.binding
            })),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    provider = intent.binding.provider.as_str(),
                    "the provider's MCP servers could not be read to settle a switch"
                );
                None
            }
        }
    }

    // The attached project at `root`, which a per-project switch of `binding` is kept under;
    // refused as not found where no attached project is at it, and as the store's where the
    // projects cannot be read.
    async fn attached_project_at(
        &self,
        binding: &McpServerBindingRef,
        root: &PlacedPath,
    ) -> Result<ProjectId, McpRefusal> {
        self.inventory
            .attached_project_at(root)
            .await
            .map_err(|error| McpRefusal::BindingStoreUnavailable {
                cause: None,
                source: Some(Box::new(error)),
            })?
            .ok_or_else(|| McpRefusal::ProjectNotFound {
                binding: Box::new(binding.clone()),
            })
    }

    // The switch belongs to the project's profile, which can differ from the
    // file declaring the server. Record that selection before any provider write.
    async fn commit_provider_project_switch(
        &self,
        mut intent: McpIntentReceipt,
        key: &McpReceiptKey,
        binding: &McpServerBindingRef,
        wanted: bool,
        root: &PlacedPath,
        project_servers: &dyn ProjectMcpServers,
    ) -> Result<Value, DomainError> {
        let folder = root_folder(root);
        let before = project_servers
            .observe_config_switch(binding.clone(), folder.clone())
            .await
            .map_err(|error| project_switch_refusal(binding, error))?;
        let selection = before
            .selection
            .ok_or_else(|| McpRefusal::ServerConfigUnreadable {
                binding: Box::new(binding.clone()),
            })?;
        intent.selection_digest = Some(intent.digest_selection(&selection));
        self.receipts
            .begin(&intent)
            .await
            .map_err(store_unavailable)?;
        let operation = McpOperation::SetEnabled;
        let settlement = match project_servers
            .switch_in_config(binding.clone(), folder, selection, wanted)
            .await
        {
            // The provider already read the switch back on this selection.
            Ok(()) => McpIntentSettlement::Landed,
            Err(DriverError::Refused(refusal)) => {
                return commit_refusal(&self.receipts, &intent.idempotency_key, *refusal).await;
            }
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    provider = binding.provider().as_str(),
                    "the project switch was not confirmed, so its receipt needs a config read"
                );
                self.settlement(operation, &intent, key).await.0
            }
        };
        self.commit_settlement(operation, &intent, settlement, None)
            .await
    }

    // Begins and commits `intent`, a switch the daemon keeps, with its switch rows and the row
    // read before the commit with the switch set as the same write sets it, then sends the
    // binding's config-changed notice.
    async fn commit_daemon_switch(
        &self,
        intent: &McpIntentReceipt,
        binding: &McpServerBindingRef,
        wanted: bool,
        daemon_switch: McpDaemonSwitch,
    ) -> Result<McpServerMutationResponse, DomainError> {
        let mut server = self
            .read_row(binding, None, ROW_UNREAD_BEFORE_WRITE_WORDS)
            .await?;
        let rows = match &daemon_switch {
            McpDaemonSwitch::Binding => {
                set_binding_switch(&mut server, wanted);
                vec![enabled_override_statement(&intent.binding, wanted)]
            }
            McpDaemonSwitch::Project { root, project_id } => {
                set_project_switch(&mut server, root, wanted);
                project_switch_statements(&intent.binding, *project_id, wanted)
            }
        };
        let response = McpServerMutationResponse {
            server,
            applied: McpApplicationGrade::NextRun,
            live_results: None,
            reload_failure: None,
        };
        self.receipts
            .begin(intent)
            .await
            .map_err(store_unavailable)?;
        let saved = saved_value(&McpSavedAnswer::Served {
            response: response_value(&response),
        });
        self.receipts
            .commit(&intent.idempotency_key, &saved, rows)
            .await
            .map_err(store_unavailable)?;
        self.board.send_config_changed(binding);
        Ok(response)
    }
}

// The answer to a provider's project switch of `binding` that failed: the provider's own
// refusal, which carries its words where it gave any; else `provider.unavailable` with no cause,
// since none of the daemon's words stand in for the provider's, the failure logged.
fn project_switch_refusal(binding: &McpServerBindingRef, error: DriverError) -> DomainError {
    if let DriverError::Refused(refusal) = error {
        return *refusal;
    }
    let provider = binding.provider();
    tracing::warn!(
        error = &error as &(dyn Error + 'static),
        provider = provider.as_str(),
        "a provider's project switch of an MCP server could not be carried out"
    );
    DomainError::new(
        "the provider did not switch the tool server",
        RefusalCode::ProviderUnavailable,
    )
    .with_detail(json!({ "providerId": provider.as_str() }))
}

// A switch request's key, wanted state and, for a provider's own server, the project it applies
// in.
fn switch_parts(
    request: &McpServerEnabledUpdateRequest,
) -> (&ClientUuid, bool, Option<PlacedPath>) {
    match request {
        McpServerEnabledUpdateRequest::User {
            client_idempotency_key,
            enabled,
            ..
        }
        | McpServerEnabledUpdateRequest::Project {
            client_idempotency_key,
            enabled,
            ..
        }
        | McpServerEnabledUpdateRequest::Local {
            client_idempotency_key,
            enabled,
            ..
        }
        | McpServerEnabledUpdateRequest::Plugin {
            client_idempotency_key,
            enabled,
            ..
        } => (client_idempotency_key, *enabled, None),
        McpServerEnabledUpdateRequest::Connector {
            client_idempotency_key,
            enabled,
            project_root,
            place,
            ..
        }
        | McpServerEnabledUpdateRequest::Managed {
            client_idempotency_key,
            enabled,
            project_root,
            place,
            ..
        } => (
            client_idempotency_key,
            *enabled,
            Some(PlacedPath {
                path: project_root.clone(),
                place: place.clone(),
            }),
        ),
    }
}

// Sets the daemon's switch over the binding on `server`, a row the store answered for.
fn set_binding_switch(server: &mut McpServerInventoryEntry, wanted: bool) {
    match server {
        McpServerInventoryEntry::Answered(
            McpAnsweredInventoryEntry::User { enabled, .. }
            | McpAnsweredInventoryEntry::Project { enabled, .. }
            | McpAnsweredInventoryEntry::Local { enabled, .. }
            | McpAnsweredInventoryEntry::Plugin { enabled, .. }
            | McpAnsweredInventoryEntry::Connector { enabled, .. }
            | McpAnsweredInventoryEntry::Managed { enabled, .. },
        ) => *enabled = wanted,
        // A row read while the store did not answer leaves a switch the store keeps out.
        McpServerInventoryEntry::StoreUnavailable(_) => {}
    }
}

// Sets the daemon's switch of a provider's own server in `project_root` on `server`, where the
// row lists the projects it is switched off in.
fn set_project_switch(
    server: &mut McpServerInventoryEntry,
    project_root: &PlacedPath,
    wanted: bool,
) {
    let McpServerInventoryEntry::Answered(
        McpAnsweredInventoryEntry::Connector { disabled_in, .. }
        | McpAnsweredInventoryEntry::Managed { disabled_in, .. },
    ) = server
    else {
        // Only a provider's own server is switched per project, and a row read while the store
        // did not answer lists none of its projects.
        return;
    };
    let project = McpOverrideOrigin::Placed(project_root.clone());
    let mut places = disabled_in
        .take()
        .map_or_default(|places| places.as_slice().to_vec());
    places.retain(|place| *place != project);
    if !wanted {
        places.push(project);
    }
    *disabled_in = UniqueList::new(places);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::future::ready;
    use serde_json::json;
    use sidekicks_contracts::free_form_string::FilesystemPath;
    use sidekicks_contracts::mcp::server::config::McpServerConfigView;
    use sidekicks_contracts::mcp::server::inventory::{
        McpAnsweredInventoryEntry, McpOverrideOrigin, McpServerInventoryEntry,
    };
    use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef};
    use sidekicks_contracts::place::PlacedPath;
    use sidekicks_contracts::repo::mount::RepoMountState;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::mcp_server::read::{
        McpServerDeclaration, McpServerPolicy, McpServerToolDefaults, ProviderMcpServersReading,
    };
    use sidekicks_provider::driver::test_registry::first_provider;
    use sidekicks_workspace::test_rows::{PARENT_ROWS_AT, project_and_mount_rows};

    use super::super::tests::Fixture;
    use crate::mutation::receipts::tests::idempotency_key;

    /// A connector switched off for a project is still off for it once the project's folder
    /// moves: the switch is kept under the project, so the list names the folder it is at now.
    /// Killed by a switch kept under the folder's path, which the move leaves behind.
    #[tokio::test]
    async fn a_server_switched_off_for_a_project_stays_off_after_its_folder_moves() {
        let provider = first_provider();
        let connector = json!({
            "scope": "connector",
            "provider": provider.as_str(),
            "scopeRef": "account-1",
            "serverName": "slack",
        });
        let binding: McpServerBindingRef =
            serde_json::from_value(connector.clone()).expect("a connector binding");
        let mut driver = MockProviderDriver::new();
        driver.expect_project_mcp_servers().returning(|| None);
        let declared = binding.clone();
        driver.expect_read_mcp_servers().returning(move |_request| {
            Box::pin(ready(Ok(ProviderMcpServersReading {
                declarations: vec![McpServerDeclaration {
                    binding: declared.clone(),
                    config: McpServerConfigView::Http {
                        url: "https://mcp.example.com/slack".to_owned(),
                        url_query_param_names: None,
                        header_names: None,
                        bearer_token_env_var: None,
                        env_http_headers: None,
                        oauth_scopes: None,
                        oauth_resource: None,
                        enabled: None,
                        required: None,
                        startup_timeout_sec: None,
                        tool_timeout_sec: None,
                    },
                    superseded_in: Vec::new(),
                    kept_out_by: Vec::new(),
                    account_sign_in: None,
                    unreported_text: None,
                    display_name: None,
                    plugin_label: None,
                    description: None,
                    disabled_in: Vec::new(),
                    is_read_only: true,
                    sign_in_settings: None,
                    is_switch_kept_by_daemon: false,
                    tool_defaults: McpServerToolDefaults::with_approval_mode(McpApprovalMode::Auto),
                    organization_managed: None,
                    plugin_verdict: None,
                }],
                roots: Vec::new(),
                session_configs: Vec::new(),
                is_machine_managed: false,
                server_policy: McpServerPolicy::default(),
                account_servers: Vec::new(),
                probe_readings: Vec::new(),
                failed_roots: Vec::new(),
                failed_accounts: Vec::new(),
                refused_config_files: Vec::new(),
            })))
        });
        let fixture = Fixture::new(vec![Arc::new(driver)], None).await;
        let project = mint_uuid_v7().to_string();
        for row in project_and_mount_rows(&project, None) {
            fixture.run(&row);
        }
        let mut switch_off = connector;
        switch_off["clientIdempotencyKey"] = json!(idempotency_key().as_str());
        switch_off["enabled"] = json!(false);
        switch_off["projectRoot"] = json!("/repos/app");

        fixture
            .service
            .set_enabled(serde_json::from_value(switch_off).expect("a switch request"))
            .await
            .expect("the switch is kept");
        // The move: the project's mount at the old folder ends and one at the new folder takes it.
        let detached = <&'static str>::from(RepoMountState::Detached);
        let moved = mint_uuid_v7();
        fixture.run(&format!(
            "UPDATE repo_mounts SET state = '{detached}' WHERE id = '{project}';
             INSERT INTO repo_mounts (id, machine_id, local_path, canonical_root, project_id,
               lineage_id, attached_at, updated_at)
             VALUES ('{moved}', 'machine', '/repos/moved', '/repos/moved', '{project}',
               '{project}', '{PARENT_ROWS_AT}', '{PARENT_ROWS_AT}')"
        ));
        let server = fixture
            .service
            .parts
            .inventory
            .read(&binding)
            .await
            .expect("the connector is listed");

        let McpServerInventoryEntry::Answered(McpAnsweredInventoryEntry::Connector {
            disabled_in,
            ..
        }) = server
        else {
            panic!("the connector's answered entry: {server:?}");
        };
        let moved_root = PlacedPath {
            path: FilesystemPath::new("/repos/moved".to_owned()).expect("a path"),
            place: None,
        };
        assert_eq!(
            disabled_in.map(|places| places.as_slice().to_vec()),
            Some(vec![McpOverrideOrigin::Placed(moved_root)])
        );
    }
}
