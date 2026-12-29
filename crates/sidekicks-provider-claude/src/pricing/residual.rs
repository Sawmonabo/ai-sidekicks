//! A background request can straddle a result on the same model. An unassigned
//! amount already written at that result cannot be charged again to a later
//! block of that request. A request opened after the result gets no such credit.

use std::collections::VecDeque;

use lru::LruCache;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::usage_delta_accountant::{
    MeteredUsageDelta, UsageAxisCounts, meter_from_zero,
};

use super::{ClaudeKeptRow, ClaudeResultPricing, ModelId};
use crate::frame_routing::{RequestRow, Response, response_cache};

const MAX_RESIDUALS: usize = 512;

struct Residual {
    position: u64,
    account: ProviderAccountId,
    model: ModelId,
    tokens: UsageAxisCounts,
    searches: u64,
}

pub(super) struct BookedSpend {
    position: u64,
    waiting: LruCache<RequestRow, u64>,
    openings: LruCache<Response, u64>,
    residuals: VecDeque<Residual>,
}

impl Default for BookedSpend {
    fn default() -> Self {
        Self {
            position: 0,
            waiting: response_cache(),
            openings: response_cache(),
            residuals: VecDeque::new(),
        }
    }
}

impl ClaudeResultPricing {
    /// Capture the receipt in delivery order, before a result can post pooled spend.
    /// No response can use this position until the router confirms the exact block.
    pub(crate) fn note_waiting(&mut self, row: RequestRow) {
        self.booked.waiting.put(row, self.booked.position);
    }

    /// An intervening block of this response may already have established a later opening.
    pub(crate) fn confirm_waiting(&mut self, row: RequestRow) {
        if let Some(position) = self.booked.waiting.pop(&row) {
            let start = self
                .booked
                .openings
                .get_or_insert_mut(row.response, || position);
            *start = (*start).min(position);
        }
    }

    /// The first block can precede both the usage data and a lead result.
    pub(crate) fn note_helper_response(&mut self, response: Response) {
        let position = self.booked.position;
        self.booked.openings.get_or_insert(response, || position);
    }

    /// Keep only actual, successfully recorded aggregate spend.
    pub(crate) fn note_residual(&mut self, row: &ClaudeKeptRow) {
        let [input, cached, written, output, searches] = row.spent;
        let booked = &mut self.booked;
        if (booked.openings.is_empty() && booked.waiting.is_empty())
            || row.spent.iter().all(|&value| value == 0)
        {
            return;
        }
        if booked.residuals.len() >= MAX_RESIDUALS {
            booked.residuals.pop_front();
        }
        booked.position = booked.position.saturating_add(1);
        booked.residuals.push_back(Residual {
            position: booked.position,
            account: row.account.clone(),
            model: row.model_id.clone(),
            tokens: UsageAxisCounts {
                input: Some(input),
                cached_input: Some(cached),
                cache_write_input: Some(written),
                output: Some(output),
                ..UsageAxisCounts::default()
            },
            searches,
        });
    }

    /// Consume matching aggregate amounts once across all eligible helper corrections.
    /// The original provider counts still drive context and the response high-water mark.
    pub(crate) fn deduct_booked(
        &mut self,
        account: &ProviderAccountId,
        delta: &mut MeteredUsageDelta,
    ) {
        let (Some(model), Some(key)) = (&delta.request.model_id, &delta.request.request_key) else {
            return;
        };
        let response = Response::new(
            Some(&delta.thread_id),
            blake3::hash(key.as_str().as_bytes()),
        );
        self.note_helper_response(response);
        let Some(&start) = self.booked.openings.peek(&response) else {
            return;
        };
        let mut counts = delta.axis_deltas;
        let mut searches = delta.request.web_search_requests;
        for row in &mut self.booked.residuals {
            if row.position <= start || row.model != *model || row.account != *account {
                continue;
            }
            let remaining = counts.uncovered_by(row.tokens);
            row.tokens = row.tokens.uncovered_by(counts);
            counts = remaining;
            if let Some(value) = &mut searches {
                let shared = (*value).min(row.searches);
                *value -= shared;
                row.searches -= shared;
            }
        }
        if counts == delta.axis_deltas && searches == delta.request.web_search_requests {
            return;
        }
        let mut request = delta.request.clone();
        request.web_search_requests = searches;
        if let Some(value) = &mut request.cache_write_extended_tokens {
            *value = (*value).min(counts.cache_write_input.unwrap_or(0));
        }
        *delta = meter_from_zero(
            delta.provider.clone(),
            delta.thread_id.clone(),
            counts,
            request,
        );
    }
}
