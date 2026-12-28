//! A desktop selection is its local subscription. Closing the lane drops the
//! handle and cancels its dependent work without affecting other views.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_browser::saves::Staging;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::machine::connection::{
    MachineConnectionReconnect, MachineConnectionState, MachineConnectionSubscribe,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::preview::page_host::PreviewSaveRead;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerError, MethodRegistryBuilder, RegistrationError, TransportId,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{RemoteControl, not_signed_in};
use crate::hosted_account::RemoteGrant;
use crate::remote::relay::client::{ConnectionStatus, RemoteClient, State};

mod ports;
mod proxy;
mod saves;

type Key = (TransportId, SubscriptionId);
type Views = Arc<Mutex<HashMap<Key, Arc<View>>>>;

struct View {
    ports: Weak<ports::Ports>,
    staging: Staging,
    saves: saves::Files,
    grant: RemoteGrant,
    client: Arc<RemoteClient>,
    stop: CancellationToken,
}

struct Status {
    views: Views,
    key: Key,
    view: Arc<View>,
    // Pending work can retain View, but only a live desktop owns listeners.
    _ports: Arc<ports::Ports>,
    changes: watch::Receiver<ConnectionStatus>,
    ended: bool,
}

pub(super) fn register(
    registry: &mut MethodRegistryBuilder,
    remote: &Arc<RemoteControl>,
    staging: Staging,
) -> Result<(), RegistrationError> {
    registry.register_selected::<PreviewSaveRead>()?;
    let views = Views::default();
    let active = Arc::clone(&views);
    let control = Arc::clone(remote);
    registry.register_subscription::<MachineConnectionSubscribe, _>(
        move |request, context, id| {
            let views = Arc::clone(&active);
            let staging = staging.clone();
            let control = Arc::clone(&control);
            async move {
                if !context.origin.is_local() {
                    return Err(denied(RefusalCode::AuthCallerRefused));
                }
                let grant = control
                    .account
                    .remote_grant()
                    .await
                    .ok_or_else(not_signed_in)?;
                if grant.identity.account != request.account
                    || !grant.active_machines().is_some_and(|list| {
                        list.statement_head.as_ref() == Some(&request.statement_head)
                            && RemoteGrant::enabled(&list, &request.machine_id)
                    })
                {
                    return Err(denied(RefusalCode::MachinePermissionDenied));
                }
                control
                    .account
                    .check_selection(&grant, &request.statement_head)
                    .await?;
                let client = control
                    .client(&context, &grant, &request.machine_id)
                    .await?;
                control
                    .account
                    .check_selection(&grant, &request.statement_head)
                    .await?;
                let mut changes = client.status.clone();
                changes.mark_changed();
                let key = (context.transport_id, id);
                let (view, ports) = {
                    let mut active = lock(&views);
                    let ports = match active
                        .values()
                        .find(|other| Arc::ptr_eq(&client, &other.client))
                        .and_then(|other| other.ports.upgrade())
                    {
                        Some(ports) => ports,
                        None => ports::Ports::start(&client, &grant)?,
                    };
                    let view = Arc::new(View {
                        ports: Arc::downgrade(&ports),
                        staging,
                        saves: saves::Files::default(),
                        stop: grant.stop.child_token(),
                        grant,
                        client,
                    });
                    active.insert(key, Arc::clone(&view));
                    (view, ports)
                };
                let feed: Box<dyn Feed<Emission = MachineConnectionState>> = Box::new(Status {
                    views,
                    key,
                    view,
                    _ports: ports,
                    changes,
                    ended: false,
                });
                Ok((
                    SubscribeAcknowledgmentResponse {
                        subscription_id: id,
                    },
                    feed,
                ))
            }
            .boxed()
        },
    )?;
    let active = Arc::clone(&views);
    let control = Arc::clone(remote);
    registry.register::<MachineConnectionReconnect, _>(move |request, context| {
        let key = (context.transport_id, request.subscription_id);
        let result = control
            .account
            .require_local(&context.origin)
            .and_then(|()| {
                let view = lookup(&active, key)?;
                if matches!(view.client.status.borrow().state, State::Connecting(_)) {
                    view.client.retry.notify_one();
                }
                Ok(EmptyPayload {})
            });
        futures::future::ready(result).boxed()
    })?;
    registry.route_machines(Box::new(move |route, descriptor, request, context| {
        let key = (context.transport_id, route.subscription_id);
        match lookup(&views, key) {
            Ok(view) => proxy::dispatch(&view, &route, descriptor, request, context),
            Err(error) => futures::future::ready(Err(error.into())).boxed(),
        }
    }));
    Ok(())
}

fn lookup(views: &Views, key: Key) -> Result<Arc<View>, HandlerError> {
    let view = lock(views)
        .get(&key)
        .cloned()
        .ok_or_else(|| denied(RefusalCode::MachinePermissionDenied))?;
    if let Some(reason) = view.ended() {
        return Err(denied(reason));
    }
    Ok(view)
}

fn denied(code: RefusalCode) -> HandlerError {
    DomainError::new("This machine selection is unavailable", code).into()
}

impl View {
    fn ended(&self) -> Option<RefusalCode> {
        if self.stop.is_cancelled() || !self.client.peer.authorized(&self.grant.peers().borrow()) {
            return Some(RefusalCode::MachinePermissionDenied);
        }
        if let State::Refused(code) = self.client.status.borrow().state {
            return Some(code);
        }
        let PeerId::Machine { machine_id } = self.client.peer.id() else {
            return Some(RefusalCode::MachinePermissionDenied);
        };
        if !self
            .grant
            .active_machines()
            .is_some_and(|list| RemoteGrant::enabled(&list, machine_id))
        {
            return Some(RefusalCode::MachineRemoteControlOff);
        }
        self.client
            .status
            .has_changed()
            .is_err()
            .then_some(RefusalCode::MachineRemoteControlOff)
    }
}

impl Feed for Status {
    type Emission = MachineConnectionState;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Self::Emission>, HandlerError>> {
        async move {
            if self.ended || gate.ready().await.is_err() {
                return Ok(None);
            }
            tokio::select! {
                biased;
                ()=self.view.stop.cancelled()=>{}
                _=self.changes.changed()=>{}
            }
            if let Some(code) = self.view.ended() {
                self.ended = true;
                return Ok(Some(MachineConnectionState::Refused {
                    code: NonEmptyText::new(code.as_str().to_owned())
                        .expect("a refusal code has text"),
                }));
            }
            let current = self.changes.borrow_and_update();
            Ok(Some(match &current.state {
                State::Connected(initialized) => MachineConnectionState::Connected {
                    generation: SafeInt::new(current.generation)
                        .expect("a live connection has a positive generation"),
                    initialize_response: initialized.clone(),
                },
                State::Connecting(_) => MachineConnectionState::Connecting,
                State::Refused(code) => return Err(denied(*code)),
            }))
        }
        .boxed()
    }
}

impl Drop for Status {
    fn drop(&mut self) {
        lock(&self.views).remove(&self.key);
        self.view.stop.cancel();
    }
}
