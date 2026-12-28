//! The enabled machine owns one signed device stream. Keep a live stream until
//! its replacement has supplied a checked list. A quiet byte stream expires even
//! if a partial event is still buffered.

use std::collections::BTreeSet;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{self, BoxStream};
use futures::{FutureExt as _, StreamExt as _};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use sidekicks_contracts::device::{
    DeviceListEvent, DeviceListSnapshot, DeviceSubscribe, MachineKeyReplacement,
};
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::registration::{
    MachineStatementAcknowledge, MachineStatementAcknowledgeRequest,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::relay::forwarding::SILENCE_SECONDS;
use sidekicks_contracts::trust::canonical::statement_hash;
use sidekicks_contracts::trust_statement::TrustStatementHash;
use sidekicks_contracts::wire::attachment::parse_received;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::NetworkReading;
use sidekicks_std::outbound_http::SseEventSizeLimiter;
use sidekicks_std::retry::waits::retry_wait;
use sse_stream::SseByteStream;
use tokio::sync::{broadcast, watch};
use tokio::time::{Instant, sleep_until, timeout};

use super::{DeviceFollower, HostedSignIn, RemoteGrant};
use crate::hosted_account::credential_provider::SignedCalls;
use crate::hosted_account::oauth_client::{CALL_TIMEOUT, RelayOAuthError};
use crate::hosted_account::profile::call_failure;

const EVENTS: &str = "text/event-stream";

type Events = BoxStream<'static, Result<DeviceListEvent, ()>>;

struct Live {
    events: Events,
    renew_at: Instant,
}

impl super::Session {
    // A forgotten card can be absent. Every active link and its warning must
    // still match the history this installation verified at the same head.
    fn checked_replacements(
        &self,
        list: &DeviceListSnapshot,
    ) -> Option<Arc<Vec<MachineKeyReplacement>>> {
        let remote = self.remote.as_ref()?;
        if remote.head.as_ref()? != list.statement_head.as_ref()? {
            return None;
        }
        let mut seen = BTreeSet::new();
        let mut active = 0;
        for row in &list.devices {
            if !seen.insert(&row.device_id) {
                return None;
            }
            let link = remote.active_devices.get(&row.device_id);
            if row.revoked_at.is_some() {
                if link.is_some() {
                    return None;
                }
                continue;
            }
            let link = link?;
            if row.name != link.name
                || row.linked_by != link.signer
                || row.revoked_linker != link.revoked_linker
            {
                return None;
            }
            active += 1;
        }
        (active == remote.active_devices.len()).then(|| Arc::clone(&remote.key_replacements))
    }
}

impl HostedSignIn {
    /// Follow the signed-in machine's device list until access ends or the network
    /// watch closes. Return a confirmed turn-off to the existing settings owner.
    pub(crate) async fn follow_devices(
        self: &Arc<Self>,
        grant: &RemoteGrant,
        mut network: watch::Receiver<NetworkReading>,
        mut connected: watch::Receiver<u64>,
        devices: &DeviceFollower,
    ) -> Result<(), HandlerError> {
        let mut wake = self.services.scheduler.on_wake();
        let mut live: Option<Live> = None;
        let mut pending = None;
        let mut next = Instant::now();
        let mut failures = 0usize;
        loop {
            let failed = tokio::select! {
                () = grant.stop.cancelled() => return Ok(()),
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) = wake.recv() => false,
                signal = network.changed() => {
                    if signal.is_err() {
                        return Ok(());
                    }
                    false
                }
                signal = connected.changed() => {
                    if signal.is_err() {
                        return Ok(());
                    }
                    // The initial connection and the stream start together.
                    if *connected.borrow() <= 1 && live.is_some() {
                        continue;
                    }
                    false
                }
                () = sleep_until(next), if pending.is_none() => {
                    if live.is_none() {
                        devices.connecting();
                    }
                    pending = Some(timeout(CALL_TIMEOUT, self.dial(grant)).boxed());
                    continue;
                }
                result = async {
                    pending.as_mut().expect("a dial is pending").await
                }, if pending.is_some() => {
                    pending = None;
                    if let Ok(Ok((source, snapshot))) = result
                        && self.accept_list(grant, devices, snapshot).await?
                    {
                        failures = 0;
                        next = source.renew_at;
                        live = Some(source);
                        continue;
                    }
                    true
                }
                update = async {
                    live.as_mut().expect("a stream is open").events.next().await
                }, if live.is_some() => {
                    let accepted = match update {
                        Some(Ok(DeviceListEvent::Snapshot(snapshot))) => {
                            self.accept_list(grant, devices, snapshot).await?
                        }
                        Some(Ok(DeviceListEvent::Statement(change))) => {
                            // A signed change precedes its new list. Only the common
                            // chain verifier can admit or withdraw keys.
                            self.confirm_head(grant, statement_hash(&change.statement)).await
                        }
                        // A row notification's replacement list follows. It cannot
                        // certify a name or permission by itself.
                        Some(Ok(DeviceListEvent::Row(_))) => true,
                        Some(Err(())) | None => false,
                    };
                    if accepted {
                        continue;
                    }
                    live = None;
                    true
                }
            };
            if failed {
                // A failed renewal does not retire the still-working stream.
                if live.is_none() {
                    devices.unreachable();
                }
                next = Instant::now() + retry_wait(failures);
                failures = failures.saturating_add(1);
            } else {
                next = Instant::now();
                failures = 0;
            }
        }
    }

    async fn dial(
        self: &Arc<Self>,
        grant: &RemoteGrant,
    ) -> Result<(Live, DeviceListSnapshot), HandlerError> {
        let (calls, expires) = self.verified_calls(grant, true).await?;
        let (events, snapshot) = Self::first_list(calls).await?;
        let remaining = expires
            .duration_since(self.services.clock.now())
            .ok()
            .and_then(|time| time.checked_sub(CALL_TIMEOUT))
            .ok_or_else(malformed)?;
        Ok((
            Live {
                events,
                renew_at: Instant::now() + remaining,
            },
            snapshot,
        ))
    }

    // An explicit local read needs no registration, connection or retry loop.
    // Drop the HTTP body immediately, before confirming the signed head.
    pub(super) async fn read_once(
        self: &Arc<Self>,
        grant: &RemoteGrant,
    ) -> Option<(DeviceListSnapshot, Arc<Vec<MachineKeyReplacement>>)> {
        let _hold = grant.hold()?;
        grant
            .stop
            .run_until_cancelled(async {
                let (calls, _) = self.verified_calls(grant, false).await.ok()?;
                let (_, list) = Self::first_list(calls).await.ok()?;
                let head = list.statement_head.clone()?;
                if !self.confirm_head(grant, head).await {
                    return None;
                }
                let session = self.session.lock().await;
                grant.check(&session).ok()?;
                let replacements = session.checked_replacements(&list)?;
                Some((list, replacements))
            })
            .await
            .flatten()
    }

    async fn first_list(calls: SignedCalls) -> Result<(Events, DeviceListSnapshot), HandlerError> {
        let response = calls
            .request::<DeviceSubscribe>(&EmptyPayload {})
            .await
            .map_err(call_failure)?
            .header(ACCEPT, EVENTS)
            .send()
            .await
            .map_err(|_error| malformed())?;
        calls.client.learn_relay_clock(response.headers());
        let media_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next());
        if response.status() != reqwest::StatusCode::OK
            || !media_type.is_some_and(|value| value.trim().eq_ignore_ascii_case(EVENTS))
        {
            return Err(malformed());
        }
        let mut events = read_events(response);
        let Some(Ok(DeviceListEvent::Snapshot(snapshot))) = events.next().await else {
            return Err(malformed());
        };
        Ok((events, snapshot))
    }

    async fn accept_list(
        self: &Arc<Self>,
        grant: &RemoteGrant,
        devices: &DeviceFollower,
        list: DeviceListSnapshot,
    ) -> Result<bool, HandlerError> {
        let Some(head) = &list.statement_head else {
            return Ok(false);
        };
        if !self.confirm_head(grant, head.clone()).await {
            return Ok(false);
        }
        let needs_acknowledgment = {
            let machine = &grant.identity.machine_id;
            let mut matches = list
                .machines
                .iter()
                .filter(|entry| &entry.machine_id == machine);
            let Some(entry) = matches.next() else {
                return Ok(false);
            };
            if matches.next().is_some() {
                return Ok(false);
            }
            if !entry.remote_control {
                return Err(call_failure(RelayOAuthError::Procedure(
                    RefusalCode::MachineRemoteControlOff,
                )));
            }
            list.devices.iter().any(|device| {
                device.revoked_at.is_some()
                    && device.revoke_pending_on_machine_ids.contains(machine)
            })
        };
        if needs_acknowledgment
            && self
                .signed_call::<MachineStatementAcknowledge>(
                    grant,
                    MachineStatementAcknowledgeRequest {
                        statement_head: head.clone(),
                    },
                )
                .await
                .is_err()
        {
            return Ok(false);
        }
        // An acknowledgment or another local operation can advance trust.
        // Never publish the previous list over the newly committed head.
        let session = self.session.lock().await;
        grant.check(&session)?;
        let Some(replacements) = session.checked_replacements(&list) else {
            return Ok(false);
        };
        devices.replace(list, replacements);
        Ok(true)
    }

    // Snapshot rows carry no authority. Fetch and apply the authenticated signed
    // continuation if the snapshot is newer, and skip an obsolete answer.
    pub(super) async fn confirm_head(
        self: &Arc<Self>,
        grant: &RemoteGrant,
        head: TrustStatementHash,
    ) -> bool {
        let service = Arc::clone(self);
        let grant = grant.clone();
        let cancel = grant.stop.child_token();
        let _end = cancel.clone().drop_guard();
        self.finishing
            .spawn(async move {
                let Some(mut session) = cancel.run_until_cancelled(service.session.lock()).await
                else {
                    return false;
                };
                if grant.check(&session).is_err() {
                    return false;
                }
                if session
                    .remote
                    .as_ref()
                    .and_then(|remote| remote.head.as_ref())
                    == Some(&head)
                {
                    return true;
                }
                let owner = &grant.identity.account;
                if service
                    .refresh_trust(
                        &mut session,
                        &owner.expected_relay_origin,
                        owner.expected_user_id,
                        &cancel,
                    )
                    .await
                    .is_err()
                {
                    return false;
                }
                session
                    .remote
                    .as_ref()
                    .and_then(|remote| remote.head.as_ref())
                    == Some(&head)
            })
            .await
            .unwrap_or(false)
    }
}

fn malformed() -> HandlerError {
    call_failure(RelayOAuthError::MalformedReply)
}

fn read_events(response: reqwest::Response) -> Events {
    let bytes = response.bytes_stream().boxed();
    let limit = SseEventSizeLimiter::new(MAX_MESSAGE_BYTES);
    let bounded = stream::unfold((bytes, limit), |(mut bytes, mut limit)| async move {
        let result = match timeout(Duration::from_secs(SILENCE_SECONDS), bytes.next()).await {
            Ok(Some(Ok(chunk))) if limit.observe(&chunk) => Ok(chunk),
            Ok(None) => return None,
            _ => Err(io::Error::other("the relay stream timed out or failed")),
        };
        Some((result, (bytes, limit)))
    });
    SseByteStream::new(bounded)
        .filter_map(|event| {
            std::future::ready(match event {
                Ok(event) => event.data.map(|data| {
                    parse_received::<DeviceListEvent>(data.as_bytes(), vec![])
                        .map_err(|_invalid| ())
                }),
                Err(_failed) => Some(Err(())),
            })
        })
        .boxed()
}
