//! Read only the provider-named parent files. An approval, settlement or an
//! anonymous export schedules one read and a follow-up for a delayed append.
//! Both share the outage reader's offsets. No read starts a provider.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::bounded_queue::remember;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_std::mutex_lock::lock;
use tokio::time::Instant;

use super::{
    CodexFollowedRollout, CodexLaunchRollouts, CodexRolloutFallback, CodexRolloutPlacement,
    CodexRolloutTarget, ROLLOUTS_KEPT, is_rollout_of, read_followed,
};
use crate::telemetry::completed_response::CodexCompletedResponse;
use crate::telemetry::exports::CODEX_EXPORT_INTERVAL;
use crate::telemetry::placement::KEPT_RESPONSES;
use crate::telemetry::rollouts::file::CodexRolloutFile;
use crate::telemetry::sessionless_spend::CodexLaunchCharge;
use crate::telemetry::sighting::sighting_counts;

/// Bounded to the same history as the corresponding files and pending exports.
#[derive(Default)]
pub(super) struct ParentReads {
    files: VecDeque<Parent>,
    pending: VecDeque<Pending>,
    reviews: VecDeque<Review>,
    // Only unresolved anonymous rows are possible repeats. Confirmed workers
    // never enter this queue, even with an identical model and usage.
    paid: VecDeque<Pending>,
    following: bool,
}

struct Parent {
    thread: String,
    path: PathBuf,
    read_now: bool,
    follow: Option<Instant>,
    last: Option<Instant>,
}

// Phase one can use the session's id. Phase two is a separate, ephemeral
// thread. Only the latter can look like a reviewer whose thread is hidden.
struct Pending {
    response: CodexCompletedResponse,
    origin: AnonymousOrigin,
    due: Instant,
}

/// What the service could prove about an export with no response id.
#[derive(Clone)]
pub(crate) enum AnonymousOrigin {
    /// The same thread can run both extraction and its ordinary turn.
    Shared,
    /// No thread metadata identifies the worker.
    Hidden,
    /// The reviewer names this parent.
    Reviewer(String),
}

struct Review {
    id: String,
    parent: String,
    model: String,
    account: ProviderAccountId,
    counts: [u64; 6],
    consumed: bool,
    already_paid: bool,
}

impl Review {
    // This only prevents counting an anonymous sighting twice. It never assigns
    // a request to a session or a turn. Two actual response ids always count.
    fn may_repeat(&self, response: &CodexCompletedResponse, origin: &AnonymousOrigin) -> bool {
        if self.consumed
            || response.provider_account_id.as_ref() != Some(&self.account)
            || response.model_id.as_str() != self.model
            || sighting_counts(&response.counts) != self.counts
        {
            return false;
        }
        match origin {
            AnonymousOrigin::Hidden => true,
            AnonymousOrigin::Reviewer(parent) => parent == &self.parent,
            AnonymousOrigin::Shared => false,
        }
    }
}

impl ParentReads {
    // Remember the occurrence, never use it to choose a session for an id.
    fn release(&mut self, pending: Pending) -> CodexCompletedResponse {
        if matches!(pending.origin, AnonymousOrigin::Shared) {
            return pending.response;
        }
        let response = pending.response.clone();
        remember(&mut self.paid, pending, KEPT_RESPONSES);
        response
    }

    pub(super) fn named_thread(&self, path: &Path) -> Option<String> {
        let mut matched = self.files.iter().filter(|file| file.path == path);
        let file = matched.next()?;
        matched.next().is_none().then(|| file.thread.clone())
    }

    pub(super) fn next_read(&self) -> Option<Instant> {
        self.files
            .iter()
            .filter_map(|file| {
                if file.read_now {
                    Some(Instant::now())
                } else {
                    file.follow
                }
            })
            .chain(self.pending.front().map(|entry| entry.due))
            .min()
    }
}

impl CodexLaunchRollouts {
    /// An absent drain cannot accept a delayed handover.
    pub(crate) fn begin_following(&self) {
        lock(&self.parents).following = true;
    }

    /// Keep the first matching rollout path for this launch and thread.
    pub(crate) fn remember_file(&self, thread: String, path: PathBuf) {
        if !is_rollout_of(&path, &thread) {
            return;
        }
        let mut reads = lock(&self.parents);
        if reads.files.iter().any(|entry| entry.thread == thread) {
            return;
        }
        remember(
            &mut reads.files,
            Parent {
                thread,
                path,
                read_now: false,
                follow: None,
                last: None,
            },
            ROLLOUTS_KEPT,
        );
    }

    /// Wake the drain to read a known parent now and again after the export interval.
    pub(crate) fn follow_parent(&self, thread: &str) {
        let mut reads = lock(&self.parents);
        if let Some(file) = reads.files.iter_mut().find(|file| file.thread == thread) {
            file.read_now = true;
            let due = Instant::now() + CODEX_EXPORT_INTERVAL;
            file.follow.get_or_insert(due);
            file.last = Some(due);
            self.wake.notify_one();
        }
    }

    /// Count each distinct completed review once against exports of this launch.
    pub(crate) fn review_seen(
        &self,
        parent: &str,
        payer: &ProviderAccountId,
        id: &str,
        model: &str,
        counts: &UsageAxisCounts,
    ) -> bool {
        let mut reads = lock(&self.parents);
        if let Some(review) = reads.reviews.iter().find(|review| review.id == id) {
            return !review.already_paid;
        }
        let mut review = Review {
            id: id.to_owned(),
            parent: parent.to_owned(),
            account: payer.clone(),
            model: model.to_owned(),
            counts: sighting_counts(counts),
            consumed: false,
            already_paid: false,
        };
        if let Some(index) = reads
            .pending
            .iter()
            .position(|pending| review.may_repeat(&pending.response, &pending.origin))
        {
            reads.pending.remove(index);
            review.consumed = true;
        } else if let Some(index) = reads
            .paid
            .iter()
            .position(|pending| review.may_repeat(&pending.response, &pending.origin))
        {
            reads.paid.remove(index);
            review.already_paid = true;
            review.consumed = true;
            tracing::warn!(
                thread_id = parent,
                "a late Codex review may already be in lifetime spend and cannot be billed again"
            );
        }
        let file = !review.already_paid;
        remember(&mut reads.reviews, review, KEPT_RESPONSES);
        file
    }

    /// Hold the anonymous sighting until a second read of the original file.
    /// Nothing is delayed when the launch has no relevant file to follow.
    pub(crate) fn defer(
        &self,
        charge: &CodexLaunchCharge,
        response: &CodexCompletedResponse,
        origin: AnonymousOrigin,
    ) -> bool {
        if response.turn_id.is_some() || response.provider_account_id.is_none() {
            return false;
        }
        let joins = charge.joins();
        let mut reads = lock(&self.parents);
        if let Some(review) = reads
            .reviews
            .iter_mut()
            .find(|review| review.may_repeat(response, &origin))
        {
            review.consumed = true;
            return true;
        }
        let due = Instant::now() + CODEX_EXPORT_INTERVAL;
        let selected = joins
            .at(&response.conversation_id, response.observed_at_ms)
            .or_else(|| {
                joins
                    .turns()
                    .find(|turn| turn.thread_id == response.conversation_id)
            });
        if matches!(origin, AnonymousOrigin::Shared)
            && selected.is_some_and(|turn| turn.memory == Some(false))
        {
            return false;
        }
        let mut found = false;
        for parent in &mut reads.files {
            let applies = match &origin {
                AnonymousOrigin::Reviewer(thread) => thread == &parent.thread,
                AnonymousOrigin::Shared => parent.thread == response.conversation_id,
                // A switch can land while a tool is pending. Read every possible
                // parent, then check the review's own payer before pairing.
                AnonymousOrigin::Hidden => {
                    joins.turns().any(|turn| turn.thread_id == parent.thread)
                }
            };
            if applies {
                found = true;
                parent.read_now = true;
                parent.follow.get_or_insert(due);
                parent.last = Some(due);
            }
        }
        if !found
            && matches!(origin, AnonymousOrigin::Shared)
            && selected.is_none_or(|turn| turn.memory != Some(true))
        {
            return false;
        }
        let pending = Pending {
            response: response.clone(),
            origin,
            due,
        };
        let immediate = if !reads.following || !found {
            Some(reads.release(pending))
        } else {
            let overflow = if reads.pending.len() >= KEPT_RESPONSES {
                reads.pending.pop_front().map(|old| reads.release(old))
            } else {
                None
            };
            reads.pending.push_back(pending);
            overflow
        };
        drop(reads);
        drop(joins);
        if let Some(response) = immediate {
            charge.charge_worker(vec![response]);
        }
        self.wake.notify_one();
        true
    }
}

impl CodexRolloutFallback {
    /// Only release responses that were pending before this pass began. An
    /// export arriving during the read gets its own follow-up.
    pub(crate) async fn read_parents(&mut self, charge: &CodexLaunchCharge, closing: bool) {
        let now = Instant::now();
        let selected = {
            let mut reads = lock(&self.rollouts.parents);
            if closing {
                reads.following = false;
            }
            let mut selected = Vec::new();
            let releasing = reads
                .pending
                .front()
                .is_some_and(|pending| pending.due <= now);
            for file in &mut reads.files {
                if std::mem::take(&mut file.read_now)
                    || file
                        .follow
                        .is_some_and(|due| closing || releasing || due <= now)
                {
                    selected.push((file.thread.clone(), file.path.clone()));
                    if closing || file.follow.is_some_and(|due| due <= now) {
                        file.follow = file.last.take().filter(|due| !closing && *due > now);
                    }
                }
            }
            selected
        };
        let mut changed = false;
        for (thread, path) in selected {
            let Some(session_id) = charge.joins().session(&thread) else {
                continue;
            };
            let active = self.files.remove(&path);
            let was_active = active.is_some();
            let mut followed = active
                .or_else(|| {
                    let position = self.let_go.iter().position(|(named, _)| *named == path)?;
                    self.let_go.remove(position).map(|(_, file)| file)
                })
                .unwrap_or_else(|| CodexFollowedRollout {
                    file: CodexRolloutFile::default(),
                    offset: 0,
                    size: 0,
                    placement: CodexRolloutPlacement::Unplaced { walks: 0 },
                    is_read_failed: false,
                });
            let since = lock(&self.rollouts.times).registered_at_ms;
            loop {
                let owner = followed.file.thread();
                if owner.is_some_and(|owner| owner.thread_id != thread) {
                    break;
                }
                let unknown = owner.is_none();
                let target = CodexRolloutTarget {
                    session_id,
                    placed: None,
                };
                let read =
                    read_followed(None, &path, &mut followed, since, Some(target), charge).await;
                if !(read && unknown && followed.file.thread().is_some()) {
                    break;
                }
            }
            if was_active
                || (self.reading.is_some()
                    && followed.is_read_failed
                    && self.files.len() < ROLLOUTS_KEPT)
            {
                changed = true;
                self.files.insert(path, followed);
            } else {
                self.let_go_of(path, followed);
            }
        }
        if changed {
            self.publish_unreadable(charge);
        }
        let mut ready = Vec::new();
        {
            let mut reads = lock(&self.rollouts.parents);
            while reads
                .pending
                .front()
                .is_some_and(|pending| closing || pending.due <= now)
            {
                if let Some(pending) = reads.pending.pop_front() {
                    ready.push(reads.release(pending));
                }
            }
        }
        charge.charge_worker(ready);
    }
}
