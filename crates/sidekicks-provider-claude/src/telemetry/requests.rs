//! One Claude Code process's exported requests held until its own figure could have stated them:
//! a request with an `api_request` record is inside the figure of the `result` that follows it, so
//! it is let go; one with only its span is a helper request the figure leaves out, priced once
//! its turn's `result` and two export intervals after its arrival have passed. At the process's
//! end every request is decided at once: a record no `result` followed is priced, unless a
//! streamed message is its twin, and a lone span is priced. A helper can span a lead result. A
//! record carries no message id, so its twin is the message on its model with its input and cache
//! counts, which a message states whole in its first frame and never grows.

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::time::Duration;

use lru::LruCache;

use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_provider::pricing::export_status::INTERVALS_WAITED;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use tokio::time::Instant;

use crate::capabilities::without_larger_window_mark;
use crate::telemetry::records::{ClaudeExportedRequest, ClaudeInteraction, ClaudeRequestSource};

/// How many requests a session's process holds undecided; past it the requests of the turns already
/// closed are decided at once, else the oldest is dropped unpriced.
pub(crate) const OPEN_REQUESTS_KEPT: usize = 10_000;

// Bound streamed twins, including helpers that can outlast a lead result.
const STREAMED_KEPT: usize = 256;

// How many interactions' sequences are kept for the cross-check.
const INTERACTIONS_KEPT: usize = 64;

// One message the stream showed: its id, where its frames named one, its model, and its input,
// cache-read and cache-write counts summed over its frames.
struct StreamedMessage {
    message_id: Option<String>,
    helper: Option<blake3::Hash>,
    // First priced result since this helper's latest block.
    crossed_at_ms: Option<u64>,
    model_id: ModelId,
    counts: [u64; 3],
}

// A model id as a usage row carries it.
type ModelId = FreeFormText<EVENT_FIELD_MAX_LEN>;

/// A request decided for its price.
#[derive(Debug)]
pub(crate) struct ClaudeHelperRequest {
    /// What prices it: its record's facts where it has one, else its span's.
    pub(crate) request: ClaudeExportedRequest,
    /// When it began, its span's start where it has one, in Unix milliseconds.
    pub(crate) started_at_ms: u64,
    /// The region the process's last streamed message named, `None` for no region.
    pub(crate) region: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// The sequence its interaction's span named, where it arrived.
    pub(crate) sequence: Option<u64>,
    /// How many of the process's turns had ended when it began.
    pub(crate) turns_before: u64,
}

// One request undecided: its record and span as each arrived, and when the first arrived.
struct OpenRequest {
    order: u64,
    record: Option<ClaudeExportedRequest>,
    span: Option<ClaudeExportedRequest>,
    arrived_at: Instant,
}

// One lead `result` the process wrote: when, by the wall clock and the runtime's, and how many
// came before it.
struct StatedResult {
    at_ms: u64,
    at: Instant,
    ordinal: u64,
}

/// One process's undecided requests, the `result`s that may state them, the messages its stream
/// showed, and the region its last message named.
pub(crate) struct ClaudeProcessRequests {
    export_interval: Duration,
    open_kept: usize,
    open: HashMap<String, OpenRequest>,
    // A retry of an export already decided cannot open another helper request.
    decided: LruCache<String, ()>,
    next_order: u64,
    results: VecDeque<StatedResult>,
    results_stated: u64,
    streamed: VecDeque<StreamedMessage>,
    region: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    interactions: VecDeque<ClaudeInteraction>,
    made_request_since: Option<Instant>,
    /// At least one metered frame of this turn ran at Reviewed.
    pub(super) reviewed_request: bool,
    is_overflow_logged: bool,
}

impl ClaudeProcessRequests {
    /// The requests of a process exporting every `export_interval`, holding at most `open_kept`
    /// undecided.
    pub(crate) fn new(export_interval: Duration, open_kept: usize) -> Self {
        Self {
            export_interval,
            open_kept,
            open: HashMap::new(),
            decided: LruCache::new(
                NonZeroUsize::new(open_kept).expect("the request hold is nonempty"),
            ),
            next_order: 0,
            results: VecDeque::new(),
            results_stated: 0,
            streamed: VecDeque::new(),
            region: None,
            interactions: VecDeque::new(),
            made_request_since: None,
            reviewed_request: false,
            is_overflow_logged: false,
        }
    }

    /// The process's stream showed a frame of the message `message_id` on `model_id` growing its
    /// counts by `deltas` in `region` at `now`: the message is kept, its frames summed, as the
    /// twin of a record no `result` will state, and its region kept for the helper requests
    /// priced from here on.
    pub(crate) fn streamed(
        &mut self,
        helper: Option<&str>,
        message_id: Option<&str>,
        model_id: Option<&ModelId>,
        deltas: &UsageAxisCounts,
        region: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
        now: Instant,
    ) {
        self.region = region;
        if self.made_request_since.is_none() {
            self.made_request_since = Some(now);
        }
        let Some(model_id) = model_id else {
            return;
        };
        let deltas = twin_counts(deltas);
        let helper = helper.map(|agent| blake3::hash(agent.as_bytes()));
        let known = message_id.and_then(|message_id| {
            self.streamed.iter_mut().rev().find(|message| {
                message.message_id.as_deref() == Some(message_id)
                    && message.helper == helper
                    && message.model_id == *model_id
            })
        });
        if let Some(message) = known {
            message.crossed_at_ms = None;
            for (count, delta) in message.counts.iter_mut().zip(deltas) {
                *count = count.saturating_add(delta);
            }
            return;
        }
        if self.streamed.len() >= STREAMED_KEPT {
            self.streamed.pop_front();
        }
        self.streamed.push_back(StreamedMessage {
            message_id: message_id.map(str::to_owned),
            helper,
            crossed_at_ms: None,
            model_id: model_id.clone(),
            counts: deltas,
        });
    }

    /// Begin a fresh turn even if the result omitted the model figures.
    /// Only a stated result changes the pairing of spans with known usage.
    pub(crate) fn result_received(
        &mut self,
        at_ms: u64,
        at: Instant,
        has_usage: bool,
    ) -> Option<Instant> {
        if has_usage {
            self.results.push_back(StatedResult {
                at_ms,
                at,
                ordinal: self.results_stated,
            });
            self.results_stated += 1;
            self.streamed.retain_mut(|message| {
                if message.helper.is_none() || message.message_id.is_none() {
                    return false;
                }
                message.crossed_at_ms.get_or_insert(at_ms);
                true
            });
        }
        self.reviewed_request = false;
        self.made_request_since.take()
    }

    /// Keeps the sequence of an interaction for the cross-check of the requests it held.
    pub(crate) fn interaction(&mut self, interaction: ClaudeInteraction) {
        if self.interactions.len() >= INTERACTIONS_KEPT {
            self.interactions.pop_front();
        }
        self.interactions.push_back(interaction);
    }

    /// Holds `request` beside its twin from the other signal, arrived at `now`; answers the
    /// requests a full hold decides at once.
    pub(crate) fn take(
        &mut self,
        request: ClaudeExportedRequest,
        now: Instant,
    ) -> Vec<ClaudeHelperRequest> {
        if self.decided.contains(&request.request_id) {
            return Vec::new();
        }
        let decided = if self.open.contains_key(&request.request_id) {
            Vec::new()
        } else {
            self.make_room()
        };
        let order = self.next_order;
        let open = self
            .open
            .entry(request.request_id.clone())
            .or_insert_with(|| OpenRequest {
                order,
                record: None,
                span: None,
                arrived_at: now,
            });
        if open.order == order {
            self.next_order += 1;
        }
        match request.source {
            ClaudeRequestSource::Record => open.record = Some(request),
            ClaudeRequestSource::Span => open.span = Some(request),
        }
        decided
    }

    /// Decides every request whose turn's `result` and two export intervals after its own
    /// arrival have passed by `now`: one with a record is let go, and one with its span alone is
    /// answered for its price.
    pub(crate) fn take_due(&mut self, now: Instant) -> Vec<ClaudeHelperRequest> {
        let wait = self.export_interval * INTERVALS_WAITED;
        let results = &self.results;
        let due: Vec<String> = self
            .open
            .iter()
            .filter(|(_, open)| {
                stating_result(results, open.ended_at_ms())
                    .is_some_and(|result| now >= result.at.max(open.arrived_at) + wait)
            })
            .map(|(request_id, _)| request_id.clone())
            .collect();
        let decided = self.decide_stated(&due);
        self.forget_old_results();
        decided
    }

    /// Decides every request at the process's end: a record a `result` stated is let go, one no
    /// `result` stated is priced unless the stream showed its twin, and a lone span is priced.
    pub(crate) fn take_all(&mut self) -> Vec<ClaudeHelperRequest> {
        let mut opens: Vec<OpenRequest> = self.open.drain().map(|(_, open)| open).collect();
        opens.sort_by_key(|open| open.order);
        let mut decided = Vec::new();
        for open in opens {
            let is_priced = match &open.record {
                None => true,
                Some(record) => {
                    stating_result(&self.results, open.ended_at_ms()).is_none()
                        && !self.claim_twin(record, open.started_at_ms(), open.ended_at_ms())
                }
            };
            if is_priced {
                decided.push(self.helper(open));
            }
        }
        self.results.clear();
        decided
    }

    // Decides each of `request_ids`, each stated by a `result`: a record is let go, a lone span
    // answered for its price.
    fn decide_stated(&mut self, request_ids: &[String]) -> Vec<ClaudeHelperRequest> {
        let mut opens: Vec<OpenRequest> = request_ids
            .iter()
            .filter_map(|request_id| {
                let open = self.open.remove(request_id)?;
                self.decided.put(request_id.clone(), ());
                Some(open)
            })
            .collect();
        opens.sort_by_key(|open| open.order);
        opens
            .into_iter()
            .filter(|open| open.record.is_none())
            .map(|open| self.helper(open))
            .collect()
    }

    // Makes room for one more request when the hold is full: the requests of the turns already
    // closed are decided at once, logged once per process; with none closed, the oldest is
    // dropped unpriced and logged with its request id.
    fn make_room(&mut self) -> Vec<ClaudeHelperRequest> {
        if self.open.len() < self.open_kept {
            return Vec::new();
        }
        let results = &self.results;
        let closed: Vec<String> = self
            .open
            .iter()
            .filter(|(_, open)| stating_result(results, open.ended_at_ms()).is_some())
            .map(|(request_id, _)| request_id.clone())
            .collect();
        if !closed.is_empty() {
            if !self.is_overflow_logged {
                self.is_overflow_logged = true;
                tracing::warn!(
                    held = self.open.len(),
                    "a claude code process holds its most exported requests; its closed turns' \
                     requests are decided at once"
                );
            }
            return self.decide_stated(&closed);
        }
        let oldest = self
            .open
            .iter()
            .min_by_key(|(_, open)| open.order)
            .map(|(request_id, _)| request_id.clone());
        if let Some(request_id) = oldest {
            self.open.remove(&request_id);
            tracing::warn!(
                request_id = request_id.as_str(),
                "a claude code process holds its most exported requests with no turn closed; \
                 its oldest is dropped unpriced"
            );
        }
        Vec::new()
    }

    // The decided request `open`, priced from its record where it has one, else its span, begun
    // at its span's start where it has one.
    fn helper(&self, open: OpenRequest) -> ClaudeHelperRequest {
        let started_at_ms = open.started_at_ms();
        let OpenRequest { record, span, .. } = open;
        let trace_id = span.as_ref().map(|span| span.trace_id.clone());
        let request = record
            .or(span)
            .expect("an open request holds its record or its span");
        let sequence = trace_id.and_then(|trace_id| {
            self.interactions
                .iter()
                .rev()
                .find(|interaction| interaction.trace_id == trace_id)
                .map(|interaction| interaction.sequence)
        });
        // The `result`s before the oldest one kept all came before the request began.
        let turns_before = self
            .results
            .iter()
            .rev()
            .find(|result| result.at_ms <= started_at_ms)
            .map_or_else(
                || {
                    self.results
                        .front()
                        .map_or(self.results_stated, |result| result.ordinal)
                },
                |result| result.ordinal + 1,
            );
        ClaudeHelperRequest {
            request,
            started_at_ms,
            region: self.region.clone(),
            sequence,
            turns_before,
        }
    }

    // A helper without a later correction can match only a record spanning the result
    // that followed its last block. Prefer an exact model over a window-mark variant.
    fn claim_twin(
        &mut self,
        record: &ClaudeExportedRequest,
        started_at_ms: u64,
        ended_at_ms: u64,
    ) -> bool {
        let counts = twin_counts(&record.counts);
        let helper = record
            .agent_id
            .as_ref()
            .map(|agent| blake3::hash(agent.as_bytes()));
        let model = without_larger_window_mark(record.model_id.as_str());
        let index = self
            .streamed
            .iter()
            .enumerate()
            .filter(|(_, message)| {
                message.counts == counts
                    && helper.is_none_or(|id| message.helper == Some(id))
                    && message
                        .crossed_at_ms
                        .is_none_or(|at| started_at_ms <= at && at < ended_at_ms)
                    && without_larger_window_mark(message.model_id.as_str()) == model
            })
            .min_by_key(|(_, message)| {
                (
                    message.model_id != record.model_id,
                    message.crossed_at_ms.is_some(),
                )
            })
            .map(|(index, _)| index);
        let Some(index) = index else {
            return false;
        };
        self.streamed.remove(index);
        true
    }

    // Retain the latest result even after draining the batch. A late API record
    // covered by that result must never become a new charge at shutdown.
    fn forget_old_results(&mut self) {
        let oldest = self.open.values().map(OpenRequest::ended_at_ms).min();
        while self.results.len() > 1
            && self
                .results
                .front()
                .is_some_and(|result| oldest.is_none_or(|end| result.at_ms < end))
        {
            self.results.pop_front();
        }
    }
}

impl OpenRequest {
    // A record can omit the duration even when the span names the exact start.
    fn started_at_ms(&self) -> u64 {
        self.span
            .as_ref()
            .or(self.record.as_ref())
            .map_or(0, |request| request.started_at_ms)
    }

    // When it ended, by the latest of its record and span.
    fn ended_at_ms(&self) -> u64 {
        self.record
            .iter()
            .chain(&self.span)
            .map(|request| request.ended_at_ms)
            .max()
            .unwrap_or(0)
    }
}

// The first `result` written at or after `ended_at_ms`, the one stating a request that ended
// then.
fn stating_result(results: &VecDeque<StatedResult>, ended_at_ms: u64) -> Option<&StatedResult> {
    results.iter().find(|result| result.at_ms >= ended_at_ms)
}

// The counts a message and its record share and its later frames never grow: input, cache reads
// and cache writes, an absent count reading as zero.
fn twin_counts(counts: &UsageAxisCounts) -> [u64; 3] {
    [counts.input, counts.cached_input, counts.cache_write_input].map(|count| count.unwrap_or(0))
}
