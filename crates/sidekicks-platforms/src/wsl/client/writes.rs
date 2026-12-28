//! A caller can abandon a guest write before the guest finishes. Keep its
//! owner protected until the guest confirms completion or that exact server retires.

use std::future::poll_fn;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use serde::de::DeserializeOwned;
use sidekicks_contracts::place::WslPlace;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    Channel, GuestWrites, LaunchPolicy, StreamKind, connect, host, live_channel, lock, stopping,
};
use crate::Spawner;
use crate::wsl::stream::AwaitPublisher;
use crate::wsl::{CALL_DEADLINE, Operation, WslSender, WslStream};

/// A relocation needs the existing server and exclusive access to its owner.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WritePolicy {
    /// A foreground action may start the distribution.
    AllowBoot,
    /// Verify publisher support and the single-frame inputs before admission.
    Prepare,
    /// A foreground publisher holds its checkout until this exact operation
    /// finishes or its server retires. The guest reads the proposal with
    /// [`WslStream::read_publication`]. Each admission check has its own bound.
    Publish,
    /// Maintenance uses only the current live channel.
    RunningOnly,
    /// Keep an existing guest alive for a destructive operation. Bound its
    /// checks but retain the receipt until its last file call settles.
    Retire(Duration),
    /// No later writer can use an owner while a rename is still outstanding.
    Relocate,
}

/// Whether this server could still write in the selected data-relative folder.
pub(in crate::wsl) fn has_pending(
    spawner: &Spawner,
    channel: &Channel,
    owner: Option<&Path>,
) -> bool {
    let Ok(host) = host(spawner) else {
        return false;
    };
    !channel.retired.is_cancelled()
        && lock(&host.unfinished).iter().any(|(folder, writes)| {
            owner.is_none_or(|path| path == folder)
                && writes
                    .iter()
                    .any(|write| Arc::ptr_eq(&write.retired, &channel.retired))
        })
}

/// After closing admission, verify that every guest which could still write
/// into this data-relative folder has finished. None covers the whole mount.
/// This check neither starts nor stops a distribution.
pub fn check_writes(spawner: &Spawner, owner: Option<&Path>) -> io::Result<()> {
    let Ok(host) = host(spawner) else {
        return Ok(());
    };
    let mut unfinished = lock(&host.unfinished);
    unfinished.retain(|_, pending| {
        pending.retain(|writes| !writes.retired.is_cancelled());
        !pending.is_empty()
    });
    if owner.map_or(!unfinished.is_empty(), |path| unfinished.contains_key(path)) {
        return Err(io::Error::other(
            "a distribution has not confirmed its file writes",
        ));
    }
    Ok(())
}

/// Like [`check_writes`], but tries to confirm retirement of a disconnected
/// server. Fails while a response is pending or retirement cannot be proved.
/// Never opens a distribution or touches a live replacement.
pub async fn confirm_writes(spawner: &Spawner, owner: Option<&Path>) -> io::Result<()> {
    if check_writes(spawner, owner).is_ok() {
        return Ok(());
    }
    let sessions = lock(&host(spawner)?.sessions).clone();
    for (place, session) in sessions {
        let Ok(_exclusive) = session.launching.try_lock() else {
            continue;
        };
        let channel = lock(&session.channel).clone();
        if let Some(channel) = channel
            && !channel.is_live()
            && has_pending(spawner, &channel, owner)
        {
            channel.retire(spawner, &place, Instant::now()).await?;
        }
    }
    check_writes(spawner, owner)
}

/// After a failed rename, check only the pending move of this owner.
/// Ordinary writes can prevent sending the request without leaving the
/// folder name uncertain. Fail if the reply or retirement cannot be proved.
pub async fn confirm_relocations(spawner: &Spawner, owner: &Path) -> io::Result<()> {
    let host = host(spawner)?;
    let pending = || {
        lock(&host.unfinished)
            .get(owner)?
            .iter()
            .find_map(|writes| {
                let finished = writes.relocation.as_ref()?;
                (!writes.retired.is_cancelled())
                    .then(|| (finished.clone(), Arc::clone(&writes.retired)))
            })
    };
    let Some((finished, retired)) = pending() else {
        return Ok(());
    };
    // The original stream still owns the reply. A wake means its reader
    // ended, so check the receipt before relying on any observed paths.
    tokio::select! {
        () = host.shutdown.cancelled() => return Err(stopping()),
        () = retired.cancelled() => {},
        result = tokio::time::timeout(CALL_DEADLINE,finished.cancelled()) => result?,
    }
    // Retirement can free the owner for ordinary writes before the broader
    // check returns. Only an outstanding rename leaves its name uncertain.
    if pending().is_some()
        && let Err(error) = confirm_writes(spawner, Some(owner)).await
        && pending().is_some()
    {
        return Err(error);
    }
    Ok(())
}

struct Receipt {
    spawner: Spawner,
    owner: PathBuf,
    retired: Arc<CancellationToken>,
    sent: bool,
}

impl Receipt {
    fn reserve(
        spawner: &Spawner,
        channel: &Channel,
        owner: &Path,
        relocating: bool,
    ) -> io::Result<Self> {
        let mut unfinished = lock(&host(spawner)?.unfinished);
        if !channel.is_live() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let servers = unfinished.entry(owner.to_path_buf()).or_default();
        servers.retain(|writes| !writes.retired.is_cancelled());
        if servers
            .iter()
            .any(|writes| relocating || writes.relocation.is_some())
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the capture folder is busy during a move",
            ));
        }
        let retired = Arc::clone(&channel.retired);
        if let Some(writes) = servers
            .iter_mut()
            .find(|writes| Arc::ptr_eq(&writes.retired, &retired))
        {
            writes.pending += 1;
        } else {
            servers.push(GuestWrites {
                retired: Arc::clone(&retired),
                pending: 1,
                relocation: relocating.then(CancellationToken::new),
            });
        }
        Ok(Self {
            spawner: spawner.clone(),
            owner: owner.to_path_buf(),
            retired,
            sent: false,
        })
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        // Only an unsent or settled request can release the owner. Without
        // a final reply or publisher confirmation, wait for server retirement.
        let Ok(host) = host(&self.spawner) else {
            return;
        };
        let mut unfinished = lock(&host.unfinished);
        if let Some(servers) = unfinished.get_mut(&self.owner) {
            servers.retain_mut(|writes| {
                if Arc::ptr_eq(&writes.retired, &self.retired) {
                    if let Some(finished) = &writes.relocation {
                        finished.cancel();
                    }
                    if !self.sent {
                        writes.pending -= 1;
                    }
                }
                writes.pending != 0
            });
            if servers.is_empty() {
                unfinished.remove(&self.owner);
            }
        }
    }
}

/// Sends a write under an admitted data-relative owner. The guest reads the optional
/// payload and sends its one reply after the final file call.
/// A lost caller or a deadline cannot release deletion while that reply is missing.
pub async fn write_request<T: DeserializeOwned + Send + 'static>(
    spawner: &Spawner,
    place: &WslPlace,
    owner: &Path,
    operation: &impl Operation,
    payload: Option<&(impl serde::Serialize + Sync)>,
    policy: WritePolicy,
) -> io::Result<T> {
    send_write(
        spawner,
        place,
        owner,
        operation,
        payload.map(|control| (control, None)),
        policy,
        |stream, _| async move {
            let (mut reader, _sender) = stream.split();
            let mut received = false;
            let result = reader.read_completed_reply::<T>(&mut received).await;
            (received, result)
        },
    )
    .await
}

/// A foreground writer can require host approval before using a new destination.
/// Only the terminal result acknowledges completion of the guest's file calls.
#[derive(serde::Serialize, serde::Deserialize)]
pub enum WriteStep<Q, T> {
    /// Pause the guest writer until the host answers with a boolean.
    Check(Q),
    /// Report success or failure after the final call, including any checks.
    Finished(Result<T, String>),
}

/// Send a control frame and its optional bounded binary body before any host checks.
/// After a caller deadline refuse new checks and keep observing the terminal reply.
/// A publisher keeps its admission until settlement. A partial send discards the stream.
pub async fn write_with_checks<T, Q, Answer>(
    spawner: &Spawner,
    place: &WslPlace,
    owner: &Path,
    operation: &impl Operation,
    payload: (&(impl serde::Serialize + Sync), Option<&[u8]>),
    policy: WritePolicy,
    mut check: impl FnMut(Q) -> Answer + Send + 'static,
) -> io::Result<T>
where
    T: DeserializeOwned + Send + 'static,
    Q: DeserializeOwned + Send + 'static,
    Answer: Future<Output = bool> + Send + 'static,
{
    send_write(
        spawner,
        place,
        owner,
        operation,
        Some(payload),
        policy,
        move |stream, deadline| async move {
            let (mut reader, mut sender) = stream.split();
            let mut failed_answer = None;
            loop {
                let mut received = false;
                match reader
                    .read_completed_reply::<WriteStep<Q, T>>(&mut received)
                    .await
                {
                    Ok(WriteStep::Check(question)) => {
                        if failed_answer.is_some() {
                            // Never append to a partial answer. The guest bounds
                            // its wait and can still send a terminal receipt.
                            continue;
                        }
                        let deadline = if policy == WritePolicy::Publish {
                            Instant::now() + CALL_DEADLINE
                        } else {
                            deadline
                        };
                        let allowed = Instant::now() < deadline
                            && tokio::time::timeout_at(deadline, check(question))
                                .await
                                .unwrap_or(false);
                        if let Err(error) = answer_check(&mut sender, allowed, deadline).await {
                            if policy != WritePolicy::Publish {
                                return (false, Err(error));
                            }
                            failed_answer = Some(error);
                        }
                    }
                    Ok(WriteStep::Finished(result)) => {
                        if let Some(error) = failed_answer {
                            return (true, Err(error));
                        }
                        return (true, result.map_err(io::Error::other));
                    }
                    // A failure frame can precede the first check. A malformed frame
                    // cannot be distinguished from a lost check, so retain the owner.
                    Err(error) => {
                        return (
                            received && error.kind() != io::ErrorKind::InvalidData,
                            Err(error),
                        );
                    }
                }
            }
        },
    )
    .await
}

async fn answer_check(sender: &mut WslSender, allowed: bool, deadline: Instant) -> io::Result<()> {
    if !allowed || Instant::now() >= deadline {
        return tokio::time::timeout(CALL_DEADLINE, sender.reply(&false)).await?;
    }
    // A timeout can poll its inner future first when credit and the timer wake together.
    // Never resume a positive answer after expiry or append a denial to a partial frame.
    let mut reply = std::pin::pin!(sender.reply(&true));
    tokio::time::timeout_at(
        deadline,
        poll_fn(|cx| {
            if Instant::now() >= deadline {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
            reply.as_mut().poll(cx)
        }),
    )
    .await?
}

async fn send_write<T, Read>(
    spawner: &Spawner,
    place: &WslPlace,
    owner: &Path,
    operation: &impl Operation,
    payload: Option<(&(impl serde::Serialize + Sync), Option<&[u8]>)>,
    policy: WritePolicy,
    read: impl FnOnce(WslStream, Instant) -> Read + Send + 'static,
) -> io::Result<T>
where
    T: Send + 'static,
    Read: Future<Output = (bool, io::Result<T>)> + Send + 'static,
{
    let kind = match policy {
        WritePolicy::Prepare | WritePolicy::Publish | WritePolicy::Retire(_) => {
            StreamKind::Publisher
        }
        WritePolicy::AllowBoot => StreamKind::Foreground,
        WritePolicy::Relocate | WritePolicy::RunningOnly => StreamKind::Observer,
    };
    let channel = if kind == StreamKind::Observer || matches!(policy, WritePolicy::Retire(_)) {
        live_channel(spawner, place).ok_or(io::ErrorKind::NotConnected)?
    } else {
        connect(spawner, place, LaunchPolicy::AllowBoot, None).await?
    };
    let mut receipt = Receipt::reserve(spawner, &channel, owner, policy == WritePolicy::Relocate)?;
    let deadline = Instant::now()
        + match policy {
            WritePolicy::Retire(bound) => bound,
            WritePolicy::AllowBoot
            | WritePolicy::Prepare
            | WritePolicy::Publish
            | WritePolicy::RunningOnly
            | WritePolicy::Relocate => CALL_DEADLINE,
        };
    let mut stream = channel.open(operation, kind).await?;
    if let Some((control, body)) = payload {
        channel
            .checked(deadline, async {
                if policy == WritePolicy::Publish {
                    stream.send_publication(control).await?;
                } else {
                    stream.reply(control).await?;
                }
                if let Some(bytes) = body {
                    stream.reply_bytes(bytes).await?;
                }
                Ok(())
            })
            .await?;
    }
    // The final frame was handed straight to h2. Continue reading that same
    // stream past any caller deadline, including through a long pack or fold.
    receipt.sent = true;
    let publisher = (kind == StreamKind::Publisher).then(|| (Arc::clone(&channel), stream.id()));
    let disconnected = channel.disconnect_token();
    let mut reply = tokio::spawn(async move {
        let (received, result) = tokio::select! {
            result = read(stream, deadline) => result,
            () = receipt.retired.cancelled() => (false, Err(io::ErrorKind::BrokenPipe.into())),
            () = disconnected.cancelled(), if publisher.is_some() =>
                (false, Err(io::ErrorKind::BrokenPipe.into())),
        };
        if !received && let Some((channel, id)) = publisher {
            // Keep this exact receipt alive while the guest finishes a blocking
            // write, even if our caller abandons the response.
            settle_publisher(&receipt, &channel, id).await?;
            receipt.sent = false;
        } else {
            receipt.sent = !received;
        }
        drop(receipt);
        result
    });
    if kind != StreamKind::Publisher {
        return channel.checked(deadline, async { reply.await? }).await;
    }
    // A call deadline can expire in a single blocking file operation. Keep
    // checking the transport while the same receipt owns the checkout.
    let mut bound = deadline;
    loop {
        match channel
            .checked(bound, async { Ok((&mut reply).await) })
            .await
        {
            Ok(result) => return result?,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                bound = Instant::now() + CALL_DEADLINE;
            }
            Err(_) => return reply.await?,
        }
    }
}

// A reset affects one stream, not necessarily the channel. Ask only that
// same server whether its dispatch is done. If the transport is gone, the
// existing retirement proof remains authoritative. A busy launch guard or
// failed stop is retried without touching a live replacement.
async fn settle_publisher(receipt: &Receipt, channel: &Channel, id: u32) -> io::Result<()> {
    let shutdown = &host(&receipt.spawner)?.shutdown;
    let mut delay = Duration::from_millis(50);
    loop {
        let check = async {
            if channel.is_live() {
                let reply: AwaitPublisher = channel
                    .call(
                        &AwaitPublisher(id),
                        StreamKind::Observer,
                        Instant::now() + CALL_DEADLINE,
                        WslStream::read_reply,
                    )
                    .await?;
                if reply.0 == id {
                    return Ok(());
                }
                return Err(io::ErrorKind::InvalidData.into());
            }
            confirm_writes(&receipt.spawner, Some(&receipt.owner)).await
        };
        tokio::select! {
            () = receipt.retired.cancelled() => return Ok(()),
            () = shutdown.cancelled() => return Err(stopping()),
            result = check => match result {
                Ok(()) => return Ok(()),
                Err(error) => tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "waiting for the WSL publisher to settle"
                ),
            }
        }
        tokio::select! {
            () = receipt.retired.cancelled() => return Ok(()),
            () = shutdown.cancelled() => return Err(stopping()),
            () = tokio::time::sleep(delay) => {},
        }
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}
