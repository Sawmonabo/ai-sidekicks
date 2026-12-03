//! Claude Code's `Auto memory` switch: the value one process runs with, the value a session reads
//! from the first source that holds one, and when a press takes effect.

use sidekicks_contracts::session::inspector::{SessionAutoMemory, SessionAutoMemoryAppliesAt};

use crate::driver::claude::session::settings_file::ClaudeSettingsSource;
use crate::driver::claude::spawn::environment::claude_text_variable;
use crate::driver::claude::switch_variable::{is_switched_off, is_switched_on};
use crate::driver::contract::params_and_results::SessionProcessState;

/// The settings key that turns Claude Code's auto memory on or off.
pub(crate) const CLAUDE_AUTO_MEMORY_SETTING: &str = "autoMemoryEnabled";

/// The variable that turns auto memory off where it switches on (`1`, `true`, `yes`, `on`) and on
/// where it switches off (`0`, `false`, `no`, `off`), over every settings file.
pub(crate) const CLAUDE_AUTO_MEMORY_VARIABLE: &str = "CLAUDE_CODE_DISABLE_AUTO_MEMORY";

/// The value one process runs with: the variable it was spawned with where it turns auto memory
/// off or on, since it wins over every file, else `effective`, the value its settings resolve to.
pub(crate) fn read_claude_process_auto_memory(
    spawn_environment: &[(String, String)],
    effective: Option<bool>,
) -> Option<bool> {
    claude_text_variable(spawn_environment, CLAUDE_AUTO_MEMORY_VARIABLE)
        .and_then(read_auto_memory_variable)
        .or(effective)
}

/// What a session's `Auto memory` value is read from, each `None` where it holds no value.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the Claude driver's memory read and switch call it"
    )
)]
pub(crate) struct ClaudeAutoMemorySources<'a> {
    /// The value of the process serving the session, or of the one a restart brings back, as
    /// `read_claude_process_auto_memory` reads it.
    pub(crate) running: Option<bool>,
    /// The session's stored switch.
    pub(crate) stored_switch: Option<bool>,
    /// The value of the session's last process, kept after it ended.
    pub(crate) kept: Option<bool>,
    /// The variable's text, as `claude_text_variable` reads it, in the environment the next
    /// process starts with.
    pub(crate) variable: Option<&'a str>,
    /// The tier and value of the first settings file that sets `autoMemoryEnabled` to a boolean.
    pub(crate) setting: Option<(ClaudeSettingsSource, bool)>,
}

/// The session's `Auto memory` switch: the first source holding a value decides it, in the order
/// the running process, the stored switch (a managed file's value outranks it), the kept value,
/// the variable, the settings files, then on. A stored switch that differs from a running process
/// waits for the session's next turn.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the Claude driver's memory read and switch call it"
    )
)]
pub(crate) fn read_claude_auto_memory(sources: &ClaudeAutoMemorySources<'_>) -> SessionAutoMemory {
    let managed = match sources.setting {
        Some((ClaudeSettingsSource::Managed, value)) => Some(value),
        _ => None,
    };
    let switch = sources
        .stored_switch
        .map(|switch| managed.unwrap_or(switch));
    let enabled = sources
        .running
        .or(switch)
        .or(sources.kept)
        .or_else(|| sources.variable.and_then(read_auto_memory_variable))
        .or(sources.setting.map(|(_, value)| value))
        .unwrap_or(true);
    SessionAutoMemory {
        enabled,
        enabled_at_next_turn: switch.filter(|switch| *switch != enabled),
    }
}

/// When a press of the switch takes effect: from the session's next turn while a process serves
/// the session or a restart brings one back, since Claude Code takes it between turns, and at once
/// otherwise.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the press of the Claude driver's memory switch calls it"
    )
)]
pub(crate) fn claude_auto_memory_applies_at(
    state: SessionProcessState,
) -> SessionAutoMemoryAppliesAt {
    match state {
        SessionProcessState::Live | SessionProcessState::Restarting => {
            SessionAutoMemoryAppliesAt::NextTurn
        }
        SessionProcessState::Down => SessionAutoMemoryAppliesAt::Now,
    }
}

// A value that switches the variable on turns auto memory off, one that switches it off turns auto
// memory on, and any other text leaves the value to the settings.
fn read_auto_memory_variable(text: &str) -> Option<bool> {
    if is_switched_on(text) {
        Some(false)
    } else if is_switched_off(text) {
        Some(true)
    } else {
        None
    }
}
