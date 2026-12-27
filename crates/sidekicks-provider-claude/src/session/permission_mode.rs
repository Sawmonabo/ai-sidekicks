//! The permission mode a live Claude Code process runs in, as the daemon's own sends set it and as
//! Claude Code reports it, so a report the daemon's own send caused is told apart from a mode
//! changed in Claude Code itself, which is handed to the daemon to follow.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, OnceReportedDiagnostics,
};
use sidekicks_provider::driver::session_control::{
    PermissionCheck, UpdateSessionModeParams, permission_level_not_offered,
};
use sidekicks_provider::port::session_level_follower::SessionLevelFollower;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::watch;

use crate::DESCRIPTOR;
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::permission_level::{claude_level_of_mode, claude_permission_mode_for_session};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{ClaudeControlRequest, ClaudePermissionMode};
use crate::session::transport::inbound::ClaudeControlAnswer;

/// Claude Code can answer success while applying a different mode. A host without
/// a payload can acknowledge ordinary changes, but cannot confirm entering or leaving Auto.
/// Returns the verified reply, or no confirmation if the reported mode conflicts.
/// Fails when the request fails.
async fn set_permission_mode(
    channel: &dyn ClaudeProcessChannel,
    mode: ClaudePermissionMode,
    may_be_auto: bool,
) -> Result<Option<ClaudeControlAnswer>, ClaudeSessionError> {
    let mut answer = channel
        .send_control_request(ClaudeControlRequest::SetPermissionMode { mode })
        .await?;
    let response = match answer.response.as_deref() {
        Some(raw) => match serde_json::from_str::<Map<String, Value>>(raw.get()) {
            Ok(object) => Some(object),
            Err(_) => return Ok(None),
        },
        None => None,
    };
    if let Some(applied) = response.as_ref().and_then(|reply| reply.get("mode")) {
        let reported = applied
            .as_str()
            .and_then(|word| word.parse::<ClaudePermissionMode>().ok());
        return Ok((reported == Some(mode)).then_some(answer));
    }
    // A missing mode cannot supersede any status seen during the request.
    answer.permission_reports = None;
    Ok((!may_be_auto && mode != ClaudePermissionMode::Auto).then_some(answer))
}

impl LiveClaudeSession {
    /// Return the prior mode on confirmation, or no mode on a conflicting answer.
    /// Keep the original send in flight through any rollback so its report cannot
    /// be mistaken for a change initiated in Claude Code.
    pub(super) async fn move_permission_mode(
        &self,
        mode: ClaudePermissionMode,
        reported_auto: bool,
    ) -> Result<Option<ClaudePermissionMode>, ClaudeSessionError> {
        let mut send = self.permission_mode.begin_send(mode);
        let before = self.permission_mode.running();
        let applied = send
            .request(
                &*self.channel,
                reported_auto || before == ClaudePermissionMode::Auto,
            )
            .await;
        if matches!(
            applied,
            Ok(false) | Err(ClaudeSessionError::Unanswered { .. })
        ) {
            settle_partial_move(self, Some(before), false).await;
        }
        if applied? {
            send.acknowledge();
            Ok(Some(before))
        } else {
            Ok(None)
        }
    }

    /// Moves the session between Build and Plan from its next turn: Plan is Claude Code's `plan`
    /// mode and Build its level's own mode, stored once Claude Code takes it. A move that follows
    /// a mode Claude Code reported running sends nothing and takes that mode as the one the
    /// process runs, the level unchanged. Refused `session.mode.notOffered` in Claude Code's words
    /// when it refuses the mode; fails as the request fails.
    pub(crate) async fn update_session_mode(
        &self,
        params: &UpdateSessionModeParams,
    ) -> Result<(), DriverError> {
        let mode = params.mode;
        let level = lock(&self.settings)
            .execution_posture
            .as_ref()
            .map(ExecutionPosture::permission_level);
        let permission_mode = claude_permission_mode_for_session(mode, level);
        if permission_mode == ClaudePermissionMode::Auto
            && (!self
                .offers_reviewed(&self.admitted_provider_account_id())
                .await
                || !params
                    .check
                    .as_ref()
                    .is_some_and(|check| check.matches_level(PermissionLevel::Reviewed)))
        {
            return Err(permission_level_not_offered(PermissionLevel::Reviewed).into());
        }
        self.verify_permission(params.check.as_ref()).await?;
        if params.is_provider_reported {
            self.permission_mode.adopt_report(permission_mode)?;
            lock(&self.settings).session_mode = mode;
            return Ok(());
        }
        match self.move_permission_mode(permission_mode, false).await {
            Ok(Some(_)) => {}
            Err(error) if error.unsupported_control().is_some() => return Err(error.into()),
            Ok(None) | Err(ClaudeSessionError::ControlRequestRefused { .. })
                if permission_mode == ClaudePermissionMode::Auto =>
            {
                return Err(permission_level_not_offered(PermissionLevel::Reviewed).into());
            }
            Ok(None) => {
                return Err(DomainError::new(
                    "Claude Code could not apply this permission mode.",
                    RefusalCode::SessionModeNotOffered,
                )
                .into());
            }
            Err(error) => {
                return Err(
                    match error.into_refusal_as(
                        RefusalCode::SessionModeNotOffered,
                        "Claude Code refused the mode",
                    ) {
                        Ok(refusal) => DriverError::from(refusal),
                        Err(error) => error.into(),
                    },
                );
            }
        }
        lock(&self.settings).session_mode = mode;
        Ok(())
    }
}

/// Confirm a safe rollback of a partial permission move. An uncertain mode or
/// rules reply blocks the next turn until relaunch.
pub(super) async fn settle_partial_move(
    live: &LiveClaudeSession,
    mode_before: Option<ClaudePermissionMode>,
    are_rules_unsettled: bool,
) {
    let is_mode_back = match mode_before {
        None => true,
        // Restoration of Auto needs a fresh capability decision.
        Some(ClaudePermissionMode::Auto) => false,
        Some(mode) => match live.permission_mode.apply(&*live.channel, mode, true).await {
            Ok(applied) => applied,
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "the permission mode's send back after a failed change",
                    &error,
                );
                false
            }
        },
    };
    if are_rules_unsettled || !is_mode_back {
        live.launch_held.require_relaunch_before_next_turn();
    }
}

/// One live process's permission mode: the mode it runs, last acknowledged; the daemon's
/// `set_permission_mode` sends in flight, counted per mode; and Claude Code's newest report.
pub(crate) struct ClaudePermissionModeRecord {
    login: Option<LaunchLogin>,
    sends: Mutex<ClaudePermissionModeSends>,
    newest_report: watch::Sender<Option<ClaudePermissionMode>>,
    // The unknown mode words already logged on this process's connection.
    unknown_reports: Mutex<OnceReportedDiagnostics>,
}

// The credential captured before launch owns this process's Auto declaration and quota.
struct LaunchLogin {
    account: ProviderAccountId,
    generation: CredentialGeneration,
    accounts: Weak<dyn ProviderAccountReader>,
}

// The mode the process runs and the daemon's sends not yet settled, behind one lock.
struct ClaudePermissionModeSends {
    running: ClaudePermissionMode,
    in_flight: HashMap<ClaudePermissionMode, usize>,
    // Calls opened under one uninterrupted mode. Repeating that status is harmless.
    callbacks: watch::Sender<()>,
    unknown: bool,
    // A process already running at Ask can owe a move even without a mode notification.
    owes_ask: bool,
}

/// One `set_permission_mode` send in flight, settled once: by [`Self::acknowledge`] on Claude
/// Code's success reply, else when dropped.
pub(crate) struct ClaudePermissionModeSend<'a> {
    record: &'a ClaudePermissionModeRecord,
    mode: ClaudePermissionMode,
    reports: watch::Receiver<Option<ClaudePermissionMode>>,
    is_settled: bool,
}

impl ClaudePermissionModeRecord {
    /// The record of a process started in `running`, with no report yet.
    pub(crate) fn new(running: ClaudePermissionMode) -> Self {
        Self {
            login: None,
            sends: Mutex::new(ClaudePermissionModeSends {
                running,
                in_flight: HashMap::new(),
                callbacks: watch::Sender::new(()),
                unknown: false,
                owes_ask: false,
            }),
            newest_report: watch::Sender::new(None),
            unknown_reports: Mutex::default(),
        }
    }

    /// Capture before reading the launch credential. A failed read leaves Auto unavailable.
    pub(crate) async fn bind_login(
        &mut self,
        accounts: &PortRegistration<Arc<dyn ProviderAccountReader>>,
        account: &ProviderAccountId,
    ) {
        if let Some(accounts) = accounts.port()
            && let Ok(generation) = accounts.read_credential_generation(account.clone()).await
        {
            self.login = Some(LaunchLogin {
                account: account.clone(),
                generation,
                accounts: Arc::downgrade(accounts),
            });
        }
    }

    /// The generation bound before reading the launch credential. Output for a
    /// different account cannot borrow this process's generation.
    pub(crate) fn launch_generation(
        &self,
        account: &ProviderAccountId,
    ) -> Option<CredentialGeneration> {
        self.login
            .as_ref()
            .filter(|login| &login.account == account)
            .map(|login| login.generation)
    }

    /// A sign-in on the same account still requires a new initialization.
    pub(crate) async fn current_login(&self, account: &ProviderAccountId) -> bool {
        let Some(login) = &self.login else {
            return false;
        };
        let Some(accounts) = login.accounts.upgrade() else {
            return false;
        };
        &login.account == account
            && accounts
                .read_credential_generation(account.clone())
                .await
                .is_ok_and(|generation| generation == login.generation)
    }

    /// Apply a launch or restoration mode. A rejected or unanswered send leaves
    /// the caller responsible for abandoning the launch or requiring a relaunch.
    pub(super) async fn apply(
        &self,
        channel: &dyn ClaudeProcessChannel,
        mode: ClaudePermissionMode,
        may_be_auto: bool,
    ) -> Result<bool, ClaudeSessionError> {
        let mut send = self.begin_send(mode);
        let applied = send.request(channel, may_be_auto).await?;
        if applied {
            send.acknowledge();
        }
        Ok(applied)
    }

    /// Counts a `set_permission_mode` to `mode` in flight until the guard settles: acknowledged,
    /// `mode` becomes the mode the process runs; dropped, as on a failed send, it only settles.
    pub(crate) fn begin_send(&self, mode: ClaudePermissionMode) -> ClaudePermissionModeSend<'_> {
        let mut sends = lock(&self.sends);
        sends.callbacks.send_replace(());
        *sends.in_flight.entry(mode).or_default() += 1;
        ClaudePermissionModeSend {
            record: self,
            mode,
            reports: self.report_changes(),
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
                // Serialize a status with the acknowledgment's watch comparison and update.
                let mut sends = lock(&self.sends);
                sends.unknown = false;
                if mode != sends.running {
                    sends.callbacks.send_replace(());
                }
                self.newest_report.send_replace(Some(mode));
            }
            Err(_) => {
                {
                    let mut sends = lock(&self.sends);
                    sends.callbacks.send_replace(());
                    sends.unknown = true;
                    // An earlier reply cannot restore coverage. Keep the last
                    // recognized mode for the process's existing Auto fence.
                    self.newest_report.send_modify(|_| {});
                }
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

    /// A pending send can hide its own report from the level follower. Only
    /// a settled mode can authorize a callback, until the first transition.
    pub(crate) fn callback_mode(&self) -> Option<(ClaudePermissionMode, watch::Receiver<()>)> {
        let sends = lock(&self.sends);
        if sends.unknown
            || sends.owes_ask
            || !sends.in_flight.is_empty()
            || self
                .newest_report()
                .is_some_and(|reported| reported != sends.running)
        {
            return None;
        }
        Some((sends.running, sends.callbacks.subscribe()))
    }

    /// Takes `mode`, which Claude Code reported running and the daemon followed, as the mode the
    /// process runs. Refuses a superseded report, keeping the observation held through adoption.
    pub(crate) fn adopt_report(&self, mode: ClaudePermissionMode) -> Result<(), DriverError> {
        let mut sends = lock(&self.sends);
        let latest = self.newest_report();
        if sends.owes_ask {
            if mode != sends.running {
                return Err(PermissionCheck::expired().into());
            }
        } else if latest != Some(mode)
            || sends.running == mode
            || sends.in_flight.contains_key(&mode)
        {
            return Err(PermissionCheck::expired().into());
        }
        sends.running = mode;
        sends.owes_ask = false;
        // A status can arrive before the first follow publishes the startup reduction.
        // Now that Ask has been taken, the follower can act on the status itself.
        if latest.is_some_and(|reported| reported != mode) {
            self.newest_report.send_modify(|_| {});
        }
        Ok(())
    }

    /// Publish the temporary startup level through the ordinary follow, including in
    /// Plan where the process itself stays in plan mode.
    pub(crate) fn owe_ask(&self) {
        let mut sends = lock(&self.sends);
        sends.callbacks.send_replace(());
        sends.owes_ask = true;
        self.newest_report.send_modify(|_| {});
    }

    /// A receiver woken on each of Claude Code's reports, which ends once the record drops.
    pub(crate) fn report_changes(&self) -> watch::Receiver<Option<ClaudePermissionMode>> {
        self.newest_report.subscribe()
    }

    /// The mode Claude Code last reported, whoever caused it; `None` before any report.
    pub(crate) fn newest_report(&self) -> Option<ClaudePermissionMode> {
        *self.newest_report.borrow()
    }

    /// A native move to Auto cannot run a new frame until it has been accepted.
    pub(crate) fn has_unapproved_auto(&self) -> bool {
        let sends = lock(&self.sends);
        sends.running != ClaudePermissionMode::Auto
            && self.newest_report() == Some(ClaudePermissionMode::Auto)
    }

    /// The level and session mode Claude Code's newest report moved the session to, when Claude
    /// Code itself moved it: `None` with no report, or while the report equals the mode the
    /// process runs or a mode the daemon's own send has in flight, since that report is the
    /// daemon's own.
    pub(crate) fn reported_level(&self) -> Option<(Option<PermissionLevel>, SessionMode)> {
        let sends = lock(&self.sends);
        if sends.owes_ask {
            let (_, mode) = claude_level_of_mode(sends.running);
            return Some((Some(PermissionLevel::Ask), mode));
        }
        let reported = self.newest_report()?;
        if reported == sends.running || sends.in_flight.contains_key(&reported) {
            return None;
        }
        drop(sends);
        Some(claude_level_of_mode(reported))
    }

    // Settles one send of `mode`, which becomes the mode the process runs when acknowledged. A
    // failed send wakes the follow on the report it held, which no longer reads as the daemon's.
    fn settle(
        &self,
        mode: ClaudePermissionMode,
        receipt: Option<&watch::Receiver<Option<ClaudePermissionMode>>>,
    ) {
        let mut sends = lock(&self.sends);
        if let Some(count) = sends.in_flight.get_mut(&mode) {
            *count -= 1;
            if *count == 0 {
                sends.in_flight.remove(&mode);
            }
        }
        if let Some(reports) = receipt {
            sends.running = mode;
            sends.owes_ask = false;
            // A later status can repeat an earlier value. Compare the watch position
            // under the same lock as note_report, then wake even if the follower
            // already saw that status while the previous mode was still running.
            let has_newer = reports.has_changed().unwrap_or(true);
            self.newest_report.send_modify(|report| {
                if !has_newer {
                    sends.unknown = false;
                    *report = Some(mode);
                }
            });
        } else {
            // Only a report of this send's own mode was hidden. A failed correction
            // of a different mode must not enqueue itself again.
            self.newest_report
                .send_if_modified(|report| *report == Some(mode));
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
    /// Verify this send's reply and retain its place among status reports.
    /// A refused or unanswered request leaves the send held through recovery.
    async fn request(
        &mut self,
        channel: &dyn ClaudeProcessChannel,
        may_be_auto: bool,
    ) -> Result<bool, ClaudeSessionError> {
        let may_be_auto =
            may_be_auto || self.record.newest_report() == Some(ClaudePermissionMode::Auto);
        let Some(answer) = set_permission_mode(channel, self.mode, may_be_auto).await? else {
            return Ok(false);
        };
        if let Some(reports) = answer.permission_reports {
            self.reports = reports;
        }
        Ok(true)
    }

    /// Settles the send as taken: its mode is the mode the process runs from now.
    pub(crate) fn acknowledge(mut self) {
        self.is_settled = true;
        self.record.settle(self.mode, Some(&self.reports));
    }
}

impl Drop for ClaudePermissionModeSend<'_> {
    fn drop(&mut self) {
        if !self.is_settled {
            self.record.settle(self.mode, None);
        }
    }
}
