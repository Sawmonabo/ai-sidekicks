//! Count each response once across its blocks, native replays and transcript copies.
//! Only a routed assistant block can authorize a mirror reading for an ordinary run.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock};

use lru::LruCache;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_TOKEN_MAX_LEN;
use sidekicks_contracts::run::queued::RunSettingSource;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_provider::usage_delta_accountant::{
    CumulativeUsageReading, MeteredUsageDelta, UsageAxisCounts, UsageRequestFacts, combine_count,
    meter_from_zero,
};
use uuid::Uuid;

use super::{ClaudeMeteredReading, command_fork};
use crate::DESCRIPTOR;
use crate::session::state::{ClaudeRoutableFrame, ClaudeSessionRoutingBand};
use crate::session::transport::declarations::{
    ClaudeMessageRequestFacts, ClaudeMessageUsageObservation,
};

/// Grow on demand to the same bound as command replay, including for an ordinary helper.
pub(crate) fn response_cache<K: Eq + Hash, V>() -> LruCache<K, V> {
    LruCache::sparse(NonZeroUsize::new(command_fork::MAX_ROWS).expect("nonzero replay bound"))
}

/// The block, its routed agent and the API response must agree across both channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RequestRow {
    uuid: Uuid,
    /// The response shared by all blocks on this agent.
    pub(crate) response: Response,
}

/// A mirror can precede the routed helper block or raise a response already charged.
pub(crate) enum MirroredUsage {
    /// Preserve only the position of this block until its identity is confirmed.
    Waiting,
    /// Growth over all prior readings for a confirmed response.
    Growth(Box<MeteredUsageDelta>),
}

/// A single model request on one process thread, shared by all blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Response {
    agent: Option<blake3::Hash>,
    message: blake3::Hash,
}

impl Response {
    /// Derive a bounded key from the resolved helper and the provider response.
    pub(crate) fn new(agent: Option<&str>, message: blake3::Hash) -> Self {
        Self {
            agent: agent.map(|id| blake3::hash(id.as_bytes())),
            message,
        }
    }
}

impl RequestRow {
    /// Fingerprint wire IDs without retaining the source frame.
    pub(crate) fn new(uuid: Uuid, agent: Option<&str>, message: blake3::Hash) -> Self {
        Self {
            uuid,
            response: Response::new(agent, message),
        }
    }

    /// All blocks of the same request share this key.
    pub(crate) fn message(self) -> blake3::Hash {
        self.response.message
    }
}

#[derive(Debug)]
struct Reading {
    // The accepted task start, independent of later registrations under the same agent id.
    invocation: Option<Arc<OnceLock<()>>>,
    counts: UsageAxisCounts,
    request: ClaudeMessageRequestFacts,
    settled: bool,
}

/// A helper response's context reading before billing normalization.
#[derive(Debug)]
pub(crate) struct ClaudeHelperContext {
    /// The response whose final counts can arrive in a later mirror.
    pub(crate) response: blake3::Hash,
    /// Only a new routed response can replace the one shown.
    pub(crate) is_first: bool,
    /// The task start matched to this response.
    pub(crate) invocation: Arc<OnceLock<()>>,
    /// Raw request figures, never a metered interval.
    pub(crate) counts: UsageAxisCounts,
    /// Model of the response, when supplied.
    pub(crate) model_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
}

#[derive(Debug)]
struct Thread {
    total: UsageAxisCounts,
    confirmed: UsageAxisCounts,
    last_request: UsageRequestFacts,
}

/// The process's metering ledger. A helper can finish before its last correction arrives.
#[derive(Debug)]
pub(crate) struct ClaudeThreadUsageTally {
    threads: HashMap<String, Thread>,
    rows: LruCache<RequestRow, ()>,
    waiting: LruCache<RequestRow, Box<ClaudeMessageUsageObservation>>,
    readings: LruCache<Response, Box<Reading>>,
    /// Session registration has no frame of its own to carry released readings.
    pub(super) unrouted: Vec<ClaudeMeteredReading>,
}

impl Default for ClaudeThreadUsageTally {
    fn default() -> Self {
        Self {
            threads: HashMap::new(),
            rows: response_cache(),
            waiting: response_cache(),
            readings: response_cache(),
            unrouted: Vec::new(),
        }
    }
}

impl ClaudeThreadUsageTally {
    pub(super) fn release(&mut self, helper: &str) {
        self.threads.remove(helper);
    }

    fn thread(&mut self, id: &str, base: UsageAxisCounts) -> &mut Thread {
        self.threads.entry(id.to_owned()).or_insert_with(|| Thread {
            total: base,
            confirmed: base,
            last_request: UsageRequestFacts::default(),
        })
    }
}

impl ClaudeMessageRequestFacts {
    // A partial update can omit selectors the earlier block supplied.
    fn raise(&mut self, read: &Self) {
        let larger = |so_far, read| combine_count(so_far, read, u64::max);
        self.cache_write_extended_tokens = larger(
            self.cache_write_extended_tokens,
            read.cache_write_extended_tokens,
        );
        self.web_search_requests = larger(self.web_search_requests, read.web_search_requests);
        if read.model_id.is_some() {
            self.model_id.clone_from(&read.model_id);
        }
        if read.speed.is_some() {
            self.speed.clone_from(&read.speed);
        }
        if read.processing_region.is_some() {
            self.processing_region.clone_from(&read.processing_region);
        }
    }
}

impl ClaudeMessageUsageObservation {
    /// Raises this message to its `later` reading: the larger counts, cache write and searches,
    /// retaining selectors omitted from a later partial reading.
    pub(crate) fn raise(&mut self, later: &ClaudeMessageUsageObservation) {
        self.counts = self.counts.larger(later.counts);
        self.request.raise(&later.request);
    }

    /// What prices this message's whole request, its whole cache write and searches included.
    pub(crate) fn whole_request(&self) -> UsageRequestFacts {
        UsageRequestFacts {
            cache_write_extended_tokens: self.request.cache_write_extended_tokens,
            web_search_requests: self.request.web_search_requests,
            ..request_selectors(&self.message_id, &self.request)
        }
    }
}

// How far a message's figure so far grew at this reading, the whole figure where none was read
// before; absent where this reading carries none.
fn growth(so_far: Option<u64>, read: Option<u64>) -> Option<u64> {
    read.map(|read| read.saturating_sub(so_far.unwrap_or(0)))
}

// The message `message_id`'s request key and selectors, with no count.
fn request_selectors(message_id: &str, request: &ClaudeMessageRequestFacts) -> UsageRequestFacts {
    UsageRequestFacts {
        model_id: request.model_id.clone(),
        request_key: BoundedText::new(message_id.to_owned()),
        speed: request.speed.clone(),
        processing_region: request.processing_region.clone(),
        ..UsageRequestFacts::default()
    }
}

impl Reading {
    fn new(invocation: Option<Arc<OnceLock<()>>>) -> Self {
        Self {
            invocation,
            counts: UsageAxisCounts::default(),
            request: ClaudeMessageRequestFacts::default(),
            settled: false,
        }
    }

    fn context(&self, response: Response, is_first: bool) -> Option<ClaudeHelperContext> {
        Some(ClaudeHelperContext {
            response: response.message,
            is_first,
            invocation: Arc::clone(self.invocation.as_ref()?),
            counts: self.counts,
            model_id: self.request.model_id.clone(),
        })
    }

    // A block, a native replay or a mirror only pays the growth over this response's maxima.
    fn observe(
        &mut self,
        message: &ClaudeMessageUsageObservation,
    ) -> Option<(UsageAxisCounts, UsageRequestFacts)> {
        if self.settled {
            return None;
        }
        let before = &self.request;
        let after = &message.request;
        if matches!((&before.model_id, &after.model_id), (Some(a), Some(b)) if a != b) {
            return None;
        }
        let counts = message.counts.uncovered_by(self.counts);
        let cache_write_extended_tokens = growth(
            before.cache_write_extended_tokens,
            after.cache_write_extended_tokens,
        );
        let web_search_requests = growth(before.web_search_requests, after.web_search_requests);
        self.request.raise(after);
        self.counts = self.counts.larger(message.counts);
        let request = UsageRequestFacts {
            model_source: self
                .request
                .model_id
                .as_ref()
                .filter(|model| model.as_str().chars().count() <= PROVIDER_WIRE_TOKEN_MAX_LEN)
                .map(|_| RunSettingSource::Execution),
            cache_write_extended_tokens,
            web_search_requests,
            ..request_selectors(&message.message_id, &self.request)
        };
        Some((counts, request))
    }
}

impl ClaudeSessionRoutingBand {
    fn invocation(&self, helper: Option<&str>) -> Option<Arc<OnceLock<()>>> {
        let start = self.helper_tasks.get(helper?)?.registered.as_ref()?;
        Some(Arc::clone(&start.backgrounded))
    }

    /// Join a mirror to a routed block. A typed fork also routes its mirrored frames and
    /// gives those readings to the same meter. A late correction has no transcript effects.
    pub(crate) fn mirrored_usage(
        &mut self,
        row: RequestRow,
        helper: Option<&str>,
        session: &str,
        message: ClaudeMessageUsageObservation,
        context: &mut Option<ClaudeHelperContext>,
    ) -> Option<MirroredUsage> {
        if helper.is_some_and(|id| self.owns_fork_helper(id)) {
            return None;
        }
        if self.usage_tally.rows.get(&row).is_none() {
            let waiting = &mut self.usage_tally.waiting;
            if let Some(earlier) = waiting.get_mut(&row) {
                earlier.raise(&message);
            } else if message.message_id.chars().count() <= EVENT_FIELD_MAX_LEN {
                waiting.put(row, Box::new(message));
                return helper.map(|_| MirroredUsage::Waiting);
            }
            return None;
        }
        let live = self.invocation(helper);
        let reading = self.usage_tally.readings.get_mut(&row.response)?;
        let before = reading.counts;
        let (counts, request) = reading.observe(&message)?;
        if reading.counts != before {
            *context = reading.context(row.response, false);
        }
        let thread = helper.unwrap_or(session);
        let delta = if let Some(original) = &reading.invocation
            && (!self.accountant.has_thread(thread)
                || live.as_ref().is_none_or(|now| !Arc::ptr_eq(original, now)))
        {
            // The original thread is closed. Its final growth belongs to that invocation,
            // and must not advance the new invocation's base registers.
            let delta =
                meter_from_zero(DESCRIPTOR.provider_id(), thread.to_owned(), counts, request);
            (!delta.is_unchanged()).then_some(delta)
        } else {
            self.meter_growth(thread, counts, request, false)
        }?;
        Some(MirroredUsage::Growth(Box::new(delta)))
    }

    // A lead result can settle the lead and ended helpers. Another invocation still
    // running on the same model can receive a stronger reading after this result.
    pub(super) fn meter(
        &mut self,
        frame: &ClaudeRoutableFrame,
        context: &mut Option<ClaudeHelperContext>,
        matched: &mut Option<RequestRow>,
    ) -> Option<ClaudeMeteredReading> {
        let observation = &frame.frame.observation;
        let thread = &frame.thread_id;
        let helper = observation.subagent_id.as_deref();
        let delta = if observation.frame_kind == "assistant" {
            self.meter_assistant(frame, context, matched)?
        } else {
            let turn = observation.cumulative_usage.as_ref();
            if helper.is_none() && (turn.is_some() || observation.model_costs.is_some()) {
                let live: HashSet<_> = self
                    .helper_tasks
                    .iter()
                    .filter(|(id, _)| self.accountant.has_thread(id))
                    .filter_map(|(_, task)| task.registered.as_ref())
                    .map(|start| Arc::as_ptr(&start.backgrounded))
                    .collect();
                let tally = &mut self.usage_tally;
                for (response, reading) in &mut tally.readings {
                    if reading.settled
                        || reading
                            .invocation
                            .as_ref()
                            .is_some_and(|start| live.contains(&Arc::as_ptr(start)))
                    {
                        continue;
                    }
                    if (response.agent.is_none() && turn.is_some())
                        || observation.model_costs.as_ref().is_some_and(|costs| {
                            costs.iter().any(|entry| {
                                reading
                                    .request
                                    .model_id
                                    .as_ref()
                                    .is_none_or(|id| id == &entry.model_id)
                            })
                        })
                    {
                        reading.settled = true;
                    }
                }
                // A mirror received before the matching helper block still needs that
                // block as proof. A lead result alone cannot retire helper evidence.
                tally.waiting.retain(|row, _| row.response.agent.is_some());
            }
            let turn = turn?;
            let base = self.accountant.base_registers(thread)?;
            let thread_usage = self.usage_tally.thread(thread, base);
            let total = thread_usage
                .total
                .larger(thread_usage.confirmed.added(turn.cumulative));
            let counts = total.uncovered_by(thread_usage.total);
            thread_usage.confirmed = total;
            let request = std::mem::take(&mut thread_usage.last_request);
            self.meter_growth(thread, counts, request, false)?
        };
        Some(ClaudeMeteredReading {
            is_residual: false,
            subagent_id: observation.subagent_id.clone(),
            delta,
        })
    }

    fn meter_assistant(
        &mut self,
        frame: &ClaudeRoutableFrame,
        context: &mut Option<ClaudeHelperContext>,
        matched: &mut Option<RequestRow>,
    ) -> Option<MeteredUsageDelta> {
        let observation = &frame.frame.observation;
        let helper = observation.subagent_id.as_deref();
        let native = observation.message_usage.as_ref();
        let response = Response::new(helper, observation.request_id?);
        let invocation = self.invocation(helper);
        let tally = &mut self.usage_tally;
        let is_first = observation.source.has_content() && !tally.readings.contains(&response);
        let reading = tally
            .readings
            .get_or_insert_mut(response, || Box::new(Reading::new(invocation.clone())));
        if let (Some(first), Some(now)) = (&reading.invocation, &invocation)
            && !Arc::ptr_eq(first, now)
        {
            return None;
        }
        let mut pending = observation.uuid.and_then(|uuid| {
            let row = RequestRow { uuid, response };
            tally.rows.put(row, ());
            tally.waiting.pop(&row)
        });
        if let (Some(earlier), Some(message)) = (&mut pending, native) {
            if matches!((&earlier.request.model_id, &message.request.model_id),
                (Some(a), Some(b)) if a != b)
            {
                pending = None;
            } else {
                earlier.raise(message);
            }
        }
        let Some(message) = pending.as_deref().or(native) else {
            // A response can be identified before its usage arrives.
            if is_first {
                *context = reading.context(response, true);
            }
            return None;
        };
        let before = reading.counts;
        let (counts, request) = reading.observe(message)?;
        if helper.is_some() && pending.is_some() {
            *matched = observation.uuid.map(|uuid| RequestRow { uuid, response });
        }
        if is_first || reading.counts != before {
            *context = reading.context(response, is_first);
        }
        self.meter_growth(&frame.thread_id, counts, request, true)
    }

    fn meter_growth(
        &mut self,
        thread: &str,
        counts: UsageAxisCounts,
        request: UsageRequestFacts,
        remember: bool,
    ) -> Option<MeteredUsageDelta> {
        let base = self.accountant.base_registers(thread)?;
        let messages = self.usage_tally.thread(thread, base);
        messages.total = messages.total.added(counts);
        if remember {
            messages.last_request = UsageRequestFacts {
                cache_write_extended_tokens: None,
                web_search_requests: None,
                ..request.clone()
            };
        }
        self.accountant.meter_reading(CumulativeUsageReading {
            thread_id: thread.to_owned(),
            named_turn_id: None,
            cumulative: messages.total,
            declared_per_turn: None,
            request,
        })
    }
}
