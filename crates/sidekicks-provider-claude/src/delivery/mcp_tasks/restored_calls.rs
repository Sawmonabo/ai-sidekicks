//! The tasks of the calls a resume held again from the session's log, awaiting the resumed
//! process's restore of them.

use std::collections::HashSet;

/// Tasks rebuilt from the log await evidence from the resumed process. Its first list
/// ends missing tasks and its first finished reply ends any still unconfirmed.
#[derive(Default)]
pub(crate) struct ClaudeRestoredCalls {
    awaiting: HashSet<String>,
    is_first_list_taken: bool,
}

impl ClaudeRestoredCalls {
    /// Awaits the restored start of the task `task_id`.
    pub(crate) fn await_restore(&mut self, task_id: String) {
        self.awaiting.insert(task_id);
    }

    /// A matching start, list, update or progress confirms the task. An undo also takes
    /// ownership of any settlement for a task it cuts.
    pub(crate) fn confirm(&mut self, task_id: &str) {
        self.awaiting.remove(task_id);
    }

    /// Whether the task `task_id` still awaits its restore.
    pub(crate) fn is_awaiting(&self, task_id: &str) -> bool {
        self.awaiting.contains(task_id)
    }

    /// Takes the tasks the resumed process's first background list leaves out of `listed`; nothing
    /// at any later list.
    pub(super) fn take_unlisted(&mut self, listed: &HashSet<&str>) -> Vec<String> {
        if self.is_first_list_taken {
            return Vec::new();
        }
        self.is_first_list_taken = true;
        let unlisted: Vec<String> = self
            .awaiting
            .iter()
            .filter(|task_id| !listed.contains(task_id.as_str()))
            .cloned()
            .collect();
        for task_id in &unlisted {
            self.awaiting.remove(task_id);
        }
        unlisted
    }

    /// Takes every task still awaiting its restore, at the resumed process's first finished reply.
    pub(crate) fn take_all(&mut self) -> Vec<String> {
        self.awaiting.drain().collect()
    }
}
