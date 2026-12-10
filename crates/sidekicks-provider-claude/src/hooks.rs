//! The daemon's Claude Code hooks: their registration in `initialize`, and the answers they give,
//! the copy of a file an edit names kept before its call runs, the window of a command that runs
//! with no wrapper, the helper limit, the helpers stopped alone, pauses, the renewal of a held
//! helper's call, the words waiting for a helper and the refusal of a message to another session.
//! Claude Code's hooks never start the daemon's hook mode, so the driver keeps its default answer.

use sidekicks_provider::driver::contract::hook_command::HookCommandAnswering;

use crate::ClaudeDriver;

pub(super) mod callbacks;
pub(super) mod command_capture;
pub(super) mod edit_checkpoint;
pub(super) mod helper_limit;
pub(super) mod helper_steers;
pub(super) mod hold_renewal;
pub(super) mod pause;
pub(super) mod peer_send;
pub(super) mod registration;
pub(super) mod stopped_helpers;

impl HookCommandAnswering for ClaudeDriver {}
