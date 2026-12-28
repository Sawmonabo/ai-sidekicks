//! Read a bounded handover from one file, keeping a single cursor across outages,
//! placed helpers and follow-up reads of the parent's own records.

use std::io;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

use sidekicks_provider::pricing::usage_files::read_usage_file_lines;

use super::{CodexFollowedRollout, CodexRolloutTarget, HAND_OVER_LINES};
use crate::service::supervisor::CodexService;
use crate::telemetry::drain::push_exported_responses;
use crate::telemetry::exported_response::{CodexExportedResponse, CodexOffStreamPlacement};
use crate::telemetry::rollouts::file::{CodexRolloutCharge, CodexRolloutFile, CodexRolloutRequest};
use crate::telemetry::sessionless_spend::CodexLaunchCharge;

// Reads `followed`, at `path`, on from its offset as `read_on` does, handing what it charges to
// `target`'s session, or through `charge` where no session takes it, and keeps where the read
// stopped; answers whether it read, a failed read logged and the file marked as one whose read
// failed.
pub(super) async fn read_followed(
    service: Option<&Arc<CodexService>>,
    path: &Path,
    followed: &mut CodexFollowedRollout,
    since_ms: u64,
    target: Option<CodexRolloutTarget>,
    charge: &CodexLaunchCharge,
) -> bool {
    let file = std::mem::take(&mut followed.file);
    let read_path = path.to_owned();
    let offset = followed.offset;
    let parent_only = service.is_none();
    let read_service = service.cloned();
    let (send, mut receive) = tokio::sync::mpsc::channel(1);
    let session = target.as_ref().map(|target| target.session_id);
    let read_charge = charge.clone();
    let read = tokio::task::spawn_blocking(move || {
        read_on(
            (&read_path, offset),
            file,
            since_ms,
            target.as_ref(),
            parent_only,
            &read_charge,
            |rows| {
                if let Some(session) = session {
                    if let Some(service) = read_service.as_ref() {
                        push_exported_responses(service, session, rows, &read_charge);
                    } else if let Err(error) = send.blocking_send(rows) {
                        read_charge.charge_exported(session, error.0);
                    }
                }
            },
        )
    });
    while let Some(rows) = receive.recv().await {
        if let Some(session) = session {
            charge
                .record(rows.into_iter().map(|row| (session, row)).collect())
                .await;
        }
    }
    let read = read.await;
    let (file, read) = match read {
        Ok(read) => read,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                path = %path.display(),
                "a codex rollout read did not end"
            );
            followed.is_read_failed = true;
            return false;
        }
    };
    followed.file = file;
    match read {
        Ok(offset) => {
            followed.offset = offset;
            followed.is_read_failed = false;
            true
        }
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                path = %path.display(),
                "a codex rollout file could not be read"
            );
            followed.is_read_failed = true;
            false
        }
    }
}

// Reads `path` on from `offset` into `file`, stopping just past the line that names its thread
// where it is not known yet; the charges read are handed to `target`'s session on its service
// together, `HAND_OVER_LINES` at a time and the rest before this answers, so the offset is kept
// only once every line before it was handed over or, where no session took it, charged through
// `charge`. Answers the file, and the offset the next read starts at or the failure. Blocking.
fn read_on(
    (path, offset): (&Path, u64),
    mut file: CodexRolloutFile,
    since_ms: u64,
    target: Option<&CodexRolloutTarget>,
    parent_only: bool,
    charge: &CodexLaunchCharge,
    mut deliver: impl FnMut(Vec<CodexExportedResponse>),
) -> (CodexRolloutFile, io::Result<u64>) {
    let is_thread_unknown = file.thread().is_none();
    let mut hand_over = Vec::new();
    let read = read_usage_file_lines(path, offset, |line| {
        let request = file.read_line(line, since_ms);
        if let (Some(request), Some(target), Some(thread)) = (request, target, file.thread()) {
            if let Some(row) = read_request(charge, &thread.thread_id, request, target, parent_only)
            {
                hand_over.push(row);
            }
            if hand_over.len() >= HAND_OVER_LINES {
                let lines = std::mem::take(&mut hand_over);
                deliver(lines);
            }
        }
        if is_thread_unknown && file.thread().is_some() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    if !hand_over.is_empty() {
        deliver(hand_over);
    }
    (file, read)
}

// A copied review may be in a different file. Only the parent whose own native
// turn we observed can take it. The review never takes that turn's billing id.
fn read_request(
    charge: &CodexLaunchCharge,
    thread: &str,
    request: CodexRolloutRequest,
    target: &CodexRolloutTarget,
    parent_only: bool,
) -> Option<CodexExportedResponse> {
    let retained = charge
        .joins()
        .exact(thread, &request.turn_id)
        .filter(|turn| turn.session_id == target.session_id)
        .cloned();
    if let CodexRolloutCharge::Guardian {
        response_id,
        incomplete,
        counts,
    } = &request.charge
    {
        let turn = retained?;
        // Codex forwards the review asynchronously. The parent turn's start and
        // the file write bound the request, but neither identifies its payer alone.
        let payer = charge
            .accounts()
            .account_during(turn.native_started_at_ms.unwrap_or(0), request.at_ms);
        if !*incomplete
            && let Some(account) = &payer
            && !charge
                .rollouts()
                .review_seen(thread, account, response_id, &request.model, counts)
        {
            return None;
        }
        let placement = CodexOffStreamPlacement::OnTurn {
            turn_id: turn.turn_id,
            binding_id: turn.binding_id,
            is_fileless: true,
        };
        return CodexExportedResponse::from_rollout(thread, request, Some(placement), payer);
    }
    if parent_only && retained.is_none() {
        return None;
    }
    let payer = if let CodexRolloutCharge::Response { response_id, .. } = &request.charge {
        charge
            .accounts()
            .response_account(thread, &request.turn_id, response_id, request.at_ms)
    } else {
        charge.account_at(request.at_ms)
    };
    let mut exported =
        CodexExportedResponse::from_rollout(thread, request, target.placed.clone(), payer)?;
    charge.place(target.session_id, &mut exported);
    Some(exported)
}
