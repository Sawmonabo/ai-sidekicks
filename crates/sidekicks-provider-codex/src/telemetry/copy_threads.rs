//! The threads of a session's copies, a side question at rest, a hand-over's copy and a title
//! pass: where each copy's spend is filed, so an exported response on a copy's thread is filed
//! there with its sighting, which the usage record passes over where the copy's own stream filed
//! it first. A private window thread instead belongs to its original payer even after the
//! operation takes the receipt.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use crate::session::side_questions::copy_turn::SessionUsageFiling;
use crate::telemetry::completed_response::CodexCompletedResponse;
use crate::telemetry::exports::collect_exec_response;
use crate::telemetry::sessionless_spend::CodexLaunchCharge;
use crate::telemetry::sighting::sighting_counts;

/// How many copy threads one launch keeps the filing of; past it the oldest is let go.
const COPY_THREADS_KEPT: usize = 64;

/// One launch's copy threads, oldest first.
#[derive(Default)]
pub(crate) struct CodexCopyThreads {
    copies: VecDeque<CodexCopyThread>,
    windows: VecDeque<Arc<WindowThread>>,
}

// A private thread has one payer even after the launch changes accounts.
struct WindowThread {
    thread_id: String,
    payer: ProviderAccountId,
    generation: CredentialGeneration,
    usage: Mutex<WindowUsage>,
}

type StreamSightings = HashMap<[u64; 6], Vec<usize>>;

enum WindowUsage {
    Collecting {
        responses: Vec<CodexCompletedResponse>,
        overflow: CancellationToken,
    },
    Settled {
        sightings: StreamSightings,
        sent_at: Option<WireInstant>,
    },
}

/// The window turn takes its exports once. Later exports can still match its stream.
pub(crate) struct WindowExports {
    charge: CodexLaunchCharge,
    thread: Arc<WindowThread>,
}

// A measured request outside the receipt. Only an unqueued warm-up lacks a dispatch time.
pub(super) struct WindowReading {
    pub(super) response: CodexCompletedResponse,
    pub(super) generation: CredentialGeneration,
    pub(super) sent_at: Option<WireInstant>,
}

/// Where one copy's spend is filed: the session's filing and the folder its region is read for.
#[derive(Clone)]
pub(crate) struct CodexCopyThread {
    /// The copy's thread.
    pub(crate) thread_id: String,
    /// Where the copy's spend is filed.
    pub(crate) filing: SessionUsageFiling,
    /// The folder the copy ran in, whose region prices its spend.
    pub(crate) folder: PathBuf,
}

impl WindowExports {
    pub(super) fn register(
        charge: CodexLaunchCharge,
        thread_id: &str,
        payer: &ProviderAccountId,
        generation: CredentialGeneration,
        overflow: &CancellationToken,
    ) -> Self {
        let thread = Arc::new(WindowThread {
            thread_id: thread_id.to_owned(),
            payer: payer.clone(),
            generation,
            usage: Mutex::new(WindowUsage::Collecting {
                responses: Vec::new(),
                overflow: overflow.clone(),
            }),
        });
        let mut copies = charge.copies();
        if copies.windows.len() == COPY_THREADS_KEPT {
            copies.windows.pop_front();
        }
        copies.windows.push_back(Arc::clone(&thread));
        drop(copies);
        Self { charge, thread }
    }

    /// Match the collected responses and publish just the unused stream occurrences
    /// in the same critical section. The receipt is composed outside the lock.
    pub(crate) fn settle(
        self,
        mut sightings: StreamSightings,
        sent_at: WireInstant,
    ) -> Vec<(CodexCompletedResponse, Option<usize>)> {
        let mut usage = lock(&self.thread.usage);
        let WindowUsage::Collecting { responses, .. } = &mut *usage else {
            return Vec::new();
        };
        let matched = std::mem::take(responses)
            .into_iter()
            .map(|response| {
                let index = take_sighting(&mut sightings, &response);
                (response, index)
            })
            .collect();
        sightings.retain(|_, indices| !indices.is_empty());
        sightings.shrink_to_fit();
        *usage = WindowUsage::Settled {
            sightings,
            sent_at: Some(sent_at),
        };
        drop(usage);
        matched
    }
}

impl Drop for WindowExports {
    fn drop(&mut self) {
        // A refused dispatch can still have a reported warm-up. No paid start means
        // no receipt to take it. Release the lock before handing it to the account.
        let responses = {
            let mut usage = lock(&self.thread.usage);
            let WindowUsage::Collecting { responses, .. } = &mut *usage else {
                return;
            };
            let collected = std::mem::take(responses);
            *usage = WindowUsage::Settled {
                sightings: HashMap::new(),
                sent_at: None,
            };
            collected
        };
        self.charge
            .charge_window(responses.into_iter().map(|response| WindowReading {
                response,
                generation: self.thread.generation,
                sent_at: None,
            }));
    }
}

fn take_sighting(
    sightings: &mut StreamSightings,
    response: &CodexCompletedResponse,
) -> Option<usize> {
    sightings.get_mut(&sighting_counts(&response.counts))?.pop()
}

impl CodexCopyThreads {
    /// Keep exports for the receipt until settlement. Only the remaining stream
    /// occurrences can cover later exports. Everything else belongs to the same payer.
    pub(super) fn collect_window(
        &self,
        mut response: CodexCompletedResponse,
        late: &mut Vec<WindowReading>,
    ) -> Option<CodexCompletedResponse> {
        let Some(window) = self
            .windows
            .iter()
            .find(|entry| entry.thread_id == response.conversation_id)
        else {
            return Some(response);
        };
        if response.provider_account_id.as_ref() != Some(&window.payer) {
            response.provider_account_id = Some(window.payer.clone());
        }
        match &mut *lock(&window.usage) {
            WindowUsage::Collecting {
                responses,
                overflow,
            } => {
                if !collect_exec_response(responses, &response) {
                    overflow.cancel();
                }
            }
            WindowUsage::Settled { sightings, sent_at } => {
                if take_sighting(sightings, &response).is_none() {
                    late.push(WindowReading {
                        response,
                        generation: window.generation,
                        sent_at: sent_at.clone(),
                    });
                }
            }
        }
        None
    }

    /// Registers the copy on `thread_id`, its spend filed through `filing` for `folder`.
    pub(crate) fn register(
        &mut self,
        thread_id: String,
        filing: SessionUsageFiling,
        folder: PathBuf,
    ) {
        if self.copies.len() >= COPY_THREADS_KEPT
            && let Some(let_go) = self.copies.pop_front()
        {
            tracing::debug!(
                conversation_id = let_go.thread_id.as_str(),
                "a codex launch keeps too many copies' threads; the oldest is let go"
            );
        }
        self.copies.push_back(CodexCopyThread {
            thread_id,
            filing,
            folder,
        });
    }

    /// The copy on `thread_id`, `None` where no copy holds the thread.
    pub(crate) fn copy_of(&self, thread_id: &str) -> Option<CodexCopyThread> {
        self.copies
            .iter()
            .find(|copy| copy.thread_id == thread_id)
            .cloned()
    }
}
