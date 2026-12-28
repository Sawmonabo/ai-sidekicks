//! The read each Codex start, resume and fork that carries a tool-server table makes first: one
//! `config/read` of the conversation's folder on the session's own service, whose servers the
//! call's table switches by name, one of no folder, whose approval values for those servers the
//! table sends, and the whole entry of each server the session switches on that the read does not
//! load, read from the person's own Codex folder once per folder those servers are declared in. A
//! call Codex refuses over a server that changed since the read is sent once more on a fresh read
//! that loads other servers.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::mcp_server::write::{McpServerEntry, McpServerObservedEntry};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAMES;
use sidekicks_std::mutex_lock::lock;

use crate::config_read::{CodexConfigLayerSource, malformed_config_reply, read_codex_config};
use crate::hooks::collaboration::CollaborationTools;
use crate::mcp::proxy::RoutingPolicy;
use crate::mcp::sandbox_wrap::compose_codex_sandbox_wrap;
use crate::mcp::session_table::{
    CodexLoadedServers, CodexSessionTableInput, codex_unloaded_bindings,
    compose_codex_session_table,
};
use crate::mcp::{codex_binding_folder, observe_in_codex_layers, read_codex_config_layers};
use crate::permission_level::codex_repository_root;
use crate::service::hook_listing::HookAdmission;
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::service::trust::ThreadHooks;
use crate::session::errors::CodexError;
use crate::thread::settings::CodexThreadSettings;
use crate::thread::settings::tool_servers::{CodexDaemonToolServers, changed_route};
use crate::transport::connection::CodexAppServerConnection;

/// How Codex's refusal of a call whose configuration it could not load begins.
const CODEX_CONFIGURATION_LOAD_FAILURE: &str = "failed to load configuration:";

const DEVELOPER_INSTRUCTIONS: &str = "developer_instructions";

/// Codex's refusal of a server entry holding a member its transport does not take, for each of
/// its two transports.
const CODEX_TRANSPORT_MEMBER_REFUSALS: [&str; 2] = [
    "is not supported for stdio",
    "is not supported for streamable_http",
];

/// Which tool servers and project files the conversation will use.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodexServerRead {
    /// The session switches its own servers on.
    Session,
    /// A copy or a subscription switches all servers off in the session's project.
    Disabled,
    /// Another session's question runs outside project trust, with all servers off.
    UntrustedCopy {
        /// A copy without an override inherits the provider's own home text.
        has_override: bool,
    },
}

/// The servers Codex loads for `worktree`, the conversation's folder, read on `connection`, the
/// session's own service, with the approval values the service's config for no folder, which
/// leaves every project's own file out, sets for them. A copy disabling every server needs
/// the second read only for connector approvals or to preserve the home's developer text
/// when an untrusted question needs an override and the project could mask that text.
pub(crate) async fn read_codex_loaded_servers(
    connection: &CodexAppServerConnection,
    worktree: &Path,
    purpose: CodexServerRead,
) -> Result<CodexLoadedServers, CodexError> {
    let trusts_project = !matches!(purpose, CodexServerRead::UntrustedCopy { .. });
    let mut read = read_codex_config::<Value>(connection, Some(worktree), true).await?;
    let copy_names = (!trusts_project).then(|| {
        let names = CollaborationTools::without_project(&read);
        // The untrusted copy does not admit any project layer into its server table.
        read.layers = None;
        names
    });
    let with_plugins = read.config["features"]["plugins"] != Value::Bool(false);
    let copy_override = matches!(
        purpose,
        CodexServerRead::UntrustedCopy { has_override: true }
    );
    let needs_home_text = copy_override
        && !read.config[DEVELOPER_INSTRUCTIONS].is_null()
        && read
            .origins
            .get(DEVELOPER_INSTRUCTIONS)
            .is_none_or(|origin| origin.name.kind != CodexConfigLayerSource::USER_KIND);
    let instructions = if trusts_project || (copy_override && !needs_home_text) {
        take_developer_instructions(&mut read.config)?
    } else {
        None
    };
    let mut loaded = CodexLoadedServers::of_read(read);
    if let Some(names) = copy_names {
        loaded.collaboration = names;
    }
    loaded.developer_instructions = instructions;
    if purpose != CodexServerRead::Session {
        loaded.disable_apps();
    } else if with_plugins {
        // A remote install can exist without a local plugin key. Leave unconfirmed plugins
        // off for this call while allowing ordinary work on the verified configuration.
        let mut catalog = crate::plugins::InstalledCatalog::new(connection);
        if let Ok(catalog) = catalog.servers(&[worktree]).await {
            loaded.note_plugins(catalog);
        } else {
            tracing::warn!("Codex could not list installed plugins");
        }
    }
    if purpose != CodexServerRead::Session && !loaded.has_connector_approvals() && !needs_home_text
    {
        return Ok(loaded);
    }
    let mut without_project = read_codex_config::<Value>(connection, None, false).await?;
    if !trusts_project {
        loaded.collaboration = CollaborationTools::read(&without_project);
    }
    if needs_home_text {
        loaded.developer_instructions = take_developer_instructions(&mut without_project.config)?;
    }
    Ok(loaded.with_home_approvals(&without_project.config))
}

fn take_developer_instructions(config: &mut Value) -> Result<Option<String>, CodexError> {
    let Some(text) = config.get_mut(DEVELOPER_INSTRUCTIONS) else {
        return Ok(None);
    };
    serde_json::from_value(text.take()).map_err(malformed_config_reply)
}

/// The service, payer and primary connection for one conversation request.
#[derive(Clone, Copy)]
pub(crate) struct CodexCall<'a> {
    /// The session's original home.
    pub(super) service: &'a CodexService,
    /// The selected service's confirmed payer.
    pub(super) account: &'a ProviderAccountId,
    /// Copies retain their primary's admission on a detached connection.
    pub(in crate::session) copy_admission: Option<&'a Arc<HookAdmission>>,
    /// The primary connection on which the conversation was requested.
    pub(in crate::session) connection: &'a CodexAppServerConnection,
}

impl<'a> CodexCall<'a> {
    /// Pin the actual login before the first managed settings read.
    pub(super) fn bind_hooks(self, settings: &mut CodexThreadSettings) -> Result<(), CodexError> {
        settings.hook_admission = Some(match self.copy_admission {
            Some(admission) => {
                admission.verify(self.service)?;
                Arc::clone(admission)
            }
            None => HookAdmission::capture(self.service, self.connection, self.account)?,
        });
        Ok(())
    }

    /// Use the same refresh for the initial launch and replacement forks.
    pub(super) async fn refresh_settings(
        self,
        settings: &mut CodexThreadSettings,
        session_id: sidekicks_contracts::session::id::SessionId,
    ) -> Result<(), CodexError> {
        // Only a connection serving a managed publication can install a pack.
        // A replacement without one cannot inherit the old account's grants.
        settings.skill_pack = if self.connection.files.is_some() {
            self.service
                .load_skill_pack(session_id, self.account, self.connection)
                .await?
        } else {
            Arc::default()
        };
        settings.hook_admission()?.verify(self.service)?;
        self.check()
    }

    /// Capture a confirmed payer before preparing a launch. Reject a stale binding.
    pub(crate) fn new(
        service: &'a CodexService,
        account: &'a ProviderAccountId,
        connection: &'a CodexAppServerConnection,
    ) -> Result<Self, CodexError> {
        let call = Self {
            service,
            account,
            connection,
            copy_admission: None,
        };
        call.check()?;
        Ok(call)
    }

    /// Keep the payer through the transport queue and the provider's reply.
    /// Refuse a previous dial or a different account.
    pub(crate) fn hold(&self) -> Result<CodexTurnLease, CodexError> {
        self.service.hold_payer(self.account, self.connection)
    }

    /// Recheck after waits, before asking the provider to act or admitting its reply.
    pub(crate) fn check(&self) -> Result<(), CodexError> {
        if self
            .service
            .serves_account_on(self.account, self.connection)
        {
            Ok(())
        } else {
            Err(CodexError::Transport {
                detail: "The Codex account or connection changed.".to_owned(),
                cause: None,
            })
        }
    }
}

/// A route can outlive the settings of the conversation that opened it.
#[derive(Clone, Copy)]
pub(in crate::session) enum CallTable<'a> {
    /// A start, cold resume or fork, possibly on an already installed route.
    NewThread { retained: bool },
    /// A loaded conversation keeps the settings its own launch applied.
    Loaded {
        retained: bool,
        previous: Option<&'a crate::mcp::proxy::CodexProxy>,
        retain_search: bool,
    },
    /// A helper or a history read shares the live route without replacing its grants.
    Subscription,
}

/// The `mcp_servers` table one start, resume or fork of `settings`' session carries over
/// `loaded`, the call's own read, with the daemon's entries the spawn opened on `route` and each
/// stdio server in the sandbox of `service`, the session's own, where the session runs sandboxed:
/// the whole entry of each server the session switches on that the read does not load is read
/// through `services` from the person's own Codex folder on one service, at most one started for
/// it, with one `config/read` per folder those servers are read at, and none when the read loads
/// them all.
/// Returns the hooks admitted on this attempt beside its table. Fails if the sandbox,
/// service, configuration or hook identities cannot be prepared.
pub(in crate::session) async fn compose_codex_call_table(
    services: &CodexServiceRegistry,
    call: CodexCall<'_>,
    settings: &CodexThreadSettings,
    opened: Option<&CodexDaemonToolServers>,
    loaded: &mut CodexLoadedServers,
    usage: CallTable<'_>,
) -> Result<(Map<String, Value>, ThreadHooks), CodexError> {
    call.check()?;
    let retained = match usage {
        CallTable::NewThread { retained } | CallTable::Loaded { retained, .. } => retained,
        CallTable::Subscription => true,
    };
    let CodexCall {
        service,
        account,
        connection,
        ..
    } = call;
    let mut effective = settings.clone();
    let grants = if let Some(opened) = opened {
        opened
            .callback_tools
            .proxy
            .session_servers(account, &mut effective.tool_servers)
            .await?
    } else {
        Vec::new()
    };
    let repository_root = codex_repository_root(&settings.profile_folders);
    let place = service
        .dependencies()
        .guest
        .as_ref()
        .map(|guest| &guest.place);
    let provider = crate::DESCRIPTOR.provider_id();
    let mut names = HashSet::new();
    effective.tool_servers.retain_mut(|server| {
        let binding = &server.binding;
        let applies = match binding {
            McpServerBindingRef::Local {
                scope_ref,
                place: declared,
                ..
            }
            | McpServerBindingRef::Project {
                scope_ref,
                place: declared,
                ..
            } => declared.as_ref() == place && Path::new(scope_ref.as_str()) == repository_root,
            McpServerBindingRef::Connector { scope_ref, .. } => scope_ref == account,
            McpServerBindingRef::User { .. }
            | McpServerBindingRef::Plugin { .. }
            | McpServerBindingRef::Managed { .. } => true,
        };
        if !applies
            || binding.provider() != &provider
            || !names.insert(binding.server_name().clone())
        {
            return false;
        }
        let name = binding.server_name().as_str();
        server.is_enabled &= !DAEMON_TOOL_SERVER_NAMES.contains(&name)
            && settings.agent_settings.as_ref().is_none_or(|agent| {
                agent.tool_allowlist.is_none()
                    || (agent.allows_tool(name)
                        && opened
                            .is_some_and(|host| host.callback_tools.proxy.is_server_name(name)))
            });
        true
    });
    let settings = &effective;
    let route = opened.map(CodexDaemonToolServers::route);
    let sandbox_wrap = compose_codex_sandbox_wrap(
        settings,
        service.native_command(),
        service.home().codex_home.clone(),
    )?;
    let worktree = settings.working_directory.as_path();
    let mut unloaded_by_folder: BTreeMap<PathBuf, Vec<&McpServerBindingRef>> = BTreeMap::new();
    let mut isolated = Vec::new();
    for binding in codex_unloaded_bindings(&settings.tool_servers, loaded, repository_root) {
        if matches!(binding, McpServerBindingRef::Local { .. }) {
            if let Some(entry) = services
                .private_mcp_entry(binding)
                .await
                .map_err(CodexError::Driver)?
            {
                isolated.push((binding.clone(), entry));
            }
            continue;
        }
        if let Some(entry) = loaded.isolated(binding) {
            isolated.push((binding.clone(), entry.clone()));
            continue;
        }
        unloaded_by_folder
            .entry(codex_binding_folder(binding, worktree))
            .or_default()
            .push(binding);
    }
    let mut unloaded_entries = if unloaded_by_folder.is_empty() {
        Vec::new()
    } else {
        services
            .read_on_personal_folder(
                service.dependencies().guest.as_ref(),
                PersonalFolderRead::Config,
                |service| async move {
                    let connection = service.connection()?;
                    let mut entries = Vec::new();
                    for (folder, bindings) in unloaded_by_folder {
                        let layers = read_codex_config_layers(&connection, &folder).await?;
                        for binding in bindings {
                            let observed =
                                observe_in_codex_layers(&layers, binding, service.dependencies())
                                    .await?;
                            // Only send a transport declared in this folder.
                            if let McpServerObservedEntry::Present(entry) = observed.entry {
                                entries.push((binding.clone(), entry));
                            }
                        }
                    }
                    Ok::<Vec<(McpServerBindingRef, McpServerEntry)>, CodexError>(entries)
                },
            )
            .await?
    };
    unloaded_entries.extend(isolated);
    let mut servers = compose_codex_session_table(CodexSessionTableInput {
        tool_servers: &settings.tool_servers,
        loaded,
        unloaded_entries: &unloaded_entries,
        route,
        repository_root,
        is_copy_fork: false,
        sandbox_wrap: sandbox_wrap.as_ref(),
    });
    let can_front = route.is_some_and(|route| route.registration.is_some());
    let mut policy = if can_front || (sandbox_wrap.is_some() && !settings.tool_servers.is_empty()) {
        RoutingPolicy::read(service, worktree, can_front, &mut servers).await?
    } else {
        RoutingPolicy::default()
    };
    policy.read_settings(opened, settings, grants).await?;
    policy.apply_declarations(loaded, &unloaded_entries, &mut servers);
    let overrides = policy.overrides();
    loaded
        .switch_plugins(
            service,
            account,
            settings,
            sandbox_wrap.as_ref(),
            &policy,
            &mut servers,
        )
        .await?;
    loaded
        .switch_apps(connection, account, settings, overrides)
        .await?;
    for (name, changes) in overrides {
        let Some(selected) = settings
            .tool_servers
            .iter()
            .find(|server| server.binding.server_name() == name)
        else {
            continue;
        };
        if matches!(selected.binding, McpServerBindingRef::Connector { .. }) {
            continue;
        }
        let name = name.as_str();
        if let Some(entry) = servers.get_mut(name).and_then(Value::as_object_mut)
            && entry.get(sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER)
                == Some(&Value::Bool(true))
        {
            let reuses_loaded = loaded.can_reuse(&selected.binding);
            let base = loaded
                .entry(name)
                .filter(|_| reuses_loaded)
                .map(McpServerEntry::members);
            crate::mcp::config::tools::apply_session_overrides(entry, base, changes)?;
        }
    }
    if service.dependencies().guest.is_some() {
        for (name, entry) in &mut servers {
            let original = unloaded_entries
                .iter()
                .find(|(binding, _)| binding.server_name().as_str() == name)
                .map(|(_, server)| server)
                .or_else(|| {
                    settings
                        .tool_servers
                        .iter()
                        .find(|server| server.binding.server_name().as_str() == name)
                        .and_then(|server| loaded.selected_entry(&server.binding))
                });
            let members = original
                .map(McpServerEntry::members)
                .or_else(|| entry.as_object());
            if let Some(members) = members
                && let Some(command) = members
                    .get(crate::mcp::config::server_entry::COMMAND_MEMBER)
                    .and_then(Value::as_str)
            {
                let arguments: Vec<String> = members
                    .get(crate::mcp::config::server_entry::ARGS_MEMBER)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if sidekicks_provider::driver::mcp_server::names_windows_program(
                    command, &arguments,
                ) {
                    entry[sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER] =
                        Value::Bool(false);
                }
            }
        }
    }
    if let Some(opened) = opened {
        let serving = opened
            .service
            .upgrade()
            .filter(|candidate| std::ptr::eq(candidate.as_ref(), service))
            .ok_or_else(changed_route)?;
        opened
            .callback_tools
            .proxy
            .bind_source(&serving, account, worktree, connection)?;
    }
    let rows = policy.front(
        opened,
        sandbox_wrap.as_ref(),
        settings,
        loaded,
        &mut servers,
        retained,
    )?;
    loaded.session_instructions = match opened {
        Some(opened) => opened.admit_entries(&servers, retained)?,
        None => None,
    };
    let verify_empty = opened.is_some() || settings.agent_hooks.is_some();
    let hooks = ThreadHooks::prepare(
        service,
        connection,
        settings.hook_admission()?,
        &servers,
        rows,
        verify_empty,
    )
    .await?;
    if let Some(opened) = opened {
        let proxy = &opened.callback_tools.proxy;
        match usage {
            CallTable::NewThread { .. } => {
                *lock(&proxy.collaboration) = Some(loaded.collaboration.clone());
                proxy
                    .install_search_guard(settings, &loaded.helper_search, connection)
                    .await;
            }
            CallTable::Loaded {
                previous,
                retain_search,
                ..
            } => {
                // Adoption can restore the same proxy's launch names without its grants.
                let names = previous
                    .and_then(|prior| lock(&prior.collaboration).clone())
                    .unwrap_or_else(|| loaded.collaboration.clone());
                *lock(&proxy.collaboration) = Some(names);
                proxy.retain_search_guard(settings, previous.filter(|_| retain_search));
            }
            CallTable::Subscription => {}
        }
    }
    call.check()?;
    Ok((servers, hooks))
}

/// Reads what Codex loads for `worktree` on `connection`, as [`read_codex_loaded_servers`] reads
/// it for `purpose`, then runs `compose_and_send`, which
/// composes the call's table and params over that read and sends the call. Where Codex refuses
/// the call, with no `data`, because it could not load the configuration or a server's entry
/// holds a member its transport does not take, the servers are read again, and the call is sent
/// once more over the new read when it loads other names, its answer final; an unchanged read
/// returns the refusal. Fails as either read fails, and as the call does.
pub(crate) async fn send_with_stale_name_resend<Reply, Sending>(
    connection: &CodexAppServerConnection,
    worktree: &Path,
    purpose: CodexServerRead,
    mut compose_and_send: impl FnMut(CodexLoadedServers) -> Sending,
) -> Result<Reply, CodexError>
where
    Sending: Future<Output = Result<Reply, CodexError>>,
{
    // Keep each table, hook check and guarded send in one request future. A retry
    // creates its own only after the first attempt has released all its guards.
    let mut send = |servers| Box::pin(compose_and_send(servers));
    let loaded = read_codex_loaded_servers(connection, worktree, purpose).await?;
    let refusal = match send(loaded.clone()).await {
        Err(refusal) if is_stale_configuration_refusal(&refusal) => refusal,
        sent => return sent,
    };
    let reread = read_codex_loaded_servers(connection, worktree, purpose).await?;
    if reread.has_same_names(&loaded) {
        return Err(refusal);
    }
    send(reread).await
}

// Whether `error` is Codex's refusal of a configuration that no longer loads as read: no `data`,
// which a cloud bundle's failure always carries, and a load failure or a transport's refusal of a
// member.
fn is_stale_configuration_refusal(error: &CodexError) -> bool {
    matches!(
        error,
        CodexError::ProviderRequest { data: None, message, .. }
            if message.starts_with(CODEX_CONFIGURATION_LOAD_FAILURE)
                || CODEX_TRANSPORT_MEMBER_REFUSALS
                    .iter()
                    .any(|refusal| message.contains(refusal))
    )
}
