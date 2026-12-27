//! Route exports within their authenticated launch. A late handover keeps
//! its session even when that session moved or released its queue. Each
//! launch's task walks helper ancestry and follows its rollout files.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::session::id::SessionId;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::service::supervisor::CodexService;
use crate::session::inbound::CodexSessionInbound;
use crate::telemetry::completed_response::CodexCompletedResponse;
use crate::telemetry::copy_threads::CodexCopyThread;
use crate::telemetry::exported_response::{CodexExportedResponse, CodexOffStreamPlacement};
use crate::telemetry::exports::{CODEX_EXPORT_HAND_OFF_DEPTH, CodexExports};
use crate::telemetry::placement::{
    CodexKeptBucket, CodexLaunchPlacement, bucket_off_stream, place_bucket, read_launch_region,
    take_kept_buckets,
};
use crate::telemetry::rollouts::fallback::{
    AnonymousOrigin, CodexFallbackDue, CodexRolloutFallback,
};
use crate::telemetry::sessionless_spend::CodexLaunchCharge;

// What the reader hands the drain, each with the service that ran it and its launch's placement
// state and charge: the completed responses of the export numbered `export_number`, handed over
// together, or, after that export's responses, a retry of the responses the launch kept before
// it; or, as the launch registers and as it settles a request turn while its export status reads
// stopped, a read of its rollout files, with its fallback's handles.
pub(super) enum CodexExportItem {
    Responses {
        service: Weak<CodexService>,
        launch: Weak<Mutex<CodexLaunchPlacement>>,
        charge: CodexLaunchCharge,
        responses: Vec<CodexCompletedResponse>,
        export_number: u64,
    },
    Retry {
        service: Weak<CodexService>,
        launch: Weak<Mutex<CodexLaunchPlacement>>,
        charge: CodexLaunchCharge,
        export_number: u64,
    },
    ReadRollouts {
        service: Weak<CodexService>,
        launch: Weak<Mutex<CodexLaunchPlacement>>,
        charge: CodexLaunchCharge,
    },
}

// The work a launch's own task runs.
enum CodexLaunchWork {
    Place {
        response: Box<CodexCompletedResponse>,
        export_number: u64,
    },
    Retry {
        export_number: u64,
    },
    FileCopy {
        copy: CodexCopyThread,
        response: Box<CodexCompletedResponse>,
    },
    ReadRollouts,
}

// A launch's work queue, its placement state, whose drop ends the queue, and its charge.
struct CodexLaunchWorker {
    launch: Weak<Mutex<CodexLaunchPlacement>>,
    charge: CodexLaunchCharge,
    work: mpsc::Sender<CodexLaunchWork>,
}

/// The drain of the register's hand-off, which routes each completed response to the session it
/// belongs to and hands what waits on Codex to its launch's own task, until the register stops.
pub(crate) struct CodexExportDrain {
    pub(super) register: Weak<CodexExports>,
    pub(super) items: mpsc::Receiver<CodexExportItem>,
    pub(super) stop: CancellationToken,
}

// What wakes a launch's task: its next work, or its rollout fallback falling due.
enum CodexLaunchEvent {
    Work(Option<CodexLaunchWork>),
    FallbackDue(CodexFallbackDue),
}

impl CodexExportDrain {
    /// Drain each accepted handover, even when shutdown prevents delivery.
    pub(crate) async fn run(mut self, tasks: TaskTracker) {
        let mut workers: HashMap<usize, CodexLaunchWorker> = HashMap::new();
        loop {
            let item = tokio::select! {
                biased;
                () = self.stop.cancelled() => break,
                item = self.items.recv() => item,
            };
            // The register holds the sender, so its drop ends the drain too.
            let Some(item) = item else {
                return;
            };
            match item {
                CodexExportItem::Responses {
                    service,
                    launch,
                    charge,
                    responses,
                    export_number,
                } => {
                    let works =
                        self.route_responses(&service, &launch, &charge, responses, export_number);
                    for work in works {
                        self.hand_to_launch(&mut workers, &tasks, &service, &launch, &charge, work);
                    }
                }
                CodexExportItem::Retry {
                    service,
                    launch,
                    charge,
                    export_number,
                } => {
                    let work = CodexLaunchWork::Retry { export_number };
                    self.hand_to_launch(&mut workers, &tasks, &service, &launch, &charge, work);
                }
                CodexExportItem::ReadRollouts {
                    service,
                    launch,
                    charge,
                } => {
                    let work = CodexLaunchWork::ReadRollouts;
                    self.hand_to_launch(&mut workers, &tasks, &service, &launch, &charge, work);
                }
            }
        }
        self.items.close();
        while let Ok(item) = self.items.try_recv() {
            if let CodexExportItem::Responses {
                charge, responses, ..
            } = item
            {
                charge.charge(responses);
            }
        }
    }

    // Batch by session and root. A moved conversation stays on the old
    // launch for pricing. Only the original launch may prove its identity.
    fn route_responses(
        &self,
        service: &Weak<CodexService>,
        launch: &Weak<Mutex<CodexLaunchPlacement>>,
        charge: &CodexLaunchCharge,
        responses: Vec<CodexCompletedResponse>,
        export_number: u64,
    ) -> Vec<CodexLaunchWork> {
        let Some(live_service) = service.upgrade() else {
            charge.charge(responses);
            return Vec::new();
        };
        let mut held: Vec<(SessionId, Option<String>, Vec<CodexExportedResponse>)> = Vec::new();
        let mut released = Vec::new();
        let mut others: Option<Vec<Arc<CodexService>>> = None;
        let mut works = Vec::new();
        for response in responses {
            if charge
                .rollouts()
                .defer(charge, &response, AnonymousOrigin::Shared)
            {
                continue;
            }
            if let Some(session_id) = live_service.session_of_thread(&response.conversation_id) {
                let root = live_service.agent_root(&response.conversation_id);
                let mut exported = CodexExportedResponse {
                    response,
                    placed: None,
                    rollout: None,
                };
                charge.place(session_id, &mut exported);
                match held
                    .iter_mut()
                    .find(|(held_id, owner, _)| *held_id == session_id && *owner == root)
                {
                    Some((_, _, group)) => group.push(exported),
                    None => held.push((session_id, root, vec![exported])),
                }
                continue;
            }
            if let Some(session) = live_service
                .former_session_of_thread(&response.conversation_id)
                .or_else(|| charge.joins().session(&response.conversation_id))
            {
                let mut exported = CodexExportedResponse {
                    response,
                    placed: None,
                    rollout: None,
                };
                charge.place(session, &mut exported);
                exported
                    .placed
                    .get_or_insert(CodexOffStreamPlacement::Released);
                released.push((session, exported));
                continue;
            }
            let others = others.get_or_insert_with(|| {
                self.register
                    .upgrade()
                    .map_or_default(|register| live_services(&register))
            });
            if others
                .iter()
                .any(|other| other.session_of_thread(&response.conversation_id).is_some())
            {
                charge.charge(vec![response]);
                continue;
            }
            if launch.strong_count() == 0 {
                charge.charge(vec![response]);
                continue;
            };
            // A copy's thread is filed where the copy's spend is.
            let copy = charge.copies().copy_of(&response.conversation_id);
            let response = Box::new(response);
            works.push(match copy {
                Some(copy) => CodexLaunchWork::FileCopy { copy, response },
                None => CodexLaunchWork::Place {
                    response,
                    export_number,
                },
            });
        }
        charge.file(released);
        for (session_id, root, group) in held {
            if let Some(root) = root {
                let item = CodexSessionInbound::ExportedResponses(group);
                if let Err(untaken) = live_service.push_thread_item(&session_id, &root, item)
                    && let CodexSessionInbound::ExportedResponses(rows) = *untaken
                {
                    charge.charge_exported(session_id, rows);
                }
            } else {
                push_exported_responses(&live_service, session_id, group, charge);
            }
        }
        works
    }

    // Each launch owns one task. A closed queue returns its handover.
    fn hand_to_launch(
        &self,
        workers: &mut HashMap<usize, CodexLaunchWorker>,
        tasks: &TaskTracker,
        service: &Weak<CodexService>,
        launch: &Weak<Mutex<CodexLaunchPlacement>>,
        charge: &CodexLaunchCharge,
        work: CodexLaunchWork,
    ) {
        workers.retain(|_key, worker| worker.launch.strong_count() > 0);
        let worker = workers.entry(launch.as_ptr() as usize).or_insert_with(|| {
            // As deep as the hand-off, so one export's responses all fit.
            let (sender, receiver) = mpsc::channel(CODEX_EXPORT_HAND_OFF_DEPTH);
            charge.rollouts().begin_following();
            tasks.spawn(run_launch_work(
                Weak::clone(service),
                Weak::clone(launch),
                receiver,
                self.stop.clone(),
                charge.clone(),
            ));
            CodexLaunchWorker {
                launch: Weak::clone(launch),
                charge: charge.clone(),
                work: sender,
            }
        });
        match worker.work.try_send(work) {
            Ok(()) => {}
            Err(TrySendError::Full(work) | TrySendError::Closed(work)) => {
                worker.charge.charge(work.into_responses());
            }
        }
    }
}

/// Pushes `exported`, one hand-over, onto `session_id`'s queue on `service` as one item, which the
/// session prices together and charges what it cannot file of at its own region. A hand-over no
/// session takes is handed back and charged through `charge`, the launch's that read it, at once,
/// each response with its own sighting, an export's, its rollout line's or its search's. An empty
/// one pushes nothing.
pub(crate) fn push_exported_responses(
    service: &CodexService,
    session_id: SessionId,
    mut exported: Vec<CodexExportedResponse>,
    charge: &CodexLaunchCharge,
) {
    if exported.is_empty() {
        return;
    }
    for row in &mut exported {
        charge.place(session_id, row);
    }
    let pushed = service.push_session_item(
        &session_id,
        CodexSessionInbound::ExportedResponses(exported),
    );
    if let Err(untaken) = pushed
        && let CodexSessionInbound::ExportedResponses(untaken) = *untaken
    {
        charge.charge_exported(session_id, untaken);
    }
}

impl CodexLaunchWork {
    // The response the work carries, which a work no task runs is charged by; a retry carries
    // none, since its launch keeps what it retries and charges it as it closes.
    fn into_responses(self) -> Vec<CodexCompletedResponse> {
        match self {
            Self::Place { response, .. } | Self::FileCopy { response, .. } => vec![*response],
            Self::Retry { .. } | Self::ReadRollouts => Vec::new(),
        }
    }
}

// Finish accepted copy filings and read outstanding parent appends before
// releasing unidentified work. Provider waits yield to shutdown.
async fn run_launch_work(
    service: Weak<CodexService>,
    launch: Weak<Mutex<CodexLaunchPlacement>>,
    mut work: mpsc::Receiver<CodexLaunchWork>,
    stop: CancellationToken,
    charge: CodexLaunchCharge,
) {
    let mut fallback = Some(CodexRolloutFallback::new(charge.rollouts().clone()));
    loop {
        let fallback_due = async {
            match fallback.as_mut() {
                Some(fallback) => fallback.wait_until_due().await,
                None => std::future::pending().await,
            }
        };
        let event = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            due = fallback_due => CodexLaunchEvent::FallbackDue(due),
            next = work.recv() => CodexLaunchEvent::Work(next),
        };
        let next = match event {
            CodexLaunchEvent::Work(next) => next,
            CodexLaunchEvent::FallbackDue(due) => {
                let Some(live_fallback) = fallback.as_mut() else {
                    continue;
                };
                match due {
                    CodexFallbackDue::LaunchEnded => {
                        live_fallback.read_parents(&charge, true).await;
                        fallback = None;
                    }
                    CodexFallbackDue::Parents => {
                        if let Some(service) = service.upgrade() {
                            tokio::select! {
                                biased;
                                () = stop.cancelled() => break,
                                () = read_launch_region(&service, &charge) => {}
                            }
                        }
                        live_fallback.read_parents(&charge, false).await;
                    }
                    CodexFallbackDue::Pass => {
                        let Some(live_service) = service.upgrade() else {
                            // Nothing is left to read with; the passes due are taken unread, so
                            // they do not wake the task again.
                            while live_fallback.next_pass() {}
                            continue;
                        };
                        let mut is_stopping = false;
                        tokio::select! {
                            biased;
                            () = stop.cancelled() => is_stopping = true,
                            () = read_launch_region(&live_service, &charge) => {}
                        }
                        while !is_stopping && live_fallback.next_pass() {
                            tokio::select! {
                                biased;
                                () = stop.cancelled() => {
                                    is_stopping = true;
                                    break;
                                }
                                () = live_fallback.pass(&live_service, &charge) => {}
                            }
                        }
                        if is_stopping {
                            break;
                        }
                    }
                }
                continue;
            }
        };
        let Some(next) = next else {
            break;
        };
        let Some((service, launch)) = service.upgrade().zip(launch.upgrade()) else {
            charge.charge(next.into_responses());
            continue;
        };
        if matches!(
            next,
            CodexLaunchWork::Place { .. } | CodexLaunchWork::Retry { .. }
        ) {
            tokio::select! {
                biased;
                () = stop.cancelled() => {
                    charge.charge(next.into_responses());
                    break;
                }
                () = read_launch_region(&service, &charge) => {}
            }
        }
        match next {
            CodexLaunchWork::ReadRollouts => {
                if let Some(fallback) = fallback.as_mut()
                    && fallback.is_reading()
                {
                    let read = async {
                        read_launch_region(&service, &charge).await;
                        fallback.pass(&service, &charge).await;
                    };
                    tokio::select! {
                        biased;
                        () = stop.cancelled() => break,
                        () = read => {}
                    }
                }
            }
            CodexLaunchWork::Place {
                response,
                export_number,
            } => {
                if let Some(bucket) = bucket_off_stream(&launch, *response, export_number)
                    && !place_and_read(&service, &launch, &charge, bucket, fallback.as_mut(), &stop)
                        .await
                {
                    break;
                }
            }
            CodexLaunchWork::Retry { export_number } => {
                let mut buckets = take_kept_buckets(&launch, export_number).into_iter();
                while let Some(bucket) = buckets.next() {
                    let fallback = fallback.as_mut();
                    if !place_and_read(&service, &launch, &charge, bucket, fallback, &stop).await {
                        let left = buckets.flat_map(CodexKeptBucket::into_responses).collect();
                        charge.charge(left);
                        break;
                    }
                }
            }
            CodexLaunchWork::FileCopy { copy, response } => {
                file_copy(&service, copy, &response).await;
            }
        }
    }
    work.close();
    if let Some(fallback) = fallback.as_mut() {
        fallback.read_parents(&charge, true).await;
    }
    let mut left = Vec::new();
    while let Ok(work) = work.try_recv() {
        left.extend(work.into_responses());
    }
    if !left.is_empty() {
        charge.charge(left);
    }
}

// Places `bucket` for `launch`, then, where it went off the stream, reads on its thread's rollout
// file through `fallback`, since a search inside its request reaches no export; answers `false`
// where the daemon's stop came first, the bucket charged through `charge`, the launch's, as its
// account's spend outside any session where it was not placed yet. A placement acts only once it
// waits on nothing more, so a stop that abandons it finds the bucket untouched.
async fn place_and_read(
    service: &Arc<CodexService>,
    launch: &Mutex<CodexLaunchPlacement>,
    charge: &CodexLaunchCharge,
    bucket: CodexKeptBucket,
    fallback: Option<&mut CodexRolloutFallback>,
    stop: &CancellationToken,
) -> bool {
    let responses = bucket.responses();
    let off_stream = tokio::select! {
        biased;
        () = stop.cancelled() => {
            charge.charge(responses);
            return false;
        }
        off_stream = place_bucket(service, launch, bucket) => off_stream,
    };
    let (Some(off_stream), Some(fallback)) = (off_stream, fallback) else {
        return true;
    };
    tokio::select! {
        biased;
        () = stop.cancelled() => false,
        () = fallback.read_placed(service, off_stream, charge) => true,
    }
}

// Files `response`, an exported response on `copy`'s thread, as its session's own, with its
// sighting, which the usage record passes over where the copy's stream filed it first.
async fn file_copy(
    service: &CodexService,
    copy: CodexCopyThread,
    response: &CodexCompletedResponse,
) {
    let CodexCopyThread {
        mut filing, folder, ..
    } = copy;
    let mut delta = response.meter();
    delta.sighting = response.export_sighting();
    filing.file(delta, service, &folder).await;
    response.log_read_for_price();
}

// Every live service a launch of `register` started, each once, taken out of its lock.
fn live_services(register: &CodexExports) -> Vec<Arc<CodexService>> {
    let mut services: Vec<Arc<CodexService>> = Vec::new();
    for (service, _placement) in register.placements() {
        if let Some(service) = service.upgrade()
            && !services.iter().any(|kept| Arc::ptr_eq(kept, &service))
        {
            services.push(service);
        }
    }
    services
}
