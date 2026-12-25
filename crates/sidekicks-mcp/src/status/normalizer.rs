//! The daemon's status producer of one session leg: each server name a driver reports is
//! attributed to the binding the session's own set of tool servers sent under that name, else,
//! through the attribution table, to the binding a session at the session's project root serves
//! it from, or a session in no root from the provider's root-free bindings, then applied to the
//! leg's status; a report whose name resolves to none is held, the newest per name,
//! and applied when a replacement of the table resolves it; the leg's end retires that leg alone.
//! Beside it, the daemon's own MCP sign-in state, which reads a server whose sign-in the daemon
//! holds and lacks as `needsAuth`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::inventory::{McpOverrideOrigin, McpServerFailedReason};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::place::{PlacedPath, WslPlace};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_provider::driver::mcp_server::status::{
    McpServerReading, McpServerStatusEmission, McpServerStatusProducer, McpServerStatusSink,
};
use sidekicks_provider::driver::session_control::SessionToolServer;
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::project::records::AttachedProjectRoot;

use super::{McpLegStatusSink, McpServerStatusTracker};
use crate::binding::resolver::{McpAttributionTable, McpUnresolvedReports, attached_root_path};

/// Where a session's reported server names are attributed: the binding of each name the session's
/// own tool servers sent, then the attribution table, read for the provider the session runs on
/// and its project's root, none for a session in no project with an attached folder. Composed
/// once per composed set of legs and shared by their producers.
#[derive(Clone)]
pub struct McpSessionAttribution {
    sent: Arc<HashMap<McpServerName, McpServerBindingRef>>,
    unrunnable: Arc<HashMap<McpServerName, McpServerBindingRef>>,
    table: Arc<McpAttributionTable>,
    provider: ProviderId,
    root: Option<PlacedPath>,
}

/// The daemon's own sign-in state of the MCP servers it signs in to: a provider reports the sign-in
/// of a server the daemon signed in for it as unknown, so the daemon's state decides `needsAuth`.
#[expect(
    dead_code,
    reason = "the fronted route reads servers under the daemon's sign-ins"
)]
pub(crate) trait McpSignInStateReader: Send + Sync {
    /// Whether the daemon holds `binding`'s sign-in and has none it can use.
    fn lacks_sign_in(&self, binding: &McpServerBindingRef) -> bool;
}

// One leg's producer: its sink on the tracker, where its names are attributed, whether its leg
// has ended, the newest report of each name that resolved to no binding yet, whether it waits on
// the table's next replacement, and itself, which it hands the table to wait on.
struct McpLegStatusProducer {
    sink: McpLegStatusSink,
    attribution: McpSessionAttribution,
    reported: Mutex<Option<HashMap<McpServerName, McpServerBindingRef>>>,
    // Forks can correct one declaration on this leg without changing sibling legs.
    unrunnable: Mutex<Arc<HashMap<McpServerName, McpServerBindingRef>>>,
    is_ended: AtomicBool,
    unresolved: Mutex<HashMap<McpServerName, McpServerStatusEmission>>,
    is_waiting: AtomicBool,
    this: Weak<McpLegStatusProducer>,
}

impl McpSessionAttribution {
    /// The attribution of a session of `provider` in the project whose folder is `root`, or in
    /// no root where it is `None`, as a chat is, that sent `tool_servers`: a name sent twice keeps
    /// its first binding, and a switched-off server counts, since a live switch can turn it on.
    /// Fails with the path's [`TextError`] when the stored root is no path the wire can carry.
    pub fn new(
        table: Arc<McpAttributionTable>,
        provider: ProviderId,
        root: Option<&AttachedProjectRoot>,
        distribution: Option<&WslPlace>,
        tool_servers: &[SessionToolServer],
    ) -> Result<Self, TextError> {
        let mut sent = HashMap::with_capacity(tool_servers.len());
        for tool_server in tool_servers {
            sent.entry(tool_server.binding.server_name().clone())
                .or_insert_with(|| tool_server.binding.clone());
        }
        let root = root.map(attached_root_path).transpose()?;
        let mut unrunnable = HashMap::new();
        if distribution.is_some() {
            for row in table.config_declarations(&provider) {
                let name = row.binding.server_name();
                if !row.names_windows_program() {
                    continue;
                }
                let resolved = sent
                    .get(name)
                    .cloned()
                    .or_else(|| table.resolve(&provider, root.as_ref(), name));
                let enabled = tool_servers
                    .iter()
                    .find(|server| server.binding == row.binding)
                    .map_or_else(
                        || {
                            !table.is_disabled_at(&row.binding, root.as_ref())
                                && !crate::binding::resolver::is_off_by_default(&row.config)
                                && root.as_ref().is_none_or(|root| {
                                    !row.disabled_in
                                        .contains(&McpOverrideOrigin::Placed(root.clone()))
                                })
                        },
                        |server| server.is_enabled,
                    );
                if enabled && resolved.as_ref() == Some(&row.binding) {
                    unrunnable.insert(name.clone(), row.binding);
                }
            }
        }
        Ok(Self {
            sent: Arc::new(sent),
            unrunnable: Arc::new(unrunnable),
            table,
            provider,
            root,
        })
    }
}

/// Opens the leg `binding_id` of `session_id` on `tracker` and answers its producer, which
/// attributes each name through `attribution`; the producer is bound to that leg, so the driver
/// it is handed to cannot report for another.
pub fn open_mcp_leg_status_producer(
    tracker: &Arc<McpServerStatusTracker>,
    attribution: McpSessionAttribution,
    session_id: SessionId,
    binding_id: RuntimeBindingId,
) -> McpServerStatusProducer {
    let sink = tracker.open_leg(session_id, binding_id);
    for (name, binding) in attribution.unrunnable.iter() {
        sink.observe(
            binding,
            McpServerStatusEmission {
                server_name: name.clone(),
                reading: McpServerReading::Observed(McpServerStatus::Failed),
                failure_text: None,
                tools: None,
            },
            Some(McpServerFailedReason::CommandNotRunnable),
        );
    }
    Arc::new_cyclic(|this: &Weak<McpLegStatusProducer>| McpLegStatusProducer {
        sink,
        unrunnable: Mutex::new(Arc::clone(&attribution.unrunnable)),
        attribution,
        reported: Mutex::default(),
        is_ended: AtomicBool::new(false),
        unresolved: Mutex::default(),
        is_waiting: AtomicBool::new(false),
        this: this.clone(),
    })
}

/// `reading` of the server `binding` serves as the daemon's sign-in state reads it: an observed
/// status reads `needsAuth` where the daemon holds the server's sign-in and lacks it; a switch-off
/// stands.
#[expect(
    dead_code,
    reason = "the fronted route reads servers under the daemon's sign-ins"
)]
pub(crate) fn read_under_sign_in_state(
    reading: McpServerReading,
    binding: &McpServerBindingRef,
    sign_ins: &dyn McpSignInStateReader,
) -> McpServerReading {
    match reading {
        McpServerReading::Observed(_) if sign_ins.lacks_sign_in(binding) => {
            McpServerReading::Observed(McpServerStatus::NeedsAuth)
        }
        McpServerReading::Observed(_) | McpServerReading::SwitchedOff => reading,
    }
}

impl McpLegStatusProducer {
    fn switched_off(&self, binding: &McpServerBindingRef) {
        self.sink.observe(
            binding,
            McpServerStatusEmission {
                server_name: binding.server_name().clone(),
                reading: McpServerReading::SwitchedOff,
                failure_text: None,
                tools: None,
            },
            None,
        );
    }

    // Retires the leg the first time it is called, so an end and a later drop retire it once, and
    // lets go of every report still unresolved.
    fn retire_once(&self) {
        if !self.is_ended.swap(true, Ordering::SeqCst) {
            lock(&self.unresolved).clear();
            let leg = &self.sink.leg;
            self.sink
                .tracker
                .retire_leg(leg.session_id, leg.binding_id.clone());
        }
    }

    // The binding `server_name` resolves to: the one the session sent under that name, else the
    // table's at the session's root.
    fn resolve(&self, server_name: &McpServerName) -> Option<McpServerBindingRef> {
        let McpSessionAttribution {
            sent,
            table,
            provider,
            root,
            ..
        } = &self.attribution;
        if let Some(reported) = &*lock(&self.reported) {
            return reported.get(server_name).cloned();
        }
        sent.get(server_name)
            .cloned()
            .or_else(|| table.resolve(provider, root.as_ref(), server_name))
    }

    // Applies each held report whose name resolves now, keeps the rest, and has the table hand
    // this leg its next replacement while any is kept.
    fn apply_resolved(&self) {
        let still_unresolved = {
            let mut unresolved = lock(&self.unresolved);
            if self.is_ended.load(Ordering::SeqCst) {
                return;
            }
            let held = std::mem::take(&mut *unresolved);
            for (server_name, emission) in held {
                match self.resolve(&server_name) {
                    Some(binding) => self.sink.observe(&binding, emission, None),
                    None if lock(&self.reported).is_none() => {
                        unresolved.insert(server_name, emission);
                    }
                    None => {}
                }
            }
            !unresolved.is_empty()
        };
        if still_unresolved && !self.is_waiting.swap(true, Ordering::SeqCst) {
            let this: Weak<dyn McpUnresolvedReports> = self.this.clone();
            self.attribution.table.wait_for_replacement(this);
        }
    }
}

impl McpUnresolvedReports for McpLegStatusProducer {
    fn resolve_again(&self) {
        self.is_waiting.store(false, Ordering::SeqCst);
        self.apply_resolved();
    }
}

impl McpServerStatusSink for McpLegStatusProducer {
    fn binding_id(&self) -> Option<RuntimeBindingId> {
        (!self.is_ended.load(Ordering::SeqCst)).then(|| self.sink.leg.binding_id.clone())
    }

    fn permits_binding(&self, _binding: &McpServerBindingRef) -> bool {
        !self.is_ended.load(Ordering::SeqCst)
    }

    fn project_root(&self) -> Option<PlacedPath> {
        self.attribution.root.clone()
    }

    fn resolved_server_bindings(&self) -> HashMap<McpServerName, McpServerBindingRef> {
        self.attribution
            .table
            .provider_bindings(&self.attribution.provider, self.attribution.root.as_ref())
    }

    fn replace_reported_bindings(&self, bindings: HashMap<McpServerName, McpServerBindingRef>) {
        if self.is_ended.load(Ordering::SeqCst) {
            return;
        }
        let mut reported = lock(&self.reported);
        let mut unavailable = lock(&self.unrunnable);
        if !unavailable.is_empty() {
            let rows = self
                .attribution
                .table
                .config_declarations(&self.attribution.provider);
            // A name alone cannot override a Windows launch refusal. Require both
            // the accepted binding and a current, runnable declaration for it.
            Arc::make_mut(&mut *unavailable).retain(|name, previous| {
                let Some(accepted) = bindings.get(name) else {
                    return true;
                };
                let Some(declared) = rows.iter().find(|row| row.binding == *accepted) else {
                    return true;
                };
                if matches!(declared.config, McpServerConfigView::Unknown { .. })
                    || declared.names_windows_program()
                {
                    return true;
                }
                if &*previous != accepted {
                    self.switched_off(previous);
                }
                false
            });
        }
        drop(unavailable);
        for (name, binding) in reported.iter().flatten() {
            if bindings.get(name) != Some(binding) {
                self.switched_off(binding);
            }
        }
        *reported = Some(bindings);
        drop(reported);
        self.apply_resolved();
    }

    /// Applies the reading to the binding the session sent under its name, else the one its name
    /// resolves to at the session's root, or among the provider's root-free bindings for a session
    /// in no root; a name that resolves to none is held, its newest report replacing an older one,
    /// until a replacement of the table resolves it.
    fn report_status(&self, emission: McpServerStatusEmission) {
        let server_name = emission.server_name().clone();
        // The provider sees a disabled entry. Its effective status remains the launch failure.
        if self.is_ended.load(Ordering::SeqCst) || lock(&self.unrunnable).contains_key(&server_name)
        {
            return;
        }
        if let Some(binding) = self.resolve(&server_name) {
            lock(&self.unresolved).remove(&server_name);
            self.sink.observe(&binding, emission, None);
            return;
        }
        if lock(&self.reported).is_some() {
            return;
        }
        tracing::debug!(
            session_id = %self.sink.leg.session_id,
            binding_id = self.sink.leg.binding_id.as_str(),
            server_name = server_name.as_str(),
            "an MCP server a session reported resolves to no binding yet; its report is held"
        );
        lock(&self.unresolved).insert(server_name, emission);
        // Resolving again here, after the report is held, catches a replacement that landed
        // between the first resolve and the hold.
        self.apply_resolved();
    }

    fn read_servers_off_for_runs(
        &self,
    ) -> futures::future::BoxFuture<'static, Result<Vec<McpServerBindingRef>, String>> {
        let unavailable = lock(&self.unrunnable).values().cloned().collect();
        Box::pin(std::future::ready(Ok(unavailable)))
    }

    /// Retires the producer's own leg, once however often it is called.
    fn end_leg(&self) {
        self.retire_once();
    }
}

// A producer let go before its process ended, as when the start it was composed for failed, retires
// its leg, so the tracker forgets the leg once its sink closes.
impl Drop for McpLegStatusProducer {
    fn drop(&mut self) {
        self.retire_once();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sidekicks_contracts::free_form_string::FilesystemPath;
    use sidekicks_contracts::mcp::server::McpServerStatus::{self, Connected, Failed};
    use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
    use sidekicks_contracts::place::PlacedPath;
    use sidekicks_contracts::project::ProjectId;
    use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
    use sidekicks_contracts::provider::id::ProviderId;
    use sidekicks_contracts::repo::mount::{RepoMountId, VcsType};
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_provider::driver::mcp_server::read::{
        McpRootReading, McpServerPolicy, ProviderMcpServersReading,
    };
    use sidekicks_provider::driver::mcp_server::status::{
        McpServerReading, McpServerStatusEmission,
    };
    use sidekicks_provider::driver::session_control::SessionToolServer;
    use sidekicks_workspace::project::records::AttachedProjectRoot;

    use super::{McpSessionAttribution, open_mcp_leg_status_producer};
    use crate::binding::resolver::{McpAccountsAsked, McpAttributionTable};
    use crate::binding::store::McpBindingKey;
    use crate::status::open_test_tracker;

    const ROOT: &str = "/work/docs";

    fn provider() -> ProviderId {
        ProviderId::new("provider-a".to_owned()).expect("a provider id")
    }

    fn server_name(name: &str) -> McpServerName {
        McpServerName::new(name.to_owned()).expect("a server name")
    }

    fn binding(name: &str) -> McpServerBindingRef {
        McpServerBindingRef::Project {
            provider: provider(),
            scope_ref: FilesystemPath::new(ROOT.to_owned()).expect("a path"),
            place: None,
            server_name: server_name(name),
        }
    }

    // Has `table` read that the provider loads each of `names` at `ROOT`.
    fn load_at_root(table: &McpAttributionTable, names: &[&str]) {
        let root = PlacedPath {
            path: FilesystemPath::new(ROOT.to_owned()).expect("a path"),
            place: None,
        };
        table.replace_provider_loaded(
            &provider(),
            &ProviderMcpServersReading {
                declarations: Vec::new(),
                roots: vec![McpRootReading {
                    root,
                    kept_out_server_names: Vec::new(),
                    provider_loaded: names.iter().map(|name| binding(name)).collect(),
                }],
                session_configs: Vec::new(),
                is_machine_managed: false,
                server_policy: McpServerPolicy::default(),
                account_servers: Vec::new(),
                probe_readings: Vec::new(),
                failed_roots: Vec::new(),
                failed_accounts: Vec::new(),
                refused_config_files: Vec::new(),
            },
            McpAccountsAsked::Asked,
            table.stamp_read(),
        );
    }

    // A session at `ROOT` attributed through `table`, that sent `tool_servers`.
    fn attribution_on(
        table: Arc<McpAttributionTable>,
        tool_servers: &[SessionToolServer],
    ) -> McpSessionAttribution {
        McpSessionAttribution::new(
            table,
            provider(),
            Some(&AttachedProjectRoot {
                project_id: ProjectId::new(&mint_uuid_v7().to_string()).expect("a project id"),
                repo_mount_id: RepoMountId::new(&mint_uuid_v7().to_string()).expect("a mount id"),
                canonical_root: ROOT.into(),
                vcs_type: VcsType::Git,
                place: None,
            }),
            None,
            tool_servers,
        )
        .expect("the root is a path")
    }

    fn report(name: &str, status: McpServerStatus) -> McpServerStatusEmission {
        McpServerStatusEmission::new(
            server_name(name),
            McpServerReading::Observed(status),
            None,
            None,
        )
    }

    // Two sessions at one root send `github` in different scopes, the table loading it at the root
    // as the project's: each session's reports land on the binding it sent, and still do after a
    // third session at that root sends `github` in a third scope. Killed by the table read before
    // the session's set (the user session's leg lands on the project's binding) and by a sent set
    // kept per provider and root (one session's reports land on the other's, or the third's,
    // binding).
    #[tokio::test]
    async fn two_sessions_at_one_root_keep_their_own_sent_sets() {
        let (tracker, _subscriber, _first_observations) = open_test_tracker().await;
        let table = Arc::new(McpAttributionTable::default());
        load_at_root(&table, &["github"]);
        let user_github = McpServerBindingRef::User {
            provider: provider(),
            server_name: server_name("github"),
        };
        let project_github = binding("github");
        let local_github = McpServerBindingRef::Local {
            provider: provider(),
            scope_ref: FilesystemPath::new(ROOT.to_owned()).expect("a path"),
            place: None,
            server_name: server_name("github"),
        };
        let sending = |binding: &McpServerBindingRef| {
            [SessionToolServer {
                binding: binding.clone(),
                is_enabled: true,
            }]
        };
        let [leg_a, leg_b] = ["leg-a", "leg-b"]
            .map(|name| RuntimeBindingId::new(name.to_owned()).expect("a binding id"));
        let open = |sent: &McpServerBindingRef, leg: &RuntimeBindingId| {
            open_mcp_leg_status_producer(
                &tracker,
                attribution_on(Arc::clone(&table), &sending(sent)),
                SessionId::try_from(mint_uuid_v7()).expect("a session id"),
                leg.clone(),
            )
        };
        let producer_a = open(&user_github, &leg_a);
        let producer_b = open(&project_github, &leg_b);
        let legs_of = |binding: &McpServerBindingRef| {
            let reading = tracker.reading(&McpBindingKey::of(binding));
            let legs: Vec<_> = reading.legs.into_iter().map(|leg| leg.binding_id).collect();
            (legs, reading.status)
        };

        producer_a.report_status(report("github", Connected));
        producer_b.report_status(report("github", Connected));

        assert_eq!(legs_of(&user_github), (vec![leg_a.clone()], Connected));
        assert_eq!(legs_of(&project_github), (vec![leg_b.clone()], Connected));

        let _third = attribution_on(Arc::clone(&table), &sending(&local_github));
        producer_a.report_status(report("github", Failed));
        producer_b.report_status(report("github", Failed));

        assert_eq!(legs_of(&user_github), (vec![leg_a], Failed));
        assert_eq!(legs_of(&project_github), (vec![leg_b], Failed));
        assert!(
            legs_of(&local_github).0.is_empty(),
            "the third's binding has no leg"
        );
        drop((producer_a, producer_b));
    }
}
