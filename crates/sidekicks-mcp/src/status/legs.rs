//! The legs map: what each live leg last saw of each MCP server, the machine probe's newest reading
//! per binding, and the fold of a binding's status from them. It reads no clock and sends nothing:
//! each change answers the status change the tracker sends.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::mem;
use std::sync::Arc;

use sidekicks_contracts::mcp::server::inventory::{McpServerFailedReason, McpServerLegStatus};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::mcp_server::read::McpProbeReading;
use sidekicks_provider::driver::mcp_server::status::{
    McpListedTool, McpServerReading, McpServerStatusUpdate,
};

use super::McpBindingStatusReading;
use crate::binding::store::McpBindingKey;

/// One leg: a runtime binding of one session.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct LegId {
    /// The session.
    pub(super) session_id: SessionId,
    /// The session's runtime binding.
    pub(super) binding_id: RuntimeBindingId,
}

/// What one leg last saw of one server.
struct LegServer {
    /// The effective binding the leg serves the server from.
    binding_key: McpBindingKey,
    /// The last status observed; `None` when the server was switched off before any.
    status: Option<McpServerStatus>,
    failed_reason: Option<McpServerFailedReason>,
    /// The provider switched the server off for this leg, so it is out of the aggregate.
    is_switched_off: bool,
    /// The provider's raw error text, sanitized only when it leaves.
    failure_text: Option<String>,
    /// When the leg last reported the server.
    observed_at: WireInstant,
    /// The newest list of the server's tools the leg reported; `None` before any report listed
    /// them.
    tools: Option<ToolsReading>,
}

/// One list of a server's tools and when it was reported; the list is shared, never copied, as
/// the leg's entry and each inventory read hold it.
#[derive(Clone)]
struct ToolsReading {
    tools: Arc<[McpListedTool]>,
    observed_at: WireInstant,
}

/// A leg's servers and the sinks that can still report for it.
struct Leg {
    /// Each server the leg reported, by name.
    servers: HashMap<McpServerName, LegServer>,
    /// How many of the leg's sinks are open.
    open_sinks: usize,
    /// The leg was retired: what it reports is ignored until its last sink drops.
    is_retired: bool,
}

/// The machine probe's newest reading of a binding.
struct ProbeReading {
    stamp: u64,
    managed_account: Option<ProviderAccountId>,
    status: McpServerStatus,
    failure_text: Option<String>,
    tools: Arc<[McpListedTool]>,
    observed_at: WireInstant,
}

/// One binding's sources and its folded status.
struct BindingStatus {
    /// The legs holding an entry for the binding: the index the fold reads instead of every leg.
    legs: HashSet<LegId>,
    /// The fallback for this binding, including when its last live leg retires.
    probe: Option<Arc<ProbeReading>>,
    /// One observation per declared account. The inventory selects the fallback
    /// only after it has resolved policy and the account in use.
    managed: HashMap<ProviderAccountId, Arc<ProbeReading>>,
    /// A list can select an account before its first probe has returned.
    selection: Option<(u64, ProviderAccountId)>,
    /// The aggregate the last change left, the previous status of the next `sessionEnded`.
    aggregate: McpServerStatus,
}

/// Where a status change came from.
pub(super) enum ChangeOrigin {
    /// A live leg's own status changed.
    SessionFeed {
        /// The leg.
        leg: LegId,
        /// When the reading that changed it was observed.
        observed_at: WireInstant,
    },
    /// A leg left the binding's aggregate: retired, now serving the server from another binding,
    /// or the server switched off for it.
    SessionEnded(LegId),
    /// The machine probe's reading changed.
    MachineProbe,
}

/// One status notice to send: a `sessionFeed`'s two statuses are its leg's own, a
/// `sessionEnded`'s the binding's aggregate before and after the leg left, a `machineProbe`'s the
/// probe's own readings.
pub(super) struct StatusChange {
    /// The binding's key.
    pub(super) binding_key: McpBindingKey,
    /// Where the change came from.
    pub(super) origin: ChangeOrigin,
    /// The status before the change.
    pub(super) previous_status: McpServerStatus,
    /// The status now.
    pub(super) status: McpServerStatus,
    /// The raw error text of the source the status comes from.
    pub(super) failure_text: Option<String>,
}

/// What a reading changed: the status changes to send, and the binding for the drain to record,
/// which every reading of a live leg or of the probe hands over.
pub(super) struct ObservationOutcome {
    /// The status changes to send, in order.
    pub(super) changes: Vec<StatusChange>,
    /// The binding to record, which the drain skips once it is recorded in this process.
    pub(super) observed_binding: Option<McpServerBindingRef>,
}

/// A binding's status folded from its sources.
struct Fold {
    status: McpServerStatus,
    failure_text: Option<String>,
    observed_at: Option<WireInstant>,
}

/// Every leg and every binding's sources.
pub(super) struct McpLegs {
    legs: HashMap<LegId, Leg>,
    bindings: HashMap<McpBindingKey, BindingStatus>,
}

/// A binding's aggregate before and after one change, with the deciding source's error text.
struct AggregateFold {
    previous_status: McpServerStatus,
    status: McpServerStatus,
    failure_text: Option<String>,
}

impl McpLegs {
    /// No leg, no binding.
    pub(super) fn new() -> Self {
        Self {
            legs: HashMap::new(),
            bindings: HashMap::new(),
        }
    }

    /// Counts one more open sink for `leg`.
    pub(super) fn open_sink(&mut self, leg: LegId) {
        self.legs.entry(leg).or_insert_with(Leg::new).open_sinks += 1;
    }

    /// Counts one sink of `leg` closed; a retired leg whose last sink closed is forgotten, since
    /// nothing can report for it any more.
    pub(super) fn close_sink(&mut self, leg: &LegId) {
        let Some(held) = self.legs.get_mut(leg) else {
            return;
        };
        held.open_sinks -= 1;
        if held.open_sinks == 0 && held.is_retired {
            self.legs.remove(leg);
        }
    }

    /// Applies one server's reading from a leg, `binding` being the effective binding the leg
    /// serves it from. A notice goes out when the leg's status, failure text or
    /// the binding's current tool list changes.
    /// A switch-off takes the leg out of the aggregate with a `sessionEnded`, keeping its last
    /// status. A leg serving another binding leaves the old one the same way. A switched-off leg
    /// that reports again counts as new on the binding. A reading that lists the server's tools
    /// replaces the leg's list, and one that lists none leaves it. A retired leg's reading changes
    /// nothing.
    pub(super) fn observe(
        &mut self,
        binding: &McpServerBindingRef,
        mut update: McpServerStatusUpdate,
        observed_at: WireInstant,
    ) -> ObservationOutcome {
        let leg_id = LegId {
            session_id: update.session_id,
            binding_id: update.binding_id,
        };
        let key = McpBindingKey::of(binding);
        let previous_tools = update.tools.as_ref().map(|_| self.current_tools(&key));
        let mut outcome = ObservationOutcome {
            changes: Vec::new(),
            observed_binding: None,
        };
        let leg = self.legs.entry(leg_id.clone()).or_insert_with(Leg::new);
        if leg.is_retired {
            return outcome;
        }
        let tools = update.tools.take().map(|tools| ToolsReading {
            tools: Arc::from(tools),
            observed_at: observed_at.clone(),
        });
        let new_entry = || {
            leg_server(
                key.clone(),
                update.reading,
                update.failure_text.clone(),
                update.failed_reason,
                observed_at.clone(),
                tools.clone(),
            )
        };
        // The leg's status on this binding before the reading, `None` when the leg had none or was
        // switched off, so its return reads as new; the entry the leg held for the name on another
        // binding, when it moved; and whether a switch-off took the leg out of this binding's
        // aggregate.
        let mut failure_changed = false;
        let (previous, moved_from, is_new_on_binding, has_left_aggregate) =
            match leg.servers.entry(update.server_name) {
                Entry::Occupied(mut held) if held.get().binding_key == key => {
                    let server = held.get_mut();
                    let was_in_aggregate = !server.is_switched_off;
                    let previous = server.status.filter(|_| was_in_aggregate);
                    match update.reading {
                        McpServerReading::Observed(status) => {
                            server.status = Some(status);
                            server.failed_reason = update.failed_reason;
                            server.is_switched_off = false;
                            // The transport can close before the process's last error arrives.
                            failure_changed = status == McpServerStatus::Failed
                                && server.failure_text != update.failure_text;
                            server.failure_text.clone_from(&update.failure_text);
                        }
                        // The last status and its text stay; the leg leaves the aggregate, answered
                        // below with a `sessionEnded`.
                        McpServerReading::SwitchedOff => server.is_switched_off = true,
                    }
                    server.observed_at = observed_at.clone();
                    if tools.is_some() {
                        server.tools.clone_from(&tools);
                    }
                    let has_left_aggregate = was_in_aggregate && server.is_switched_off;
                    (previous, None, false, has_left_aggregate)
                }
                // On a binding new to the leg, a switch-off never joined the aggregate, so it
                // leaves nothing.
                Entry::Occupied(mut held) => {
                    let moved_from = mem::replace(held.get_mut(), new_entry());
                    (None, Some(moved_from), true, false)
                }
                Entry::Vacant(vacant) => {
                    vacant.insert(new_entry());
                    (None, None, true, false)
                }
            };
        if let Some(moved_from) = moved_from {
            if let Some(binding_status) = self.bindings.get_mut(&moved_from.binding_key) {
                binding_status.legs.remove(&leg_id);
            }
            let aggregate = self.refold(&moved_from.binding_key);
            // A switched-off entry already left the aggregate, so its move sends nothing.
            if !moved_from.is_switched_off {
                outcome.changes.extend(aggregate.map(|fold| {
                    fold.change(
                        moved_from.binding_key,
                        ChangeOrigin::SessionEnded(leg_id.clone()),
                    )
                }));
            }
        }
        if is_new_on_binding {
            self.bindings
                .entry(key.clone())
                .or_insert_with(BindingStatus::new)
                .legs
                .insert(leg_id.clone());
        }
        // Every reading, observed or switched off, hands the binding over, so a binding whose write
        // failed is tried again at its next reading.
        outcome.observed_binding = Some(binding.clone());
        let aggregate = self.refold(&key);
        if has_left_aggregate {
            outcome.changes.extend(
                aggregate.map(|fold| {
                    fold.change(key.clone(), ChangeOrigin::SessionEnded(leg_id.clone()))
                }),
            );
        }
        if let McpServerReading::Observed(status) = update.reading
            && (previous != Some(status)
                || failure_changed
                || previous_tools.is_some_and(|previous| previous != self.current_tools(&key)))
        {
            outcome.changes.push(StatusChange {
                binding_key: key,
                origin: ChangeOrigin::SessionFeed {
                    leg: leg_id,
                    observed_at,
                },
                previous_status: previous.unwrap_or(McpServerStatus::Unknown),
                status,
                failure_text: update.failure_text,
            });
        }
        outcome
    }

    /// Retires `leg`: its servers leave every binding's aggregate, each binding whose aggregate it
    /// was in answering a `sessionEnded` change, and what it reports later is ignored. The leg is
    /// forgotten at once when no sink of it is open, else when its last sink closes.
    pub(super) fn retire(&mut self, leg_id: &LegId) -> Vec<StatusChange> {
        let Some(leg) = self.legs.get_mut(leg_id) else {
            return Vec::new();
        };
        let servers = mem::take(&mut leg.servers);
        leg.is_retired = true;
        if leg.open_sinks == 0 {
            self.legs.remove(leg_id);
        }
        let mut changes = Vec::with_capacity(servers.len());
        for server in servers.into_values() {
            if let Some(binding_status) = self.bindings.get_mut(&server.binding_key) {
                binding_status.legs.remove(leg_id);
            }
            let aggregate = self.refold(&server.binding_key);
            // A switched-off entry already left the aggregate, so its retire sends nothing.
            if !server.is_switched_off {
                changes.extend(aggregate.map(|fold| {
                    fold.change(
                        server.binding_key,
                        ChangeOrigin::SessionEnded(leg_id.clone()),
                    )
                }));
            }
        }
        changes
    }

    /// Stores the machine probe's newest reading of `binding` with its server's tools; its status
    /// stands for the binding only while no live leg holds one, and a change answers when the
    /// probe's own status or the binding's current tool list moved.
    pub(super) fn record_probe(
        &mut self,
        reading: McpProbeReading,
        stamp: u64,
        observed_at: WireInstant,
    ) -> Option<ObservationOutcome> {
        let McpServerReading::Observed(status) = reading.reading else {
            return None;
        };
        let key = McpBindingKey::of(&reading.binding);
        let held = self
            .bindings
            .entry(key.clone())
            .or_insert_with(BindingStatus::new);
        let previous = match &reading.managed_account {
            Some(owner) => held.managed.get(owner),
            None => held.probe.as_ref(),
        };
        if previous.is_some_and(|probe| probe.stamp > stamp) {
            return None;
        }
        let probe = Arc::new(ProbeReading {
            stamp,
            managed_account: reading.managed_account,
            status,
            failure_text: reading.failure_text,
            tools: Arc::from(reading.tools),
            observed_at,
        });
        let selected = if let Some(account) = &probe.managed_account {
            held.managed.insert(account.clone(), Arc::clone(&probe));
            // A newer page has already picked the account. Otherwise let
            // this refresh pick it before sending any account's notice.
            held.selection
                .as_ref()
                .is_some_and(|(chosen, owner)| *chosen > stamp && owner == account)
        } else {
            true
        };
        Some(ObservationOutcome {
            changes: if selected {
                self.replace_probe(&key, Some(probe)).into_iter().collect()
            } else {
                Vec::new()
            },
            observed_binding: Some(reading.binding),
        })
    }

    /// A switch can change the fallback even on a read without a new probe.
    /// An account with no observation never inherits another account's report.
    pub(super) fn select_probe(
        &mut self,
        key: &McpBindingKey,
        account: &ProviderAccountId,
        stamp: u64,
        since: u64,
    ) -> Option<StatusChange> {
        let held = self
            .bindings
            .entry(key.clone())
            .or_insert_with(BindingStatus::new);
        if held
            .selection
            .as_ref()
            .is_some_and(|(chosen, _)| *chosen > stamp)
        {
            return None;
        }
        held.selection = Some((stamp, account.clone()));
        let selected = held
            .managed
            .get(account)
            .filter(|probe| probe.stamp >= since)
            .cloned();
        self.replace_probe(key, selected)
    }

    fn replace_probe(
        &mut self,
        key: &McpBindingKey,
        selected: Option<Arc<ProbeReading>>,
    ) -> Option<StatusChange> {
        let previous = &self.bindings.get(key)?.probe;
        if matches!((previous, &selected), (Some(a), Some(b)) if Arc::ptr_eq(a, b))
            || previous.is_none() && selected.is_none()
        {
            return None;
        }
        let previous_status = previous
            .as_ref()
            .map_or(McpServerStatus::Unknown, |probe| probe.status);
        let status = selected
            .as_ref()
            .map_or(McpServerStatus::Unknown, |probe| probe.status);
        let failure_changed = status == McpServerStatus::Failed
            && previous
                .as_ref()
                .and_then(|probe| probe.failure_text.as_ref())
                != selected
                    .as_ref()
                    .and_then(|probe| probe.failure_text.as_ref());
        let previous_tools = self.current_tools(key);
        self.bindings.get_mut(key)?.probe.clone_from(&selected);
        self.refold(key);
        (previous_status != status || failure_changed || previous_tools != self.current_tools(key))
            .then(|| StatusChange {
                binding_key: key.clone(),
                origin: ChangeOrigin::MachineProbe,
                previous_status,
                status,
                failure_text: selected.and_then(|probe| probe.failure_text.clone()),
            })
    }

    /// Drop each removed declaration's observation and leave its live legs intact.
    pub(super) fn forget_probes_of(
        &mut self,
        provider: &ProviderId,
        retain: impl Fn(&McpBindingKey, Option<&ProviderAccountId>, u64) -> bool,
    ) {
        let forgotten: Vec<McpBindingKey> = self
            .bindings
            .iter_mut()
            .filter(|(key, _)| &key.provider == provider)
            .filter_map(|(key, binding)| {
                let before = binding.managed.len();
                binding
                    .managed
                    .retain(|owner, probe| retain(key, Some(owner), probe.stamp));
                let selection = binding
                    .selection
                    .take_if(|(stamp, owner)| !retain(key, Some(owner), *stamp));
                let removed = binding
                    .probe
                    .take_if(|probe| !retain(key, probe.managed_account.as_ref(), probe.stamp));
                (removed.is_some() || selection.is_some() || before != binding.managed.len())
                    .then(|| key.clone())
            })
            .collect();
        for key in forgotten {
            self.refold(&key);
        }
    }

    // A later report from a different leg can change the inventory even if
    // that particular leg's own list is unchanged.
    fn current_tools(&self, key: &McpBindingKey) -> Arc<[McpListedTool]> {
        let Some(binding) = self.bindings.get(key) else {
            return Arc::default();
        };
        newest_tools(&self.legs, key, binding, binding.probe.as_deref())
    }

    /// `key`'s status, the legs in its aggregate, its server's newest tools (the newest list a
    /// live leg in the aggregate reported, else the probe's) and the failure text of the deciding
    /// reading for a `failed` status; `unknown` with no leg and no tools for a binding
    /// nothing reports.
    pub(super) fn reading(
        &self,
        key: &McpBindingKey,
        account: Option<&ProviderAccountId>,
        since: Option<u64>,
    ) -> McpBindingStatusReading {
        let Some(binding_status) = self.bindings.get(key) else {
            return McpBindingStatusReading {
                status: McpServerStatus::Unknown,
                legs: Vec::new(),
                observed_at: None,
                tools: Arc::default(),
                failure_text: None,
            };
        };
        let probe = match account {
            Some(owner) => binding_status.managed.get(owner).map(Arc::as_ref),
            None => binding_status
                .probe
                .as_deref()
                .filter(|probe| probe.managed_account.is_none()),
        }
        .filter(|probe| since.is_some_and(|since| probe.stamp >= since));
        let fold = fold(&self.legs, key, binding_status, probe);
        let legs: Vec<McpServerLegStatus> = live_servers(&self.legs, key, binding_status)
            .map(|(leg_id, server, status)| leg_status(leg_id, server, status))
            .collect();
        let failure_text = (fold.status == McpServerStatus::Failed)
            .then_some(fold.failure_text)
            .flatten();
        McpBindingStatusReading {
            status: fold.status,
            failure_text,
            legs,
            observed_at: fold.observed_at,
            tools: newest_tools(&self.legs, key, binding_status, probe),
        }
    }

    /// What each live leg of `session_id` last read of each server, by name: its status, or that
    /// the provider switched the server off for the leg, with the provider's raw error text. A
    /// retired leg is left out.
    pub(super) fn session_server_readings(
        &self,
        session_id: SessionId,
    ) -> Vec<(
        McpServerName,
        McpBindingKey,
        McpServerReading,
        Option<String>,
    )> {
        self.legs
            .iter()
            .filter(|(leg_id, leg)| leg_id.session_id == session_id && !leg.is_retired)
            .flat_map(|(_, leg)| {
                leg.servers.iter().filter_map(|(name, server)| {
                    let reading = if server.is_switched_off {
                        McpServerReading::SwitchedOff
                    } else {
                        McpServerReading::Observed(server.status?)
                    };
                    Some((
                        name.clone(),
                        server.binding_key.clone(),
                        reading,
                        server.failure_text.clone(),
                    ))
                })
            })
            .collect()
    }

    /// Folds `key`'s status again and stores it as the binding's aggregate, answering the
    /// aggregate before and after; a binding left with no leg and no probe reading is forgotten,
    /// its aggregate `unknown`.
    fn refold(&mut self, key: &McpBindingKey) -> Option<AggregateFold> {
        let binding_status = self.bindings.get(key)?;
        let folded = fold(
            &self.legs,
            key,
            binding_status,
            binding_status.probe.as_deref(),
        );
        let aggregate = AggregateFold {
            previous_status: binding_status.aggregate,
            status: folded.status,
            failure_text: folded.failure_text,
        };
        if binding_status.legs.is_empty()
            && binding_status.probe.is_none()
            && binding_status.managed.is_empty()
            && binding_status.selection.is_none()
        {
            self.bindings.remove(key);
        } else if let Some(binding_status) = self.bindings.get_mut(key) {
            binding_status.aggregate = aggregate.status;
        }
        Some(aggregate)
    }
}

impl AggregateFold {
    /// The aggregate as `binding_key`'s status change from `origin`.
    fn change(self, binding_key: McpBindingKey, origin: ChangeOrigin) -> StatusChange {
        StatusChange {
            binding_key,
            origin,
            previous_status: self.previous_status,
            status: self.status,
            failure_text: self.failure_text,
        }
    }
}

impl Leg {
    /// A leg with no server and no open sink.
    fn new() -> Self {
        Self {
            servers: HashMap::new(),
            open_sinks: 0,
            is_retired: false,
        }
    }
}

impl BindingStatus {
    /// A binding with no source yet.
    fn new() -> Self {
        Self {
            legs: HashSet::new(),
            probe: None,
            managed: HashMap::new(),
            selection: None,
            aggregate: McpServerStatus::Unknown,
        }
    }
}

/// A new leg entry for one reading.
fn leg_server(
    binding_key: McpBindingKey,
    reading: McpServerReading,
    failure_text: Option<String>,
    failed_reason: Option<McpServerFailedReason>,
    observed_at: WireInstant,
    tools: Option<ToolsReading>,
) -> LegServer {
    let (status, is_switched_off) = match reading {
        McpServerReading::Observed(status) => (Some(status), false),
        McpServerReading::SwitchedOff => (None, true),
    };
    LegServer {
        binding_key,
        status,
        failed_reason,
        is_switched_off,
        failure_text,
        observed_at,
        tools,
    }
}

// One leg's reading of a server whose status is `status`, as the wire lists it.
fn leg_status(leg_id: &LegId, server: &LegServer, status: McpServerStatus) -> McpServerLegStatus {
    McpServerLegStatus {
        session_id: leg_id.session_id,
        binding_id: leg_id.binding_id.clone(),
        status,
        observed_at: Some(server.observed_at.clone()),
        failed_reason: server.failed_reason,
    }
}

/// The entries of `key`'s legs that are in its aggregate, not switched off and holding a status,
/// each with that status.
fn live_servers<'a>(
    legs: &'a HashMap<LegId, Leg>,
    key: &'a McpBindingKey,
    binding_status: &'a BindingStatus,
) -> impl Iterator<Item = (&'a LegId, &'a LegServer, McpServerStatus)> {
    binding_status.legs.iter().flat_map(move |leg_id| {
        legs.get(leg_id)
            .into_iter()
            .flat_map(|leg| leg.servers.values())
            .filter(move |server| &server.binding_key == key && !server.is_switched_off)
            .filter_map(move |server| server.status.map(|status| (leg_id, server, status)))
    })
}

fn newest_tools(
    legs: &HashMap<LegId, Leg>,
    key: &McpBindingKey,
    binding: &BindingStatus,
    probe: Option<&ProbeReading>,
) -> Arc<[McpListedTool]> {
    // The stored instant is fixed-width UTC text, so its text order is its time order.
    live_servers(legs, key, binding)
        .filter_map(|(_, server, _)| server.tools.as_ref())
        .max_by(|one, other| one.observed_at.as_str().cmp(other.observed_at.as_str()))
        .map(|reading| Arc::clone(&reading.tools))
        .or_else(|| probe.map(|probe| Arc::clone(&probe.tools)))
        .unwrap_or_default()
}

/// The most severe status among `key`'s live legs, ties going to the newest, with its error text;
/// else the probe's newest reading; else `unknown`. `observed_at` is the newest live leg's, else
/// the probe's.
fn fold(
    legs: &HashMap<LegId, Leg>,
    key: &McpBindingKey,
    binding_status: &BindingStatus,
    probe: Option<&ProbeReading>,
) -> Fold {
    let mut deciding: Option<(usize, McpServerStatus, &LegServer)> = None;
    let mut newest: Option<&WireInstant> = None;
    for (_, server, status) in live_servers(legs, key, binding_status) {
        let rank = status.severity_rank();
        // The stored instant is fixed-width UTC text, so its text order is its time order.
        let is_newer = |held: &WireInstant| server.observed_at.as_str() > held.as_str();
        if newest.is_none_or(is_newer) {
            newest = Some(&server.observed_at);
        }
        if deciding.is_none_or(|(held_rank, _, held)| {
            rank < held_rank || (rank == held_rank && is_newer(&held.observed_at))
        }) {
            deciding = Some((rank, status, server));
        }
    }
    if let Some((_, status, server)) = deciding {
        return Fold {
            status,
            failure_text: server.failure_text.clone(),
            observed_at: newest.cloned(),
        };
    }
    match probe {
        Some(probe) => Fold {
            status: probe.status,
            failure_text: probe.failure_text.clone(),
            observed_at: Some(probe.observed_at.clone()),
        },
        None => Fold {
            status: McpServerStatus::Unknown,
            failure_text: None,
            observed_at: None,
        },
    }
}
