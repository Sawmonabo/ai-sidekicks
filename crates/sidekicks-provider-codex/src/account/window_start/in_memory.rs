//! Window turns on pasted keys and in distributions use the account service's in-memory
//! sign-in. A standalone command has neither that key nor the guest's sign-in.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{WindowTurnAnswer, WindowTurnReceipt};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::usage_delta_accountant::compose_window_turn_spend;
use sidekicks_provider::wsl::GuestHome;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{CODEX_WINDOW_TURN_LINE, WindowModel, select_model};
use crate::DESCRIPTOR;
use crate::account::CodexAccountLegs;
use crate::app_server_protocol::{TURN_START_METHOD, TURN_STARTED_METHOD};
use crate::capabilities::read_codex_turn_catalog;
use crate::config_read::OPENAI_PROVIDER_ID;
use crate::lifecycle::naming::{QuietPayer, compose_quiet_turn, start_quiet_thread};
use crate::service::process::LaunchFolders;
use crate::service::registry::account_home_read::HeldServiceOnHome;
use crate::session::detached_conversation::{
    CodexDetachedFrame, CodexDetachedFrames, read_thread_frame, stop_detached_turn,
};
use crate::session::errors::CodexError;
use crate::session::side_questions::copy_turn::{CopyFrameReading, CopyTurn, CopyTurnMeter};
use crate::session::thread_turns::TurnFrame;
use crate::telemetry::exports::CODEX_EXPORT_HAND_OFF_DEPTH;
use crate::telemetry::sighting::sighting_counts;
use crate::thread::view::{read_started_model, read_thread_reading, read_turn_id};
use crate::transport::connection::read_codex_object;

/// Keeps the connection and the empty folder alive until a canceled turn has been interrupted.
pub(super) async fn start(
    legs: &CodexAccountLegs,
    account: ProviderAccountId,
    folders: ProviderAccountFolders,
    guest: Option<Arc<GuestHome>>,
    admission: Arc<CancellationToken>,
    receipt: WindowTurnReceipt,
) -> Result<(), DriverError> {
    let registry = Arc::clone(&legs.registry);
    let dependencies = Arc::clone(&legs.dependencies);
    let stop = CancellationToken::new();
    let deadline = receipt.deadline();
    let cancel = stop.clone().drop_guard();
    let mut task = tokio::spawn(async move {
        let held = registry
            .hold_selected_account_home(&account, guest.as_ref(), &folders)
            .await?;
        let folder = ReadFolder::create(
            &dependencies.data_folder,
            guest.as_deref().map(|home| (home, &dependencies.spawner)),
            &[DESCRIPTOR.id, "window-start"],
        )
        .await?;
        let selected = LaunchFolders::account(&folders, Some(&folder));
        let result = held
            .access(|_| {
                run_turn(
                    &held, &account, &folder, &selected, &admission, &stop, &receipt,
                )
            })
            .await;
        let verified = folder.verify().await;
        folder.remove().await;
        verified?;
        result
    });
    let result = match tokio::time::timeout_at(deadline, &mut task).await {
        Ok(result) => result,
        Err(_elapsed) => {
            drop(cancel);
            task.await
        }
    };
    result.map_err(|error| DriverError::Internal(Box::new(error)))?
}

async fn run_turn(
    held: &HeldServiceOnHome,
    account: &ProviderAccountId,
    folder: &ReadFolder,
    selected: &LaunchFolders,
    admission: &Arc<CancellationToken>,
    stop: &CancellationToken,
    receipt: &WindowTurnReceipt,
) -> Result<(), DriverError> {
    let service = held.service();
    let mut check = service.launch_check_for(selected.clone());
    check.admission = Some(Arc::clone(admission));
    let primary = service.connection()?;
    let payer = QuietPayer::hold(service, account, &primary, Some(check))?;
    let (events, mut frames) = CodexDetachedFrames::new();
    let frame_overflow = frames.overflow();
    let usage_overflow = CancellationToken::new();
    let overflow = [&frame_overflow, &usage_overflow];
    let mut start_guards = payer.start_guards(stop);
    start_guards.extend(overflow);
    let connection = service.open_detached_connection(events).await?;
    let requests = payer.requests(&connection, &start_guards, receipt.deadline());
    let (catalog, _) = read_codex_turn_catalog(requests, Some(OPENAI_PROVIDER_ID), None).await?;
    let candidates = catalog
        .iter()
        .filter(|model| !model.effort_levels_incomplete)
        .filter_map(|model| {
            WindowModel::new(
                model.native_id().as_str(),
                model
                    .effort_levels
                    .as_ref()
                    .and_then(|levels| levels.first())
                    .map(FreeFormText::as_str),
            )
        })
        .collect();
    let selected_model = select_model(service.dependencies(), candidates).await?;
    let (thread_id, reply, choice, exports) = start_quiet_thread(
        requests,
        service,
        folder.path(),
        Some(&selected_model.id),
        None,
        |thread_id| {
            service.dependencies().exports.window_thread(
                service.id(),
                thread_id,
                account,
                receipt.credential_generation(),
                &usage_overflow,
            )
        },
    )
    .await?;
    if read_started_model(&reply)?.as_str() != selected_model.id
        || read_thread_reading(&reply)
            .and_then(|thread| thread.model_provider)
            .as_deref()
            != Some(OPENAI_PROVIDER_ID)
    {
        return Err(DriverError::Internal(
            "Codex did not confirm the selected window model and provider.".into(),
        ));
    }
    frames.check()?;
    if start_guards.iter().any(|guard| guard.is_cancelled()) {
        return Ok(());
    }
    let turn = compose_quiet_turn(
        thread_id.clone(),
        CODEX_WINDOW_TURN_LINE.to_owned(),
        selected_model.effort.as_deref(),
        None,
    );
    held.verify().await?;
    let mut meter = CopyTurnMeter::new(thread_id.clone(), choice.model.as_deref(), None);
    let mut spend = Vec::new();
    let mut sightings = HashMap::new();
    let mut read = |(method, params): CodexDetachedFrame| {
        match read_thread_frame(&mut meter, &method, &params) {
            CopyFrameReading::Usage(delta) => {
                if spend.len() >= CODEX_EXPORT_HAND_OFF_DEPTH {
                    usage_overflow.cancel();
                    return None;
                }
                if delta.request.web_search_requests.is_none() {
                    sightings
                        .entry(sighting_counts(&delta.axis_deltas))
                        .or_insert_with(Vec::new)
                        .push(spend.len());
                }
                spend.push(compose_window_turn_spend(
                    DESCRIPTOR.provider_id(),
                    delta.request.model_id,
                    delta.request.speed,
                    delta.axis_deltas,
                ));
            }
            CopyFrameReading::Ended(turn) => return Some(CopyTurn::is_completed(turn.as_ref())),
            CopyFrameReading::Reply(_) | CopyFrameReading::Other => {}
        }
        None
    };
    let mut guards = payer.guards(stop);
    guards.extend(overflow);
    let canceled =
        futures::future::select_all(guards.iter().map(|guard| Box::pin(guard.cancelled())));
    tokio::pin!(canceled);
    let queued = AtomicBool::new(false);
    let dispatched = || queued.store(true, Ordering::Relaxed);
    let requests = requests.for_window(receipt, &dispatched)?;
    // The start event can arrive while the writer is still flushing. Keep polling
    // that write alongside the whole turn, including an interrupt on the same socket.
    let (sent, reply) = oneshot::channel();
    let issue = async {
        match requests.request(TURN_START_METHOD, &turn).await {
            // A refused write cannot produce a turn/started notification.
            Err(error) if !queued.load(Ordering::Relaxed) => Err(error),
            result => {
                let _unheard = sent.send(result);
                Ok(())
            }
        }
    };
    let follow = async {
        let turn_id = {
            let started = async {
                let reply = reply.await.map_err(|error| CodexError::Transport {
                    detail: "The Codex window-start reply was lost.".to_owned(),
                    cause: Some(Box::new(error)),
                })??;
                read_turn_id(&reply, TURN_START_METHOD)
            };
            // A single start on this private thread can also be identified by
            // its notification. Consume earlier usage once while looking for it.
            let announced = async {
                while let Some(frame) = frames.recv().await {
                    if frame.0 == TURN_STARTED_METHOD
                        && let Some(start) = read_codex_object::<TurnFrame>(frame.1.get())
                        && start.thread_id.as_deref() == Some(thread_id.as_str())
                        && let Some(id) = start
                            .turn
                            .and_then(|turn| turn.id)
                            .filter(|id| !id.is_empty())
                    {
                        return Ok(id);
                    }
                    if read(frame).is_some() {
                        break;
                    }
                }
                Err(CodexError::Transport {
                    detail: "The Codex window-start turn ended without its turn ID.".to_owned(),
                    cause: None,
                })
            };
            tokio::pin!(started, announced);
            // A failed source leaves the other usable, including when the
            // notification queue overflowed before the reply arrived.
            let first = futures::future::select(started, announced);
            tokio::pin!(first);
            tokio::select! {
                biased;
                _ = &mut canceled => {
                    stop_detached_turn(&connection, &thread_id, async {
                        let (result, other) = first.await.factor_first();
                        match result {
                            Ok(id) => Ok(id),
                            Err(_) => other.await,
                        }
                    }).await;
                    return Ok(None);
                }
                identified = &mut first => match identified.factor_first() {
                    (Ok(id), _) => id,
                    (Err(error), other) => {
                        stop_detached_turn(&connection, &thread_id, other).await;
                        return Err(error);
                    }
                },
            }
        };
        loop {
            let frame = tokio::select! {
                biased;
                _ = &mut canceled => None,
                frame = frames.recv() => frame,
            };
            let Some(frame) = frame else {
                stop_detached_turn(&connection, &thread_id, async { Ok(turn_id) }).await;
                return Ok(None);
            };
            if let Some(completed) = read(frame) {
                return Ok(Some(completed));
            }
        }
    };
    let ended = {
        tokio::pin!(issue, follow);
        tokio::select! {
            biased;
            issued = &mut issue => match issued {
                Ok(()) => follow.await,
                Err(error) => Err(error),
            },
            result = &mut follow => result,
        }
    };

    // Interrupt replies follow the usage frames. Close intake before draining so
    // late unrelated notifications cannot extend this turn.
    frames.close();
    while let Some(frame) = frames.recv().await {
        let _completion = read(frame);
    }
    // Both sources have already matched the exact private thread. Pair one
    // occurrence per export even when the full wire sighting key would overflow.
    let was_queued = queued.load(Ordering::Relaxed);
    if was_queued && let Some(exports) = exports {
        let sent_at = receipt
            .sent_at()
            .expect("a queued turn has passed admission");
        for (response, matched) in exports.settle(sightings, sent_at) {
            let request = response.window_spend();
            if let Some(index) = matched {
                spend[index] = request;
            } else if spend.len() < CODEX_EXPORT_HAND_OFF_DEPTH {
                spend.push(request);
            } else {
                usage_overflow.cancel();
            }
        }
    }
    // A warm-up alone cannot confirm that a paid turn was dispatched.
    let spent = was_queued && !spend.is_empty();
    if spent {
        receipt.confirm(WindowTurnAnswer::Spent(spend));
    }
    frames.check()?;
    if usage_overflow.is_cancelled() {
        return Err(DriverError::Internal(
            "Codex reported too many requests for a window-start turn.".into(),
        ));
    }
    if spent {
        return ended.map(|_| ()).map_err(DriverError::from);
    }
    if ended? == Some(false) {
        receipt.confirm(WindowTurnAnswer::Refused);
        return Ok(());
    }
    Err(DriverError::Internal(
        "Codex's window-start turn reported no usage.".into(),
    ))
}
