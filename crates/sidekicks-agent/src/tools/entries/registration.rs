//! Staging and publication of the grants for one authenticated listener entry.

use std::sync::{Arc, Weak};

use sidekicks_provider::bearer_token::BearerToken;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_provider::driver::callback_tool::BrowserToolCall;
use sidekicks_provider::driver::native_helpers::WORKFLOW_TOOL;
use sidekicks_provider::port::tool_server_route::{
    BrowserToolSwitch, FrontedConnection, FrontedServer, ToolServerOpening, ToolServerOwner,
    ToolServerProxy, ToolServerSpawn,
};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::mutex_lock::lock;

use super::{
    OpenedServer, SpawnKey, ToolServerAdoptionGuard, ToolServerEntries, ToolServerEntry,
    ToolServerEntryGuard,
};
use crate::tools::group::{AgentTool, AgentToolGroup, BrowserTools};
use crate::tools::secret_key::ToolServerSecretKey;
use crate::tools::server::ToolServerPath;

type Activation = Box<dyn FnOnce() -> bool + Send + Sync>;

impl ToolServerEntries {
    /// A new client can initialize its own address immediately. A redial keeps
    /// the old nonce and must wait until the driver confirms the entire resume.
    pub(in crate::tools) fn stage(
        self: &Arc<Self>,
        spawn: ToolServerSpawn,
        servers: Vec<(&'static str, BearerToken)>,
        owner: ToolServerOwner,
        key: Arc<ToolServerSecretKey>,
        opening: ToolServerOpening<'_>,
    ) -> Option<(ToolServerEntryGuard, Activation)> {
        let actor = owner.agent_id;
        let (entry, guard) = self.prepare(spawn, servers, Some(owner), opening);
        let entries = Arc::clone(self);
        let held = guard.key;
        let adoption = Arc::clone(&guard.adoption);
        let mut map = lock(&self.entries);
        let activate: Activation = match opening {
            ToolServerOpening::New | ToolServerOpening::Adopt(_) => {
                if map.contains_key(&held) {
                    return None;
                }
                map.insert(held, Arc::clone(&entry));
                let prior = match opening {
                    ToolServerOpening::Adopt(previous) => Some(previous),
                    ToolServerOpening::New | ToolServerOpening::Rejoin(_) => None,
                };
                Box::new(move || {
                    if let Some(prior) = prior {
                        let Some(added) = entries.adopt(held.0, actor, held.1, prior, key) else {
                            return false;
                        };
                        *lock(&adoption) = Some(added);
                    }
                    true
                })
            }
            ToolServerOpening::Rejoin(previous) => {
                let prior = map.get(&held)?;
                if held.1 != previous.conversation || prior.owner.as_ref()?.agent_id != actor {
                    return None;
                }
                let prior = Arc::downgrade(prior);
                Box::new(move || {
                    let mut map = lock(&entries.entries);
                    let Some(slot) = map.get_mut(&held) else {
                        return false;
                    };
                    if !Weak::ptr_eq(&prior, &Arc::downgrade(slot)) {
                        return false;
                    }
                    // A prior daemon's adoption follows only its own live registration.
                    let mut adoptions = lock(&entries.adoptions);
                    if let Some(old) = adoptions
                        .get_mut(&held.0)
                        .and_then(|owners| owners.get_mut(&actor))
                        .filter(|old| Arc::ptr_eq(&old.entry, slot))
                    {
                        old.entry = Arc::clone(&entry);
                        *lock(&adoption) = Some(ToolServerAdoptionGuard {
                            adoptions: Arc::downgrade(&entries.adoptions),
                            session_id: held.0,
                            agent_id: actor,
                            entry: Arc::downgrade(&entry),
                        });
                    }
                    let retired = std::mem::replace(slot, entry);
                    drop(adoptions);
                    drop(map);
                    retired.end();
                    true
                })
            }
        };
        drop(map);
        Some((guard, activate))
    }
}

impl ToolServerEntryGuard {
    /// A handle to this spawn, which cannot keep it alive after its guard drops.
    pub(in crate::tools) fn registration(&self) -> ServerRegistration {
        ServerRegistration {
            key: self.key,
            entry: self.entry.clone(),
        }
    }

    /// The switch of this entry alone, retained by the provider between turns.
    pub(in crate::tools) fn browser(&self) -> Option<Arc<BrowserToolSwitch>> {
        self.entry.upgrade()?.browser.clone()
    }

    /// Applies the browser switch to a client that re-lists on a notice.
    pub(in crate::tools) fn refresh_browser_tools(&self) {
        if let Some(entry) = self.entry.upgrade()
            && entry.browser.as_ref().is_some_and(|switch| switch.apply())
        {
            entry.raise_tools_changed(DAEMON_TOOL_SERVER_NAME);
        }
    }
}

impl ToolServerEntry {
    /// Both sides of a delegation must still have this callback on its actual loading group.
    pub(in crate::tools) fn admits_callback(
        &self,
        offered: &[AgentTool],
        browser: Option<&dyn BrowserTools>,
        descriptor: &ProviderDescriptor,
        name: &str,
    ) -> bool {
        let listed = AgentToolGroup::admitted(offered, descriptor, &self.bridge);
        let loading = if let Some(tool) = listed
            .tools
            .iter()
            .find(|tool| tool.description.name == name)
        {
            tool.loading
        } else if let Some(browser) = browser
            && matches!(
                self.browser_call(offered, browser, descriptor, name),
                Some(BrowserToolCall::Builtin(_))
            )
        {
            browser.loading(name)
        } else {
            return false;
        };
        let server = loading.server(descriptor);
        self.server(server).is_some() && self.is_current(server)
    }

    /// A browser tool cannot shadow a daemon callback, even when the latter is disabled.
    pub(in crate::tools) fn browser_call(
        &self,
        offered: &[AgentTool],
        browser: &dyn BrowserTools,
        descriptor: &ProviderDescriptor,
        name: &str,
    ) -> Option<BrowserToolCall> {
        if !self
            .browser
            .as_ref()
            .is_some_and(|switch| switch.is_enabled())
            || name == WORKFLOW_TOOL
            || offered
                .iter()
                .chain(&crate::tools::tasks::TOOLS)
                .any(|held| held.description.name == name)
        {
            return None;
        }
        if browser.builtins().iter().any(|tool| tool.name == name) {
            self.bridge
                .callbacks
                .iter()
                .any(|callback| callback == name)
                .then_some(BrowserToolCall::Builtin(descriptor.agent_tool_changes))
        } else {
            self.bridge
                .allows_page_tools
                .then_some(BrowserToolCall::Page)
        }
    }
}

/// Installs only the declarations selected by a driver for one live conversation.
pub(in crate::tools) struct ServerRegistration {
    key: SpawnKey,
    entry: Weak<ToolServerEntry>,
}

impl ServerRegistration {
    /// Retain no listener or spawn while a peer waits for its next turn.
    pub(in crate::tools) fn callbacks(
        self,
        offered: Arc<[AgentTool]>,
        browser: Option<Arc<dyn BrowserTools>>,
    ) -> sidekicks_provider::port::tool_server_route::CallbackCheck {
        Arc::new(move |descriptor, name| {
            let Some(entry) = self.entry.upgrade() else {
                return false;
            };
            entry.admits_callback(&offered, browser.as_deref(), descriptor, name)
        })
    }

    /// The grant behind this spawn's external path, without extending its lifetime.
    pub(in crate::tools) fn connection(&self, name: &str) -> Option<Weak<dyn FrontedConnection>> {
        let server = self.entry.upgrade()?.server(name)?;
        server.external.as_ref().map(Arc::downgrade)
    }

    /// Include the provider, place and scope in the listener's grant or in-process name.
    pub(in crate::tools) fn path(
        &self,
        server: &FrontedServer,
        mut digest: blake3::Hasher,
    ) -> ToolServerPath {
        serde_json::to_writer(&mut digest, &server.binding).expect("a server binding writes");
        ToolServerPath {
            session_id: self.key.0,
            conversation: self.key.1,
            server_name: digest.finalize().to_hex().to_string(),
        }
    }

    /// Replaces this spawn's previous external servers together, preserving the daemon entries.
    pub(in crate::tools) fn replace(
        &self,
        proxy: &dyn ToolServerProxy,
        servers: Vec<(FrontedServer, ToolServerPath, BearerToken)>,
        preserved: &[String],
    ) {
        let Some(entry) = self.entry.upgrade() else {
            return;
        };
        let mut kept = preserved.to_vec();
        let additions: Vec<_> = servers
            .into_iter()
            .filter_map(|(server, path, token)| {
                if let Some(existing) = entry.server(&path.server_name)
                    && existing.token.admits(Some(token.header_value().as_bytes()))
                    && existing
                        .external
                        .as_ref()
                        .is_some_and(|external| external.matches(&server))
                {
                    kept.push(path.server_name);
                    return None;
                }
                let weak = self.entry.clone();
                let name = path.server_name.clone();
                let changed = Arc::new(move || {
                    if let Some(entry) = weak.upgrade() {
                        entry.raise_tools_changed(&name);
                    }
                });
                let connection = proxy.bind(self.key.0, server, changed);
                Some(OpenedServer::new(path.server_name, token, Some(connection)))
            })
            .collect();
        let mut live = lock(&entry.servers);
        live.retain(|server| {
            if server.external.is_none() || kept.contains(&server.name) {
                return true;
            }
            if let Some(external) = &server.external {
                external.retire();
            }
            false
        });
        live.extend(additions);
        entry.stream_changes.notify_waiters();
    }
}
