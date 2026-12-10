//! The permission mode a live Claude Code process runs in, as the daemon's own sends set it and as
//! Claude Code reports it, so a report the daemon's own send caused is told apart from a mode
//! changed in Claude Code itself, which is handed to the daemon to follow.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use serde_json::{Map, Value};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::params_and_results::ProviderReportedLevel;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, OnceReportedDiagnostics,
};
use sidekicks_provider::port::session_level_follower::SessionLevelFollower;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::watch;

use crate::DESCRIPTOR;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::permission_level::claude_level_of_mode;
use crate::session::transport::control::ClaudePermissionMode;

/// One live process's permission mode: the mode it runs, last acknowledged; the daemon's
/// `set_permission_mode` sends in flight, counted per mode; and Claude Code's newest report.
pub(crate) struct ClaudePermissionModeRecord {
    sends: Mutex<ClaudePermissionModeSends>,
    newest_report: watch::Sender<Option<ClaudePermissionMode>>,
    // The unknown mode words already logged on this process's connection.
    unknown_reports: Mutex<OnceReportedDiagnostics>,
}

// The mode the process runs and the daemon's sends not yet settled, behind one lock.
struct ClaudePermissionModeSends {
    running: ClaudePermissionMode,
    in_flight: HashMap<ClaudePermissionMode, usize>,
}

/// One `set_permission_mode` send in flight, settled once: by [`Self::acknowledge`] on Claude
/// Code's success reply, else when dropped.
pub(crate) struct ClaudePermissionModeSend<'a> {
    record: &'a ClaudePermissionModeRecord,
    mode: ClaudePermissionMode,
    is_settled: bool,
}

impl ClaudePermissionModeRecord {
    /// The record of a process started in `running`, with no report yet.
    pub(crate) fn new(running: ClaudePermissionMode) -> Self {
        Self {
            sends: Mutex::new(ClaudePermissionModeSends {
                running,
                in_flight: HashMap::new(),
            }),
            newest_report: watch::Sender::new(None),
            unknown_reports: Mutex::default(),
        }
    }

    /// Counts a `set_permission_mode` to `mode` in flight until the guard settles: acknowledged,
    /// `mode` becomes the mode the process runs; dropped, as on a failed send, it only settles.
    pub(crate) fn begin_send(&self, mode: ClaudePermissionMode) -> ClaudePermissionModeSend<'_> {
        *lock(&self.sends).in_flight.entry(mode).or_default() += 1;
        ClaudePermissionModeSend {
            record: self,
            mode,
            is_settled: false,
        }
    }

    /// Takes the mode word Claude Code reported on a `raw_wire_type` frame as its newest report,
    /// storing it and awaiting nothing. A word that names no mode is never taken as one and is
    /// logged once per connection against `provider_account_id`.
    pub(crate) fn note_report(
        &self,
        word: &str,
        raw_wire_type: &str,
        provider_account_id: &ProviderAccountId,
    ) {
        match word.parse::<ClaudePermissionMode>() {
            Ok(mode) => {
                self.newest_report.send_replace(Some(mode));
            }
            Err(_) => {
                lock(&self.unknown_reports).report(&DriverDiagnosticRecord {
                    provider: DESCRIPTOR.provider_id(),
                    provider_account_id: Some(provider_account_id.clone()),
                    kind: DriverDiagnosticKind::PermissionModeUnknown,
                    raw_wire_type: Some(raw_wire_type.to_owned()),
                    disposition_reason: "Claude Code reported a permission mode the driver does \
                                         not know, so it is not taken as a mode"
                        .to_owned(),
                    details: Map::from_iter([("permissionMode".to_owned(), Value::from(word))]),
                });
            }
        }
    }

    /// The mode the process runs, as last acknowledged or followed.
    pub(crate) fn running(&self) -> ClaudePermissionMode {
        lock(&self.sends).running
    }

    /// Takes `mode`, which Claude Code reported running and the daemon followed, as the mode the
    /// process runs, so that report no longer reads as Claude Code's own.
    pub(crate) fn adopt_report(&self, mode: ClaudePermissionMode) {
        lock(&self.sends).running = mode;
    }

    /// A receiver woken on each of Claude Code's reports, which ends once the record drops.
    pub(crate) fn report_changes(&self) -> watch::Receiver<Option<ClaudePermissionMode>> {
        self.newest_report.subscribe()
    }

    /// The mode Claude Code last reported, whoever caused it; `None` before any report.
    pub(crate) fn newest_report(&self) -> Option<ClaudePermissionMode> {
        *self.newest_report.borrow()
    }

    /// The level and session mode Claude Code's newest report moved the session to, when Claude
    /// Code itself moved it: `None` with no report, or while the report equals the mode the
    /// process runs or a mode the daemon's own send has in flight, since that report is the
    /// daemon's own.
    pub(crate) fn reported_level(&self) -> Option<ProviderReportedLevel> {
        let reported = self.newest_report()?;
        let sends = lock(&self.sends);
        if reported == sends.running || sends.in_flight.contains_key(&reported) {
            return None;
        }
        drop(sends);
        let (level, session_mode) = claude_level_of_mode(reported);
        Some(ProviderReportedLevel {
            level,
            session_mode,
        })
    }

    // Settles one send of `mode`, which becomes the mode the process runs when acknowledged. A
    // failed send wakes the follow on the report it held, which no longer reads as the daemon's.
    fn settle(&self, mode: ClaudePermissionMode, is_acknowledged: bool) {
        let mut sends = lock(&self.sends);
        if is_acknowledged {
            sends.running = mode;
        }
        if let Some(count) = sends.in_flight.get_mut(&mode) {
            *count -= 1;
            if *count == 0 {
                sends.in_flight.remove(&mode);
            }
        }
        drop(sends);
        if !is_acknowledged {
            self.newest_report
                .send_if_modified(|report| report.is_some());
        }
    }
}

/// Hands each of `session_id`'s reports that reads as Claude Code's own to the registered
/// follower, until `record` drops at the process's close; with no follower registered the report
/// is dropped, and a failed follow is logged. Holds the record weakly, so it never keeps it alive.
pub(crate) async fn follow_claude_reported_levels(
    record: Weak<ClaudePermissionModeRecord>,
    mut reports: watch::Receiver<Option<ClaudePermissionMode>>,
    session_id: SessionId,
    followers: Arc<PortRegistration<Arc<dyn SessionLevelFollower>>>,
) {
    while reports.changed().await.is_ok() {
        let Some(record) = record.upgrade() else {
            break;
        };
        // A report the daemon's own send explains is not followed.
        if record.reported_level().is_none() {
            continue;
        }
        drop(record);
        let Some(follower) = followers.port().cloned() else {
            continue;
        };
        if let Err(error) = follower.follow_reported_level(session_id).await {
            record_unheard_claude_failure(
                DriverDiagnosticKind::DeliveryDispatchFailed,
                Some(session_id),
                "the follow of a reported level",
                error.as_ref(),
            );
        }
    }
}

impl ClaudePermissionModeSend<'_> {
    /// Settles the send as taken: its mode is the mode the process runs from now.
    pub(crate) fn acknowledge(mut self) {
        self.is_settled = true;
        self.record.settle(self.mode, true);
    }
}

impl Drop for ClaudePermissionModeSend<'_> {
    fn drop(&mut self) {
        if !self.is_settled {
            self.record.settle(self.mode, false);
        }
    }
}
