//! The threads of a session's copies, a side question at rest, a hand-over's copy and a title
//! pass: where each copy's spend is filed, so an exported response on a copy's thread is filed
//! there with its sighting, which the usage record passes over where the copy's own stream filed
//! it first.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use crate::session::side_questions::copy_turn::SessionUsageFiling;
use crate::telemetry::completed_response::CodexCompletedResponse;
use crate::telemetry::exports::{CodexExecResponses, collect_exec_response};

/// How many copy threads one launch keeps the filing of; past it the oldest is let go.
const COPY_THREADS_KEPT: usize = 64;

/// One launch's copy threads, oldest first.
#[derive(Default)]
pub(crate) struct CodexCopyThreads {
    copies: VecDeque<CodexCopyThread>,
    windows: VecDeque<WindowThread>,
}

// Remember the id after the caller took its spend. A later export of the same request
// must not also reach the account's general spend outside a session.
struct WindowThread {
    thread_id: String,
    responses: Weak<Mutex<Vec<CodexCompletedResponse>>>,
    overflow: CancellationToken,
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

impl CodexCopyThreads {
    /// Reserves a window turn's exports for the account operation that started it.
    pub(super) fn register_window(
        &mut self,
        thread_id: &str,
        responses: &CodexExecResponses,
        overflow: &CancellationToken,
    ) {
        if self.windows.len() == COPY_THREADS_KEPT {
            self.windows.pop_front();
        }
        self.windows.push_back(WindowThread {
            thread_id: thread_id.to_owned(),
            responses: Arc::downgrade(responses),
            overflow: overflow.clone(),
        });
    }

    /// A window turn is charged directly from the operation's answer, once per request.
    pub(super) fn collect_window(&self, response: &CodexCompletedResponse) -> bool {
        let Some(window) = self
            .windows
            .iter()
            .find(|entry| entry.thread_id == response.conversation_id)
        else {
            return false;
        };
        if let Some(responses) = window.responses.upgrade()
            && !collect_exec_response(&mut lock(&responses), response)
        {
            window.overflow.cancel();
        }
        true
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
