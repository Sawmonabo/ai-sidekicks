//! Command windows while Claude Code waits for a permission answer. A denial takes effect
//! only once written. A corrected command must be ready to match a wrapper as soon as Claude
//! Code can start it, even before the write future completes.

use std::collections::hash_map::Entry;
use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::command_capture::CommandWindowEnd;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeCommandWindow, ClaudeCommandWindowState, ClaudeCommandWindows};

/// Identifies just this window's answer, even if a later call reuses the tool id.
#[derive(Debug, Default)]
pub(super) struct PendingRefusal {
    identity: Arc<()>,
    writers: usize,
    ended: bool,
}

/// Holds a command's unknown ending until the permission denial has reached the provider.
/// If the write fails or is canceled, only a recorded ending can close the window.
#[must_use]
pub(crate) struct ClaudeRefusalWrite<'a> {
    windows: &'a ClaudeCommandWindows,
    key: (SessionId, String),
    identity: Arc<()>,
    written: bool,
}

impl ClaudeRefusalWrite<'_> {
    /// Completes a delivered refusal. Dropping the guard without this keeps the outcome unknown.
    pub(crate) fn written(mut self) {
        self.written = true;
    }
}

impl Drop for ClaudeRefusalWrite<'_> {
    fn drop(&mut self) {
        let mut windows = lock(&self.windows.windows);
        let Entry::Occupied(mut entry) = windows.entry(self.key.clone()) else {
            return;
        };
        let Some(refusal) = &mut entry.get_mut().refusal else {
            return;
        };
        if !Arc::ptr_eq(&refusal.identity, &self.identity) {
            return;
        }
        let end = if self.written {
            CommandWindowEnd::Unrun
        } else {
            refusal.writers -= 1;
            if refusal.writers != 0 {
                return;
            }
            if !refusal.ended {
                entry.get_mut().refusal = None;
                return;
            }
            CommandWindowEnd::Untold
        };
        let ((session_id, id), entry) = entry.remove_entry();
        let closing = entry.state.into_closing(session_id, id, end);
        drop(windows);
        if let Some(closing) = closing {
            self.windows.close(closing);
        }
    }
}

impl ClaudeCommandWindow {
    /// Retains the end until the provider write settles.
    pub(super) fn defer_unknown_end(&mut self, end: CommandWindowEnd) -> bool {
        if end == CommandWindowEnd::Untold
            && let Some(refusal) = &mut self.refusal
        {
            refusal.ended = true;
            return true;
        }
        false
    }
}

impl ClaudeCommandWindows {
    /// Matches the wrapper against the exact command in Claude Code's approval, which may
    /// include a user's correction or a change another hook made since the pre-tool check.
    pub(crate) fn prepare_approval(
        &self,
        session_id: SessionId,
        process: ProviderProcessIdentity,
        tool_use_id: Option<&str>,
        command: Option<&str>,
    ) -> Option<ClaudeCommandEdit<'_>> {
        let key = (session_id, tool_use_id?.to_owned());
        let command = command?;
        let mut windows = lock(&self.windows);
        let entry = windows
            .get_mut(&key)
            .filter(|entry| entry.process == process)?;
        let ClaudeCommandWindowState::Noted {
            command: previous,
            is_background,
            executing_run_id,
            ..
        } = &entry.state
        else {
            return None;
        };
        if previous == command {
            return None;
        }
        let identity = Arc::new(());
        let note = ClaudeCommandWindowState::note(
            command,
            *is_background,
            *executing_run_id,
            Some(Arc::clone(&identity)),
        );
        Some(ClaudeCommandEdit {
            windows: self,
            key,
            identity,
            original: std::mem::replace(&mut entry.state, note),
        })
    }

    /// Registers a pending permission denial before the write. A racing result, task end or
    /// process exit cannot turn a successful refusal into an after-capture.
    pub(crate) fn begin_refusal(
        &self,
        session_id: SessionId,
        process: ProviderProcessIdentity,
        tool_use_id: Option<&str>,
    ) -> Option<ClaudeRefusalWrite<'_>> {
        let key = (session_id, tool_use_id?.to_owned());
        let mut windows = lock(&self.windows);
        let entry = windows
            .get_mut(&key)
            .filter(|entry| entry.process == process)?;
        let refusal = entry.refusal.get_or_insert_default();
        refusal.writers += 1;
        Some(ClaudeRefusalWrite {
            windows: self,
            key,
            identity: Arc::clone(&refusal.identity),
            written: false,
        })
    }
}

/// The original note, for an approval the channel confirms it never sent.
#[must_use]
pub(crate) struct ClaudeCommandEdit<'a> {
    windows: &'a ClaudeCommandWindows,
    key: (SessionId, String),
    identity: Arc<()>,
    original: ClaudeCommandWindowState,
}

impl ClaudeCommandEdit<'_> {
    /// Restores the note only while this write's update is still pending.
    pub(crate) fn unsent(self) {
        if let Some(entry) = lock(&self.windows.windows).get_mut(&self.key)
            && let ClaudeCommandWindowState::Noted { edit: Some(id), .. } = &entry.state
            && Arc::ptr_eq(id, &self.identity)
        {
            entry.state = self.original;
        }
    }
}
