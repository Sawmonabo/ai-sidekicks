//! What each live Claude session declared, and what is read from it: the provider's command and
//! skill surface from `system/init`, and its output-speed state from the `initialize` reply,
//! replaced by each later `system/init` that reports one and settled once per run when the run's
//! own handshake arrives. A session at rest has its commands and agents read afresh, concurrent
//! reads of one session on one account offering the same helpers sharing one process and nothing
//! kept once it settles.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use serde_json::Value;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::declared_output_speed::{DeclaredOutputSpeed, read_declared_output_speed};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::BindingReports;
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::session::state::ClaudeHeldHandshake;
use crate::session::transport::declarations::{
    ClaudeFastModeDeclaration, ClaudeHandshakeDeclaration,
};
use crate::spawn::launch::session_listing::ClaudeSessionListing;

pub(crate) mod commands;

// One resting listing read as it starts, before it is shared: the folder and environment it
// reads, then the process.
type ClaudeRestingListingStart = BoxFuture<'static, Result<ClaudeSessionListing, DriverError>>;

// One read of a resting session's listing, which every concurrent read of the session offering the
// same helpers awaits; its failure, answered as a start's, is shared, so it is held behind an
// `Arc`.
type ClaudeRestingListingRead =
    Shared<BoxFuture<'static, Result<ClaudeSessionListing, Arc<DriverError>>>>;

// User commands depend on the payer, while project commands follow the session's
// current working folder (which can change between worktrees).
type ClaudeRestingReadKey = (SessionId, ProviderAccountId, PathBuf);

// One resting listing read in flight and the helpers its process was offered, which its agents
// answer, so only a read offering the same helpers joins it.
struct ClaudeRestingListingFlight {
    offered_helpers: Vec<SubagentDefinition>,
    read: ClaudeRestingListingRead,
}

/// A run whose output speed settled on its process's handshake, with the state the process declared
/// it runs at; the run engine compares it with the level the run carried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeSettledOutputSpeed {
    /// The run.
    pub(crate) run_id: RunId,
    /// The state the process runs it at.
    pub(crate) state: ProviderOutputSpeedState,
}

// One session's latest fast-mode reading, stamped with the provider session it was read under;
// `None` where the provider reported no state or one the contract's bounds refuse.
struct ClaudeHeldFastMode {
    provider_session_id: String,
    state: Option<ProviderOutputSpeedState>,
}

// The run whose output speed settles on its session's next handshake, stamped likewise.
struct ClaudeUnsettledRun {
    provider_session_id: String,
    run_id: RunId,
}

// What one live session declared.
#[derive(Default)]
struct ClaudeSessionDeclarations {
    handshake: Option<ClaudeHeldHandshake>,
    fast_mode: Option<ClaudeHeldFastMode>,
    unsettled_run: Option<ClaudeUnsettledRun>,
}

/// Holds each live session's handshake declaration, its latest fast-mode declaration and the run
/// whose output speed has yet to settle, never persisted: each stamped with the provider session
/// id it was read under and discarded with the session. Its lock is never held across an await.
pub(crate) struct ClaudeHandshakeRegister {
    binding_reports: BindingReports,
    sessions: Mutex<HashMap<SessionId, ClaudeSessionDeclarations>>,
    // Each resting session's listing reads in flight on each account, each gone once it settles.
    resting_reads: Arc<Mutex<HashMap<ClaudeRestingReadKey, Vec<ClaudeRestingListingFlight>>>>,
}

impl ClaudeHandshakeRegister {
    /// Tracks the live declarations that wake each session's agent readers.
    pub(crate) fn new(binding_reports: BindingReports) -> Self {
        Self {
            binding_reports,
            sessions: Mutex::default(),
            resting_reads: Arc::default(),
        }
    }

    /// Wakes the session's agent readers after a settings reply or speed report.
    pub(crate) fn binding_changed(&self, session_id: SessionId) {
        if let Some(reports) = self.binding_reports.port() {
            reports.binding_changed(session_id);
        }
    }

    /// Records one `system/init` declaration; the last wins, since the surface can change mid-run.
    /// A declaration reporting a fast-mode state replaces the held one; one reporting none keeps
    /// it. Answers the armed run's settled output speed, since the handshake of the turn the run
    /// started means whatever level it applied has taken effect.
    pub(crate) fn observe_handshake_declaration(
        &self,
        session_id: SessionId,
        provider_session_id: &str,
        declaration: ClaudeHandshakeDeclaration,
    ) -> Option<ClaudeSettledOutputSpeed> {
        if declaration.fast_mode.fast_mode_state.is_some() {
            self.hold_fast_mode(session_id, provider_session_id, &declaration.fast_mode);
        }
        lock(&self.sessions)
            .entry(session_id)
            .or_default()
            .handshake = Some(ClaudeHeldHandshake {
            provider_session_id: provider_session_id.to_owned(),
            declaration,
        });
        self.settle_run_output_speed(session_id, provider_session_id)
    }

    /// Marks `run_id` as the run whose output speed settles on this process's next handshake; armed
    /// before the run's turn is written.
    pub(crate) fn arm_run_output_speed(
        &self,
        session_id: SessionId,
        provider_session_id: &str,
        run_id: RunId,
    ) {
        lock(&self.sessions)
            .entry(session_id)
            .or_default()
            .unsettled_run = Some(ClaudeUnsettledRun {
            provider_session_id: provider_session_id.to_owned(),
            run_id,
        });
    }

    /// Drops the armed run without a report: its turn was never written.
    pub(crate) fn disarm_run_output_speed(&self, session_id: SessionId) {
        if let Some(declarations) = lock(&self.sessions).get_mut(&session_id) {
            declarations.unsettled_run = None;
        }
    }

    /// Settles the armed run once, disarming it: answers the state the process holds, or `None`
    /// for another process's run, no armed run, or a process that never declared a state.
    pub(crate) fn settle_run_output_speed(
        &self,
        session_id: SessionId,
        provider_session_id: &str,
    ) -> Option<ClaudeSettledOutputSpeed> {
        let mut sessions = lock(&self.sessions);
        let declarations = sessions.get_mut(&session_id)?;
        if declarations
            .unsettled_run
            .as_ref()
            .is_none_or(|unsettled| unsettled.provider_session_id != provider_session_id)
        {
            return None;
        }
        let unsettled = declarations.unsettled_run.take()?;
        let state = held_state(declarations.fast_mode.as_ref(), provider_session_id)?;
        Some(ClaudeSettledOutputSpeed {
            run_id: unsettled.run_id,
            state,
        })
    }

    /// Discards the session's declarations and armed run: live reads of a replaced process.
    pub(crate) fn forget_handshake(&self, session_id: SessionId) {
        if lock(&self.sessions).remove(&session_id).is_some() {
            self.binding_changed(session_id);
        }
    }

    /// The handshake the process under `provider_session_id` declared, or `None` before it did.
    /// The stamp is a last guard behind registration clearing the record and retired channels
    /// being refused first.
    pub(crate) fn held_handshake_for(
        &self,
        session_id: SessionId,
        provider_session_id: &str,
    ) -> Option<ClaudeHeldHandshake> {
        lock(&self.sessions)
            .get(&session_id)?
            .handshake
            .as_ref()
            .filter(|held| held.provider_session_id == provider_session_id)
            .cloned()
    }

    /// The output-speed state the provider last declared for one live session, from its
    /// `initialize` reply or a later `system/init`, or `None` where neither reported one. A
    /// declaration the contract's bounds refuse reads as absent; `cooldown` is carried as
    /// declared.
    pub(crate) fn observed_output_speed_for(
        &self,
        session_id: SessionId,
        provider_session_id: &str,
    ) -> Option<ProviderOutputSpeedState> {
        held_state(
            lock(&self.sessions).get(&session_id)?.fast_mode.as_ref(),
            provider_session_id,
        )
    }

    /// Records the fast-mode state a process reported, in its `initialize` reply at spawn or in a
    /// handshake. Read once, as observed, so a declaration the bounds refuse records its
    /// diagnostic once.
    pub(crate) fn hold_fast_mode(
        &self,
        session_id: SessionId,
        provider_session_id: &str,
        declaration: &ClaudeFastModeDeclaration,
    ) {
        let state = declaration.fast_mode_state.as_ref().and_then(|declared| {
            read_declared_output_speed(DeclaredOutputSpeed {
                provider: DESCRIPTOR.provider_id(),
                session_id,
                declared: Value::String(declared.clone()),
                reason: declaration.fast_mode_disabled_reason.clone(),
            })
            .map(|mut state| {
                if declared == "cooldown" || declared == DESCRIPTOR.standard_output_speed {
                    let standard =
                        sidekicks_contracts::agent::definition::binding::ProviderToken::new(
                            DESCRIPTOR.standard_output_speed.to_owned(),
                        )
                        .expect("a built-in Claude level");
                    state.effective = Some(DESCRIPTOR.output_speed_level(standard, None));
                }
                state
            })
        });
        let mut sessions = lock(&self.sessions);
        let fast_mode = &mut sessions.entry(session_id).or_default().fast_mode;
        if fast_mode.as_ref().is_some_and(|held| {
            held.provider_session_id == provider_session_id && held.state == state
        }) {
            return;
        }
        *fast_mode = Some(ClaudeHeldFastMode {
            provider_session_id: provider_session_id.to_owned(),
            state,
        });
        drop(sessions);
        self.binding_changed(session_id);
    }

    /// The listing read of resting `session_id` on `provider_account_id`'s account offering
    /// `offered` in flight, else the one `start` begins. The read runs to its end whoever still
    /// waits on it, so a dropped caller leaves no process behind, and it is forgotten as it
    /// settles, so the next read starts afresh. Fails, for every waiter, as `start` fails.
    pub(crate) fn join_resting_listing_read(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        run_folder: PathBuf,
        offered: &[SubagentDefinition],
        start: impl FnOnce() -> ClaudeRestingListingStart,
    ) -> impl Future<Output = Result<ClaudeSessionListing, DriverError>> {
        let key = (session_id, provider_account_id, run_folder);
        let mut reads = lock(&self.resting_reads);
        let flights = reads.entry(key.clone()).or_default();
        let read = if let Some(flight) = flights
            .iter()
            .find(|flight| flight.offered_helpers == offered)
        {
            flight.read.clone()
        } else {
            let held = Arc::clone(&self.resting_reads);
            let held_offered = offered.to_vec();
            let read = start()
                .map(move |listing| {
                    // The only flight offering these helpers until this removes it: a read is
                    // begun only where none is held.
                    let mut reads = lock(&held);
                    if let Some(flights) = reads.get_mut(&key) {
                        flights.retain(|flight| flight.offered_helpers != held_offered);
                        if flights.is_empty() {
                            reads.remove(&key);
                        }
                    }
                    listing.map_err(Arc::new)
                })
                .boxed()
                .shared();
            flights.push(ClaudeRestingListingFlight {
                offered_helpers: offered.to_vec(),
                read: read.clone(),
            });
            drop(tokio::spawn(read.clone()));
            read
        };
        read.map(|listing| listing.map_err(|failure| DriverError::shared(&failure)))
    }
}

// The fast-mode state held for the process under `provider_session_id`, never another's.
fn held_state(
    fast_mode: Option<&ClaudeHeldFastMode>,
    provider_session_id: &str,
) -> Option<ProviderOutputSpeedState> {
    fast_mode
        .filter(|held| held.provider_session_id == provider_session_id)
        .and_then(|held| held.state.clone())
}
