//! Device list changes cross the same writer as account changes. A listener joins before
//! its first read. Committed updates reach just that account, before the next writer starts.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{Extension, State};
use axum::response::sse::Event;
use axum::response::{IntoResponse, Response};
use jiff::Timestamp;
use sidekicks_contracts::device::{DeviceListRowEvent, DeviceStatementEvent};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::{DeviceId, TrustStatement};

use self::snapshot::{Presence, read_snapshot};
use self::stream::{Listener, Subscription};
use super::{AccountRoutes, settle};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore};
use crate::rate_limit::limiter::Clock;
use crate::relay::Connection;
use crate::server::log_internal_failure;
use crate::server::received_json::ReceivedJson;
use crate::server::router::{ControlPlaneRefusal, RequestId, SignedInUser};

mod administration;
pub(super) use administration::{forget, rename, revoke};
pub(super) use stream::wait;
pub(super) mod connections;
pub(super) mod snapshot;
mod stream;

/// Effects staged with an account store step. A rollback discards the entire set.
#[derive(Default)]
pub(super) struct Changes(BTreeMap<String, Vec<Change>>);

/// An account update or the end of a grant. Ending a grant alone never broadcasts a list.
pub(super) enum Change {
    /// A new, verified statement in chain order.
    Statement(Box<TrustStatement>),
    /// The named registration changed.
    Registered(MachineId),
    /// The named machine can no longer receive traffic.
    Disabled(MachineId),
    /// A revoked device no longer has a device card.
    Forgotten(DeviceId),
    /// A list field changed without a new statement.
    Refresh,
    /// The sign-in ended, including any overlapping access tokens.
    FamilyEnded(String),
    /// A single access token ended.
    TokenEnded(String),
    /// The whole account is gone.
    AccountEnded,
}

/// The shared index lives with the router, including across requests to the account object.
#[derive(Clone, Default)]
pub(super) struct DeviceUpdates(Arc<Mutex<BTreeMap<String, LiveAccount>>>);

#[derive(Default)]
struct LiveAccount {
    listeners: Vec<Listener>,
    connections: connections::Connections,
    // At most one observed end per listed device while a reader holds this account.
    last_seen: BTreeMap<DeviceId, Timestamp>,
}

impl Changes {
    /// Record an effect under the user whose row was changed.
    pub(super) fn record(&mut self, user: &str, change: Change) {
        self.0.entry(user.to_owned()).or_default().push(change);
    }
}

impl Change {
    fn ends(&self, family: &str, access: &str) -> bool {
        match self {
            Self::FamilyEnded(id) => id == family,
            Self::TokenEnded(id) => id == access,
            Self::AccountEnded => true,
            Self::Statement(_)
            | Self::Registered(_)
            | Self::Disabled(_)
            | Self::Forgotten(_)
            | Self::Refresh => false,
        }
    }

    fn changes_list(&self) -> bool {
        matches!(
            self,
            Self::Statement(_)
                | Self::Registered(_)
                | Self::Disabled(_)
                | Self::Forgotten(_)
                | Self::Refresh
        )
    }
}

impl<S: SharedAccountStore, V, L> AccountRoutes<S, V, L> {
    /// Publish only after a successful commit. A client disconnect after dispatch
    /// cannot separate a committed mutation from the notifications it owes.
    pub(super) fn run_update<T, E>(
        &self,
        action: impl FnOnce(&S::Store, &mut Changes) -> Result<T, E> + Send + 'static,
    ) -> impl Future<Output = Result<T, E>> + Send
    where
        T: Send + 'static,
        E: From<AccountStoreError> + Send + 'static,
    {
        let updates = self.devices.clone();
        let clock = self.clock;
        self.store.run_step_then(
            move |store| {
                let mut changes = Changes::default();
                let result = action(store, &mut changes)?;
                Ok((result, changes))
            },
            move |store, (result, changes)| {
                for (user, effects) in changes.0 {
                    updates.publish(store, &user, effects, Vec::new(), clock);
                }
                result
            },
        )
    }
}

impl DeviceUpdates {
    fn with_account<T>(&self, user: &str, apply: impl FnOnce(&mut LiveAccount) -> T) -> T {
        let mut index = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let account = index.entry(user.to_owned()).or_default();
        let result = apply(account);
        if account.listeners.is_empty() {
            account.last_seen.clear();
            if account.connections.is_empty() {
                index.remove(user);
            }
        }
        result
    }

    fn publish(
        &self,
        store: &impl AccountStore,
        user: &str,
        effects: Vec<Change>,
        mut ended: Vec<Connection>,
        clock: Clock,
    ) {
        let (mut presence, reading) = self.with_account(user, |account| {
            ended.extend(account.connections.revoke(&effects));
            account.listeners.retain(|listener| {
                !effects
                    .iter()
                    .any(|change| change.ends(&listener.grant.family_id, &listener.grant.jti))
            });
            for change in &effects {
                if let Change::Forgotten(id) = change {
                    account.last_seen.remove(id);
                }
            }
            let reading = !account.listeners.is_empty()
                && (!ended.is_empty() || effects.iter().any(Change::changes_list));
            (account.connections.presence(), reading)
        });
        // Neither the writer nor its observer can infer a close from a missing heartbeat.
        // Record only observed departures, including the peers a listener took with it.
        presence.note_ends(store, user, &ended, clock);
        if !reading {
            return;
        }
        self.with_account(user, |account| {
            account.last_seen.append(&mut presence.last_seen);
            presence.last_seen.clone_from(&account.last_seen);
        });
        // Joining and publishing require the writer. Only listeners leaving can race
        // this projection. Never hold the index while reading rows or encoding JSON.
        match events(store, user, &presence, effects) {
            Ok(batch) => self.with_account(user, |account| {
                account
                    .listeners
                    .retain_mut(|listener| listener.send(&batch));
            }),
            Err(error) => {
                // The change already committed. Readers must reconnect for a full list.
                log_internal_failure(None, &error);
                self.with_account(user, |account| account.listeners.clear());
            }
        }
    }
}

/// Open the signed-in user's live read with one consistent snapshot. The first
/// read and the grant check share the same writer as registration.
pub(super) async fn subscribe<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    #[cfg(target_arch = "wasm32")] Extension(env): Extension<
        worker::send::SendWrapper<worker::Env>,
    >,
    caller: SignedInUser,
    ReceivedJson(EmptyPayload {}): ReceivedJson<EmptyPayload>,
) -> Result<Response, ControlPlaneRefusal> {
    #[cfg(target_arch = "wasm32")]
    worker::send::SendFuture::new(routes.sockets().refresh(&env, &caller.claims.user_id))
        .await
        .map_err(|error| {
            ControlPlaneRefusal::refuse_internal_failure(request_id.as_deref(), &error)
        })?;
    let updates = routes.devices.clone();
    let clock = routes.clock;
    let outcome = caller
        .run_step(&routes.store, move |store, caller| {
            let (mut subscription, presence) = Subscription::join(updates, &caller.claims, clock);
            let snapshot = read_snapshot(store, &caller.claims.user_id, &presence)?;
            subscription.start(event(&snapshot)?);
            Ok(Ok(subscription))
        })
        .await;
    Ok(settle(request_id.as_deref(), outcome)?.into_response())
}

fn events(
    store: &impl AccountStore,
    user: &str,
    presence: &Presence,
    effects: Vec<Change>,
) -> Result<Arc<[Event]>, AccountStoreError> {
    let snapshot = read_snapshot(store, user, presence)?;
    let mut events = Vec::new();
    for change in effects {
        match change {
            Change::Statement(statement) => events.push(event(&DeviceStatementEvent {
                kind: statement.kind(),
                statement: *statement,
            })?),
            Change::Registered(id) => {
                if let Some(machine) = snapshot.machines.iter().find(|row| row.machine_id == id) {
                    events.push(event(&DeviceListRowEvent::MachineRegistered {
                        machine: machine.clone(),
                    })?);
                }
            }
            Change::Forgotten(device_id) => {
                events.push(event(&DeviceListRowEvent::DeviceForgotten { device_id })?);
            }
            Change::Refresh
            | Change::Disabled(_)
            | Change::TokenEnded(_)
            | Change::FamilyEnded(_)
            | Change::AccountEnded => {}
        }
    }
    events.push(event(&snapshot)?);
    Ok(events.into())
}

fn event(value: &impl serde::Serialize) -> Result<Event, AccountStoreError> {
    Ok(Event::default().data(serde_json::to_string(value)?))
}
