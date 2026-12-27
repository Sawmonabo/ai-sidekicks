//! Walk an off-stream thread's reported ancestry and retain unresolved exports
//! for a bounded retry. A review needs its parent's own forwarded record. Neither
//! a live session nor an approval window can claim an anonymous worker.
//! When a queue closes or fills, the authenticated launch recovers the original
//! session if known and otherwise preserves the payer's lifetime spend.

use std::collections::VecDeque;
use std::mem;
use std::sync::{Arc, Mutex};

use serde_json::{Map, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::pricing::export_status::INTERVALS_WAITED;
use sidekicks_std::mutex_lock::lock;
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::pricing::read_region_word;
use crate::service::supervisor::CodexService;
use crate::telemetry::completed_response::{CodexCompletedResponse, SSE_EVENT_NAME};
use crate::telemetry::drain::push_exported_responses;
use crate::telemetry::exported_response::{CodexExportedResponse, CodexOffStreamPlacement};
use crate::telemetry::exports::CODEX_EXPORT_INTERVAL;
use crate::telemetry::sessionless_spend::CodexLaunchCharge;
use crate::thread::ancestry::{
    CodexInternalThread, CodexThreadPlacement, CodexUnplacedThread, place_codex_thread,
};
use crate::thread::view::{CodexThreadFile, request_thread_file};

pub(crate) mod join;

/// How many threads one launch remembers the placement of, how many failed walks it marks and
/// how many lookups of a thread's file it remembers; past any the oldest is forgotten.
pub(crate) const PLACEMENTS_KEPT: usize = 64;

/// How many responses one launch keeps and holds together while their threads cannot be placed
/// yet, about 200 B each; past it the oldest is charged as its account's spend outside any
/// session.
pub(crate) const KEPT_RESPONSES: usize = 1_000;

/// The ancestry cache, recent failures, pending exports and their launch.
pub(crate) struct CodexLaunchPlacement {
    // Oldest first, as `kept`, `held`, `failed_walks` and `looked_up` are, each thread once.
    placements: VecDeque<CodexPlacedThread>,
    // Each thread whose walk failed and when it may be walked again.
    failed_walks: VecDeque<(String, Instant)>,
    // Each thread Codex's lookup answered, and whether it names a file for it.
    looked_up: VecDeque<(String, bool)>,
    kept: VecDeque<CodexKeptResponse>,
    held: VecDeque<CodexKeptResponse>,
    charge: CodexLaunchCharge,
    is_closed: bool,
}

// A cached answer for one thread.
struct CodexPlacedThread {
    thread_id: String,
    placed: CodexCachedPlacement,
}

// Where a placed thread's responses go.
#[derive(Clone)]
enum CodexCachedPlacement {
    // Below `session_thread`, a thread a session holds, through `child_thread`.
    Below {
        session_thread: String,
        child_thread: String,
    },
    // Nowhere, ever: Codex keeps no file for the thread and holds it neither loaded nor stored, so
    // its responses are its account's spend outside any session.
    Sessionless(Option<CodexInternalThread>),
}

// A response whose thread could not be placed yet: the export it came in, and whether a walk
// already found its thread not listed.
struct CodexKeptResponse {
    response: CodexCompletedResponse,
    export_number: u64,
    is_unlisted: bool,
}

// What Codex's lookup of an unlisted thread answered, or that it failed.
enum CodexUnlistedThread {
    Fileless(Option<CodexInternalThread>),
    Filed,
    LookupFailed,
}

/// The responses of one thread a launch places together, oldest first, never empty.
pub(crate) struct CodexKeptBucket(Vec<CodexKeptResponse>);

/// A thread no session streams that a bucket was placed on off the stream: the session it went
/// to, where, and when its newest response was observed, in Unix milliseconds, zero where none
/// carries a time.
pub(crate) struct CodexOffStreamThread {
    /// The session the bucket went to.
    pub(crate) session_id: SessionId,
    /// The thread's id.
    pub(crate) thread_id: String,
    /// Where it was placed.
    pub(crate) placed: CodexOffStreamPlacement,
    /// When its newest response was observed.
    pub(crate) observed_at_ms: u64,
}

impl CodexLaunchPlacement {
    /// The placement state of a new launch, whose responses no session will hold are charged
    /// through `charge`.
    pub(crate) fn new(charge: CodexLaunchCharge) -> Self {
        Self {
            placements: VecDeque::new(),
            failed_walks: VecDeque::new(),
            looked_up: VecDeque::new(),
            kept: VecDeque::new(),
            held: VecDeque::new(),
            charge,
            is_closed: false,
        }
    }

    /// Closes the launch as it ends or the daemon stops: charges every response it keeps or
    /// holds, and from here on charges each one a placement would keep or hold.
    pub(crate) fn close(&mut self) {
        self.is_closed = true;
        let left: Vec<CodexCompletedResponse> = mem::take(&mut self.kept)
            .into_iter()
            .chain(mem::take(&mut self.held))
            .map(|left| left.response)
            .collect();
        if !left.is_empty() {
            self.charge.charge(left);
        }
    }

    // Where `thread_id` was placed.
    fn cached(&self, thread_id: &str) -> Option<CodexCachedPlacement> {
        self.placements
            .iter()
            .find(|placed| placed.thread_id == thread_id)
            .map(|placed| placed.placed.clone())
    }

    // Remembers where `thread_id` was placed, the oldest forgotten past the bound.
    fn cache(&mut self, thread_id: &str, placed: CodexCachedPlacement) {
        self.forget(thread_id);
        if self.placements.len() >= PLACEMENTS_KEPT {
            self.placements.pop_front();
        }
        self.placements.push_back(CodexPlacedThread {
            thread_id: thread_id.to_owned(),
            placed,
        });
    }

    // Forgets where `thread_id` was placed.
    fn forget(&mut self, thread_id: &str) {
        self.placements
            .retain(|placed| placed.thread_id != thread_id);
    }

    // Marks `thread_id`'s walk failed at `now`, so it is not walked again for two export
    // intervals; the oldest mark is forgotten past the bound.
    fn mark_failed_walk(&mut self, thread_id: &str, now: Instant) {
        self.failed_walks
            .retain(|(failed, _until)| failed != thread_id);
        if self.failed_walks.len() >= PLACEMENTS_KEPT {
            self.failed_walks.pop_front();
        }
        let until = now + CODEX_EXPORT_INTERVAL * INTERVALS_WAITED;
        self.failed_walks.push_back((thread_id.to_owned(), until));
    }

    // Whether `thread_id`'s walk failed less than two export intervals before `now`.
    fn is_walk_failing(&mut self, thread_id: &str, now: Instant) -> bool {
        self.failed_walks.retain(|(_failed, until)| *until > now);
        self.failed_walks
            .iter()
            .any(|(failed, _until)| failed == thread_id)
    }

    // Whether Codex's lookup named a file for `thread_id`, `None` where none answered.
    fn is_filed(&self, thread_id: &str) -> Option<bool> {
        self.looked_up
            .iter()
            .find(|(looked_up, _is_filed)| looked_up == thread_id)
            .map(|(_looked_up, is_filed)| *is_filed)
    }

    // Remembers what Codex's lookup answered for `thread_id`, the oldest forgotten past the bound.
    fn remember_lookup(&mut self, thread_id: &str, is_filed: bool) {
        self.looked_up
            .retain(|(looked_up, _is_filed)| looked_up != thread_id);
        if self.looked_up.len() >= PLACEMENTS_KEPT {
            self.looked_up.pop_front();
        }
        self.looked_up.push_back((thread_id.to_owned(), is_filed));
    }

    // Whether a response on `thread_id` is kept, so a new one waits for the retry beside it.
    fn is_kept(&self, thread_id: &str) -> bool {
        self.kept
            .iter()
            .any(|kept| kept.response.conversation_id == thread_id)
    }

    // Keeps each of `responses` for the next retry; a closed launch charges them at once.
    fn keep(&mut self, responses: impl IntoIterator<Item = CodexKeptResponse>) {
        for kept in responses {
            if self.is_closed {
                self.charge.charge(vec![kept.response]);
                continue;
            }
            self.make_room();
            self.kept.push_back(kept);
        }
    }

    // Holds each of `responses`, of a thread Codex keeps a file for that nothing places yet, until
    // a later response of its thread is placed; a closed launch charges them at once.
    fn hold(&mut self, responses: impl IntoIterator<Item = CodexKeptResponse>) {
        for held in responses {
            if self.is_closed {
                self.charge.charge(vec![held.response]);
                continue;
            }
            self.make_room();
            self.held.push_back(held);
        }
    }

    // Charges the oldest held response, else the oldest kept one, while the two fill the bound.
    fn make_room(&mut self) {
        if self.kept.len() + self.held.len() < KEPT_RESPONSES {
            return;
        }
        if let Some(pushed_out) = self.held.pop_front().or_else(|| self.kept.pop_front()) {
            self.charge.charge(vec![pushed_out.response]);
        }
    }

    // Takes the responses held for `thread_id`, oldest first.
    fn take_held(&mut self, thread_id: &str) -> Vec<CodexKeptResponse> {
        let (taken, held): (VecDeque<_>, VecDeque<_>) = mem::take(&mut self.held)
            .into_iter()
            .partition(|held| held.response.conversation_id == thread_id);
        self.held = held;
        taken.into()
    }

    // Takes every kept response that came before the export numbered `export_number`, by thread,
    // each thread's held responses first, then its kept ones, oldest first.
    fn take_kept_before(&mut self, export_number: u64) -> Vec<Vec<CodexKeptResponse>> {
        let (before, after): (VecDeque<_>, VecDeque<_>) = mem::take(&mut self.kept)
            .into_iter()
            .partition(|kept| kept.export_number < export_number);
        self.kept = after;
        let mut buckets: Vec<Vec<CodexKeptResponse>> = Vec::new();
        for kept in before {
            if let Some(bucket) = buckets.iter_mut().find(|bucket| {
                bucket.first().map(|first| &first.response.conversation_id)
                    == Some(&kept.response.conversation_id)
            }) {
                bucket.push(kept);
            } else {
                let mut bucket = self.take_held(&kept.response.conversation_id);
                bucket.push(kept);
                buckets.push(bucket);
            }
        }
        buckets
    }
}

impl CodexKeptBucket {
    /// A copy of the bucket's responses, which its placer charges should a stop abandon it.
    pub(crate) fn responses(&self) -> Vec<CodexCompletedResponse> {
        self.0.iter().map(|kept| kept.response.clone()).collect()
    }

    /// The bucket's responses, which its placer charges should a stop come before it.
    pub(crate) fn into_responses(self) -> Vec<CodexCompletedResponse> {
        self.0.into_iter().map(|kept| kept.response).collect()
    }
}

/// The bucket of `response` of the export numbered `export_number`, on a thread no session
/// streams, to place now, with the responses held for its thread; `None` where its thread already
/// has kept responses, beside which it is kept on `launch` for its next export's retry.
pub(crate) fn bucket_off_stream(
    launch: &Mutex<CodexLaunchPlacement>,
    response: CodexCompletedResponse,
    export_number: u64,
) -> Option<CodexKeptBucket> {
    let kept = CodexKeptResponse {
        response,
        export_number,
        is_unlisted: false,
    };
    let mut placement = lock(launch);
    if placement.is_kept(&kept.response.conversation_id) {
        placement.keep([kept]);
        return None;
    }
    let mut bucket = placement.take_held(&kept.response.conversation_id);
    bucket.push(kept);
    Some(CodexKeptBucket(bucket))
}

/// Takes each thread's responses `launch` kept before the export numbered `export_number`, with
/// the responses held for it, one bucket per thread, for the retry to place.
pub(crate) fn take_kept_buckets(
    launch: &Mutex<CodexLaunchPlacement>,
    export_number: u64,
) -> Vec<CodexKeptBucket> {
    lock(launch)
        .take_kept_before(export_number)
        .into_iter()
        .map(CodexKeptBucket)
        .collect()
}

/// Places `bucket`, the responses of one thread, on the session holding the thread, from the
/// cache while what it names still holds, else by walking its parents once; a thread whose walk
/// failed in the last two export intervals is kept unwalked, a thread not listed after an earlier
/// walk found it so, or whose file Codex named, gets a source lookup, and one whose walk fails is kept
/// again. A thread with no held ancestor, or one the cache holds as no session's, is charged as
/// its account's spend outside any session. Answers the thread where it was placed off the stream.
pub(crate) async fn place_bucket(
    service: &Arc<CodexService>,
    launch: &Mutex<CodexLaunchPlacement>,
    bucket: CodexKeptBucket,
) -> Option<CodexOffStreamThread> {
    let bucket = bucket.0;
    let thread_id = bucket
        .first()
        .map(|kept| kept.response.conversation_id.clone())?;
    if let Some(session_id) = service.session_of_thread(&thread_id) {
        return push_bucket(service, launch, session_id, bucket, None);
    }
    let cached = lock(launch).cached(&thread_id);
    match cached {
        Some(CodexCachedPlacement::Below {
            session_thread,
            child_thread,
        }) => {
            if let Some(session_id) = service.session_of_thread(&session_thread) {
                let placed = CodexOffStreamPlacement::BelowThread {
                    session_thread,
                    child_thread,
                };
                return push_bucket(service, launch, session_id, bucket, Some(&placed));
            }
            lock(launch).forget(&thread_id);
        }
        Some(CodexCachedPlacement::Sessionless(worker)) => {
            let responses = bucket.into_iter().map(|kept| kept.response).collect();
            lock(launch).charge.charge_fileless(responses, worker);
            return None;
        }
        None => {}
    }
    if lock(launch).is_walk_failing(&thread_id, Instant::now()) {
        lock(launch).keep(bucket);
        return None;
    }
    let walked = match service.connection() {
        Ok(connection) => {
            place_codex_thread(&connection, &thread_id, |thread| {
                service.session_of_thread(thread)
            })
            .await
        }
        Err(error) => Err(error),
    };
    match walked {
        Ok(CodexThreadPlacement::Internal(worker)) => {
            fileless(launch, &thread_id, bucket, Some(worker));
            None
        }
        Ok(CodexThreadPlacement::Streamed) => {
            if let Some(session_id) = service.session_of_thread(&thread_id) {
                return push_bucket(service, launch, session_id, bucket, None);
            }
            // Left its session between the walk's look and this one: walked again later.
            lock(launch).keep(bucket);
            None
        }
        Ok(CodexThreadPlacement::BelowSession {
            session_id,
            session_thread,
            child_thread,
        }) => {
            lock(launch).cache(
                &thread_id,
                CodexCachedPlacement::Below {
                    session_thread: session_thread.clone(),
                    child_thread: child_thread.clone(),
                },
            );
            let placed = CodexOffStreamPlacement::BelowThread {
                session_thread,
                child_thread,
            };
            push_bucket(service, launch, session_id, bucket, Some(&placed))
        }
        Ok(CodexThreadPlacement::Unplaced(
            CodexUnplacedThread::NoHeldAncestor | CodexUnplacedThread::Loop,
        )) => {
            charge_sessionless(launch, bucket);
            None
        }
        Ok(CodexThreadPlacement::Unplaced(CodexUnplacedThread::NotListed)) => {
            // A thread Codex named a file for is walked once per bucket, never twice.
            let is_filed = lock(launch).is_filed(&thread_id) == Some(true);
            if is_filed || bucket.iter().any(|kept| kept.is_unlisted) {
                return place_unlisted(service, launch, &thread_id, bucket).await;
            }
            let unlisted = bucket.into_iter().map(|kept| CodexKeptResponse {
                is_unlisted: true,
                ..kept
            });
            lock(launch).keep(unlisted);
            None
        }
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                conversation_id = thread_id.as_str(),
                "a codex completed response's thread could not be walked; it is kept"
            );
            let mut placement = lock(launch);
            placement.mark_failed_walk(&thread_id, Instant::now());
            placement.keep(bucket);
            None
        }
    }
}

/// Reads, once per launch, at its first export, the region `charge`, the launch's, charges at:
/// the region of `service`'s settings for no folder, since no response names the session whose
/// settings ran it. A read that fails leaves the unknown host's region in force and is tried again
/// at the launch's next export.
pub(crate) async fn read_launch_region(service: &CodexService, charge: &CodexLaunchCharge) {
    if charge.is_region_read() {
        return;
    }
    match read_region_word(service, None).await {
        Ok(region) => charge.keep_region(region),
        Err(error) => tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "a codex service's region could not be read; its spend outside any session is held"
        ),
    }
}

/// Reports `response` refused under the account it ran on, naming its thread and `reason`.
pub(crate) fn refuse_response(response: &CodexCompletedResponse, reason: &str) {
    refuse_unplaced(
        &response.conversation_id,
        response.provider_account_id.clone(),
        reason,
    );
}

/// Reports one refused response on `thread_id` under `provider_account_id`, naming the thread and
/// `reason`, which completes "because", never a value its records carry.
pub(crate) fn refuse_unplaced(
    thread_id: &str,
    provider_account_id: Option<ProviderAccountId>,
    reason: &str,
) {
    let mut details = Map::new();
    details.insert("threadId".to_owned(), json!(thread_id));
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id,
        kind: DriverDiagnosticKind::TelemetryRecordRefused,
        raw_wire_type: Some(SSE_EVENT_NAME.to_owned()),
        disposition_reason: format!("A completed response could not be placed because {reason}."),
        details,
    });
}

impl Drop for CodexLaunchPlacement {
    // A launch dropped unclosed, which only a register dropped without its stop leaves, refuses
    // what it kept and held, so each is reported.
    fn drop(&mut self) {
        for left in self.kept.iter().chain(&self.held) {
            refuse_response(
                &left.response,
                "its launch ended before its thread could be placed",
            );
        }
    }
}

// A thread may overlap another session's approval or turn without belonging to
// either. A file can still establish ancestry later. Missing evidence cannot.
async fn place_unlisted(
    service: &CodexService,
    launch: &Mutex<CodexLaunchPlacement>,
    thread_id: &str,
    bucket: Vec<CodexKeptResponse>,
) -> Option<CodexOffStreamThread> {
    match lookup_unlisted_thread(service, launch, thread_id).await {
        CodexUnlistedThread::Fileless(worker) => fileless(launch, thread_id, bucket, worker),
        CodexUnlistedThread::Filed => lock(launch).hold(bucket),
        CodexUnlistedThread::LookupFailed => {
            let mut placement = lock(launch);
            placement.mark_failed_walk(thread_id, Instant::now());
            placement.keep(bucket);
        }
    }
    None
}

fn fileless(
    launch: &Mutex<CodexLaunchPlacement>,
    thread_id: &str,
    bucket: Vec<CodexKeptResponse>,
    worker: Option<CodexInternalThread>,
) {
    let mut placement = lock(launch);
    if let Some(source) = &worker {
        placement.charge.joins().worker(thread_id, source.clone());
    }
    placement.cache(thread_id, CodexCachedPlacement::Sessionless(worker.clone()));
    placement.charge.charge_fileless(
        bucket.into_iter().map(|kept| kept.response).collect(),
        worker,
    );
}

// Remember whether Codex keeps a file, retrying a failed lookup on the next export.
async fn lookup_unlisted_thread(
    service: &CodexService,
    launch: &Mutex<CodexLaunchPlacement>,
    thread_id: &str,
) -> CodexUnlistedThread {
    let remembered = lock(launch).is_filed(thread_id);
    let is_filed = if let Some(is_filed) = remembered {
        is_filed
    } else {
        let looked_up = match service.connection() {
            Ok(connection) => request_thread_file(&connection, thread_id).await,
            Err(error) => Err(error),
        };
        match looked_up {
            Ok(CodexThreadFile::Internal(worker)) => {
                return CodexUnlistedThread::Fileless(Some(worker));
            }
            Ok(file) => {
                let is_filed = matches!(file, CodexThreadFile::At(_));
                lock(launch).remember_lookup(thread_id, is_filed);
                is_filed
            }
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    conversation_id = thread_id,
                    "an unlisted codex thread's rollout could not be looked up"
                );
                return CodexUnlistedThread::LookupFailed;
            }
        }
    };
    if is_filed {
        CodexUnlistedThread::Filed
    } else {
        CodexUnlistedThread::Fileless(None)
    }
}

// Charges `bucket`'s responses as their accounts' spend outside any session.
fn charge_sessionless(launch: &Mutex<CodexLaunchPlacement>, bucket: Vec<CodexKeptResponse>) {
    let responses = bucket.into_iter().map(|kept| kept.response).collect();
    lock(launch).charge.charge(responses);
}

// Pushes `bucket` onto `session_id`'s queue as one hand-over, each placed at `placed`; answers
// its thread where it was placed off the stream.
fn push_bucket(
    service: &CodexService,
    launch: &Mutex<CodexLaunchPlacement>,
    session_id: SessionId,
    bucket: Vec<CodexKeptResponse>,
    placed: Option<&CodexOffStreamPlacement>,
) -> Option<CodexOffStreamThread> {
    let off_stream = placed.and_then(|placed| {
        let first = bucket.first()?;
        Some(CodexOffStreamThread {
            session_id,
            thread_id: first.response.conversation_id.clone(),
            placed: placed.clone(),
            observed_at_ms: bucket
                .iter()
                .map(|kept| kept.response.observed_at_ms)
                .max()
                .unwrap_or_default(),
        })
    });
    let exported = bucket
        .into_iter()
        .map(|kept| CodexExportedResponse {
            response: kept.response,
            placed: placed.cloned(),
            rollout: None,
        })
        .collect();
    let charge = lock(launch).charge.clone();
    if let Some(child) = &off_stream {
        charge.joins().helper(&child.thread_id, session_id);
    }
    push_exported_responses(service, session_id, exported, &charge);
    off_stream
}
