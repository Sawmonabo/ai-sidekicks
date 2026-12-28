//! MCP server status: each binding's status folded from the live legs that report it and the
//! machine probe's newest reading, the live notice each change sends on `mcp.subscribe`, and each
//! binding's first observation in this process, handed on to be recorded.

use std::sync::{Arc, Mutex};

use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::mcp::event::McpSubscribeEmission;
use sidekicks_contracts::mcp::governance::{
    McpServerStatusChangedNotice, McpServerStatusChangedType,
};
use sidekicks_contracts::mcp::server::inventory::McpServerLegStatus;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::redaction::sanitize_failure_reason;
use sidekicks_ipc::stream::latest_value::KeyedLatestValueOutlet;
use sidekicks_provider::driver::mcp_server::read::McpProbeReading;
use sidekicks_provider::driver::mcp_server::status::{
    McpListedTool, McpServerReading, McpServerStatusEmission, McpServerStatusUpdate,
};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::broadcast;

use self::legs::{ChangeOrigin, LegId, McpLegs, ObservationOutcome, StatusChange};
use self::notices::{McpNoticeBoard, McpNoticeKey, McpNoticeKind, McpNoticeOrigin};
use crate::binding::store::McpBindingKey;

mod legs;
pub mod machine_probe;
pub mod normalizer;
pub mod notices;

/// What one live leg of a session last read of one server it reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpSessionServerReading {
    binding: McpBindingKey,
    /// The server's name, as the session reports it.
    pub server_name: McpServerName,
    /// Its status, or that the provider switched the server off for the leg.
    pub reading: McpServerReading,
    /// The provider's words on why the server is not working, sanitized, where it failed or waits
    /// for a sign-in and gave any.
    pub failure_reason: Option<String>,
}

impl McpSessionServerReading {
    /// Whether the observation came from this exact declaration on this account or project.
    pub fn is_for(&self, binding: &McpServerBindingRef) -> bool {
        self.server_name == *binding.server_name() && self.binding == McpBindingKey::of(binding)
    }
}

/// A binding's status as the inventory reads it.
pub(crate) struct McpBindingStatusReading {
    /// The most severe status among the legs in the aggregate, else the machine probe's newest
    /// reading, else `unknown`.
    pub(crate) status: McpServerStatus,
    /// Each leg in the aggregate; a switched-off leg is not among them.
    pub(crate) legs: Vec<McpServerLegStatus>,
    /// When the newest leg in the aggregate, else the probe, observed it.
    pub(crate) observed_at: Option<WireInstant>,
    /// The server's tools in the newest list a live leg in the aggregate reported, else the
    /// machine probe's, shared with the register rather than copied; empty where none is held.
    pub(crate) tools: Arc<[McpListedTool]>,
    /// The text of the live leg or machine probe that decided a `failed` status.
    pub(crate) failure_text: Option<String>,
}

/// How many changed lists a session's server feed may fall behind before it reads its list again
/// at once, as it does on any lag.
const REPORTED_LISTS_HELD: usize = 64;

/// The one keeper of every binding's MCP status. Its state sits behind two locks, `legs` then
/// `first_observations`, neither held across an await: each call applies its change and sends its
/// notice synchronously, so a reader of the board sees changes in the order they were applied.
pub struct McpServerStatusTracker {
    legs: Mutex<McpLegs>,
    board: Arc<McpNoticeBoard>,
    /// Each binding a leg reports or the probe reads, for the drain to record; the drain keeps
    /// which bindings it has recorded, so one whose write failed is tried again at its next
    /// reading. `None` once the daemon's stop ended the drain. Locked after `legs`, never before.
    first_observations: Mutex<Option<KeyedLatestValueOutlet<McpBindingKey, McpServerBindingRef>>>,
    /// Each session whose process reported a changed list of its servers, whatever the names
    /// resolve to, so each open list of the session is read again.
    reported_lists: broadcast::Sender<SessionId>,
}

/// What one leg's producer reports through. A retired leg is remembered while any of its sinks is
/// open, so a late reading is ignored, and forgotten when its last sink drops, so memory stays
/// bounded by the legs that can still report.
pub(crate) struct McpLegStatusSink {
    tracker: Arc<McpServerStatusTracker>,
    leg: LegId,
}

impl McpServerStatusTracker {
    /// A tracker with no leg, sending its status notices on `board` and the ref of each binding a
    /// leg reports or the probe reads through `first_observations`, whose drain records it.
    pub fn new(
        board: Arc<McpNoticeBoard>,
        first_observations: KeyedLatestValueOutlet<McpBindingKey, McpServerBindingRef>,
    ) -> Self {
        Self {
            legs: Mutex::new(McpLegs::new()),
            board,
            first_observations: Mutex::new(Some(first_observations)),
            reported_lists: broadcast::Sender::new(REPORTED_LISTS_HELD),
        }
    }

    /// Notes that `session_id`'s process reported a changed list of its servers.
    pub fn note_reported_list(&self, session_id: SessionId) {
        // A send fails only when no feed follows, and then no list is owed.
        let _unheard = self.reported_lists.send(session_id);
    }

    /// A receiver of each session whose process reported a changed list of its servers from now
    /// on; one that lags has missed some.
    pub fn follow_reported_lists(&self) -> broadcast::Receiver<SessionId> {
        self.reported_lists.subscribe()
    }

    /// The board the tracker sends its status notices on, which a session's server feed follows.
    pub fn notice_board(&self) -> &Arc<McpNoticeBoard> {
        &self.board
    }

    /// Ends the first-observation drain once it has read what was sent before, whoever still
    /// holds the tracker; a binding first observed later is not recorded. The daemon's stop calls
    /// it before it waits for the drain.
    pub fn end_first_observations(&self) {
        lock(&self.first_observations).take();
    }

    /// Opens a sink for the leg `binding_id` of `session_id`, the one its producer reports
    /// through; a leg may hold several.
    pub(crate) fn open_leg(
        self: &Arc<Self>,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
    ) -> McpLegStatusSink {
        let leg = LegId {
            session_id,
            binding_id,
        };
        lock(&self.legs).open_sink(leg.clone());
        McpLegStatusSink {
            tracker: Arc::clone(self),
            leg,
        }
    }

    /// Applies one server's reading from a leg, `binding` being the effective binding the leg
    /// serves the server from. A changed tool list invalidates the inventory
    /// through the same notice. A reading for a retired leg changes nothing.
    fn observe(&self, binding: &McpServerBindingRef, update: McpServerStatusUpdate) {
        let observed_at = WireInstant::now();
        let mut legs = lock(&self.legs);
        let outcome = legs.observe(binding, update, observed_at);
        self.apply(outcome);
    }

    /// Retires the leg `binding_id` of `session_id`, at the end of its provider process: its
    /// servers leave the aggregate, each binding whose aggregate it was in sends `sessionEnded`,
    /// and what the leg reports later is ignored.
    pub(crate) fn retire_leg(&self, session_id: SessionId, binding_id: RuntimeBindingId) {
        let leg = LegId {
            session_id,
            binding_id,
        };
        let mut legs = lock(&self.legs);
        for change in legs.retire(&leg) {
            self.send(change);
        }
    }

    /// Store and prune one provider's observations together so an older read
    /// cannot bring back a removed source. Switch-off keeps the last report.
    pub(crate) fn record_probes(
        &self,
        provider: &ProviderId,
        readings: impl Iterator<Item = McpProbeReading>,
        current: impl FnOnce() -> bool,
        retain: impl Fn(&McpBindingKey, Option<&ProviderAccountId>) -> bool,
    ) {
        let observed_at = WireInstant::now();
        let mut legs = lock(&self.legs);
        if !current() {
            return;
        }
        for reading in readings {
            if let McpServerReading::Observed(status) = reading.reading {
                let outcome = legs.record_probe(
                    &reading.binding,
                    reading.managed_account,
                    status,
                    reading.failure_text,
                    reading.tools,
                    observed_at.clone(),
                );
                self.apply(outcome);
            }
        }
        legs.forget_probes_of(provider, retain);
    }

    /// The live observations for reconnect, independent of the selected account.
    pub(crate) fn reading(&self, binding: &McpBindingKey) -> McpBindingStatusReading {
        lock(&self.legs).reading(binding, None)
    }

    /// Read the selected declaration's fallback even on a superseded page read.
    /// Only the current inventory can change what retiring live legs fall back to.
    pub(crate) fn inventory_reading(
        &self,
        key: &McpBindingKey,
        account: Option<&ProviderAccountId>,
        current: impl FnOnce() -> bool,
    ) -> McpBindingStatusReading {
        let mut legs = lock(&self.legs);
        if let Some(account) = account
            && current()
            && let Some(change) = legs.select_probe(key, account)
        {
            self.send(change);
        }
        legs.reading(key, account)
    }

    /// What each live leg of `session_id` last read of each server it reports, by the server's
    /// name: its status, or that the provider switched the server off for the leg, with the
    /// provider's words on why a server that failed or waits for a sign-in is not working.
    pub fn session_server_readings(&self, session_id: SessionId) -> Vec<McpSessionServerReading> {
        lock(&self.legs)
            .session_server_readings(session_id)
            .into_iter()
            .map(|(server_name, binding, reading, failure_text)| {
                let is_not_working = matches!(
                    reading,
                    McpServerReading::Observed(
                        McpServerStatus::Failed | McpServerStatus::NeedsAuth
                    )
                );
                McpSessionServerReading {
                    binding,
                    server_name,
                    reading,
                    failure_reason: failure_text
                        .filter(|_| is_not_working)
                        .map(|text| sanitize_failure_reason(&text, ERROR_MESSAGE_MAX_LEN)),
                }
            })
            .collect()
    }

    /// Hands the reading's binding to the drain and sends its changes; called under the state
    /// lock, so notices leave in the order their changes were applied.
    fn apply(&self, outcome: ObservationOutcome) {
        if let Some(binding) = outcome.observed_binding
            && let Some(first_observations) = lock(&self.first_observations).as_ref()
        {
            first_observations.send(McpBindingKey::of(&binding), binding);
        }
        for change in outcome.changes {
            self.send(change);
        }
    }

    /// Sends `change` as its status notice; called under the state lock, so notices leave in the
    /// order their changes were applied. The failure reason is the deciding source's text,
    /// sanitized, and only on a `failed` status.
    fn send(&self, change: StatusChange) {
        let StatusChange {
            binding_key,
            origin,
            previous_status,
            status,
            failure_text,
        } = change;
        let provider = binding_key.provider.clone();
        let server_name = binding_key.server_name.clone();
        let scope = binding_key.scope;
        let server_binding_id = binding_key.server_binding_id();
        let failure_reason = failure_text
            .filter(|_| status == McpServerStatus::Failed)
            .map(|text| sanitize_failure_reason(&text, ERROR_MESSAGE_MAX_LEN));
        let notice_type = McpServerStatusChangedType::Value;
        let (notice, notice_origin) = match origin {
            ChangeOrigin::SessionFeed { leg, observed_at } => (
                McpServerStatusChangedNotice::SessionFeed {
                    notice_type,
                    provider,
                    scope,
                    server_name,
                    server_binding_id,
                    previous_status,
                    status,
                    failure_reason,
                    session_id: leg.session_id,
                    binding_id: leg.binding_id.clone(),
                    observed_at,
                },
                McpNoticeOrigin::Leg {
                    session_id: leg.session_id,
                    binding_id: leg.binding_id,
                },
            ),
            ChangeOrigin::SessionEnded(leg) => (
                McpServerStatusChangedNotice::SessionEnded {
                    notice_type,
                    provider,
                    scope,
                    server_name,
                    server_binding_id,
                    previous_status,
                    status,
                    failure_reason,
                    session_id: leg.session_id,
                    binding_id: leg.binding_id.clone(),
                },
                McpNoticeOrigin::Leg {
                    session_id: leg.session_id,
                    binding_id: leg.binding_id,
                },
            ),
            ChangeOrigin::MachineProbe => (
                McpServerStatusChangedNotice::MachineProbe {
                    notice_type,
                    provider,
                    scope,
                    server_name,
                    server_binding_id,
                    previous_status,
                    status,
                    failure_reason,
                    session_id: None,
                    binding_id: None,
                },
                McpNoticeOrigin::Probe,
            ),
        };
        let key = McpNoticeKey {
            kind: McpNoticeKind::Status,
            binding: binding_key,
            origin: notice_origin,
        };
        self.board
            .send(&key, &McpSubscribeEmission::StatusChanged(notice));
    }
}

impl McpLegStatusSink {
    /// Applies a driver's emission for this leg, `binding` being the effective binding the leg
    /// serves the server from.
    pub(crate) fn observe(
        &self,
        binding: &McpServerBindingRef,
        emission: McpServerStatusEmission,
        failed_reason: Option<sidekicks_contracts::mcp::server::inventory::McpServerFailedReason>,
    ) {
        let mut update =
            McpServerStatusUpdate::new(self.leg.session_id, self.leg.binding_id.clone(), emission);
        update.failed_reason = failed_reason;
        self.tracker.observe(binding, update);
    }
}

impl Drop for McpLegStatusSink {
    fn drop(&mut self) {
        lock(&self.tracker.legs).close_sink(&self.leg);
    }
}

/// A tracker over a fresh board, with a feed reading the board's notices and the feed its first
/// observations go to, which the caller keeps open so the tracker can hand bindings to it.
#[cfg(any(test, feature = "test-support"))]
pub async fn open_test_tracker() -> (
    Arc<McpServerStatusTracker>,
    impl sidekicks_ipc::stream::feed::Feed<Emission = McpSubscribeEmission>,
    impl sidekicks_ipc::stream::feed::Feed<Emission = McpServerBindingRef>,
) {
    use sidekicks_ipc::stream::latest_value::KeyedLatestValueFeed;

    let board = Arc::new(McpNoticeBoard::default());
    let subscriber = board.follow().await.expect("the board's follow succeeds");
    let mut first_observations = None;
    let first_observation_feed = KeyedLatestValueFeed::open(|outlet| {
        first_observations = Some(outlet);
        std::future::ready(Ok(|| {}))
    })
    .await
    .expect("the follow succeeds");
    let tracker = Arc::new(McpServerStatusTracker::new(
        board,
        first_observations.expect("the follow kept the outlet"),
    ));
    (tracker, subscriber, first_observation_feed)
}
