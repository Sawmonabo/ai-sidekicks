//! The callback tools a spawn binds: its own, rolled back should it fail, or a fork's, shared with
//! the process it forks.

use std::sync::Arc;

use sidekicks_provider::callback_tools::spawn_binding::CallbackToolSpawnBinding;
use sidekicks_provider::driver::callback_tool::CallbackToolDispatcher;

/// The callback tools one spawn binds, its own or shared with the process a fork forks.
pub(super) enum ClaudeCallbackBinding {
    Own(CallbackToolSpawnBinding),
    Shared(Arc<CallbackToolSpawnBinding>),
}

impl ClaudeCallbackBinding {
    // The spawn failed: its own registry is undone, a shared one stays its owner's.
    pub(super) fn roll_back(self) {
        match self {
            Self::Own(binding) => binding.rollback(),
            Self::Shared(_) => {}
        }
    }

    pub(super) fn dispatcher(&self) -> &CallbackToolDispatcher {
        match self {
            Self::Own(binding) => binding.dispatcher(),
            Self::Shared(binding) => binding.dispatcher(),
        }
    }

    pub(super) fn into_shared(self) -> Arc<CallbackToolSpawnBinding> {
        match self {
            Self::Own(binding) => Arc::new(binding),
            Self::Shared(binding) => binding,
        }
    }
}
