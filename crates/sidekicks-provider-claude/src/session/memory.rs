//! Claude Code's `Auto memory` switch: Claude Code's own answer for one process, read from its
//! `get_memory_dialog` reply, the switch a session reads from what its processes answered, and when
//! a press takes effect.

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::session::inspector::{
    SessionAutoMemory, SessionAutoMemoryAppliesAt, SessionAutoMemoryReading,
};
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_provider::lenient_json::read_lenient;

use crate::session::inspector_reads::ClaudeKeptMemory;

/// The settings key that turns Claude Code's auto memory on or off.
pub(crate) const CLAUDE_AUTO_MEMORY_SETTING: &str = "autoMemoryEnabled";

// The part of a `get_memory_dialog` reply the switch reads; every other member is left unread.
#[derive(Deserialize)]
struct MemoryDialogReply {
    auto_memory: AutoMemoryRow,
}

// The dialog's `Auto-memory` row, each member read only in the shape Claude Code sends it.
#[derive(Deserialize)]
struct AutoMemoryRow {
    #[serde(default, deserialize_with = "read_lenient")]
    enabled: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    toggleable: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    status: Option<String>,
}

/// Claude Code's answer behind the switch in a `get_memory_dialog` `reply`, its state text as
/// Claude Code wrote it; `Unread` where the reply is absent or its `auto_memory` row lacks a
/// boolean `enabled` or `toggleable`.
pub(crate) fn read_claude_memory_dialog(reply: Option<&RawValue>) -> SessionAutoMemoryReading {
    let row = reply
        .and_then(|reply| serde_json::from_str::<MemoryDialogReply>(reply.get()).ok())
        .map(|reply| reply.auto_memory);
    match row {
        Some(AutoMemoryRow {
            enabled: Some(enabled),
            toggleable: Some(can_change),
            status,
        }) => SessionAutoMemoryReading::Read {
            enabled,
            can_change,
            status: status.and_then(ComposedText::new),
        },
        Some(_) | None => SessionAutoMemoryReading::Unread {
            enabled: None,
            can_change: None,
            status: None,
        },
    }
}

/// The session's `Auto memory` switch: the answer its last process gave, or `listedAtNextStart`
/// with no process since the daemon started. The stored switch is the value from the session's
/// next turn where no process started with it yet and the answer reads otherwise.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the Claude driver's memory read calls it")
)]
pub(crate) fn read_claude_auto_memory(
    kept: Option<&ClaudeKeptMemory>,
    stored_switch: Option<bool>,
) -> SessionAutoMemory {
    match kept {
        Some(kept) => SessionAutoMemory {
            reading: kept.auto_memory.clone(),
            enabled_at_next_turn: stored_switch.filter(|switch| {
                let is_answered = matches!(
                    kept.auto_memory,
                    SessionAutoMemoryReading::Read { enabled, .. } if enabled == *switch
                );
                Some(*switch) != kept.started_with_switch && !is_answered
            }),
        },
        None => SessionAutoMemory {
            reading: SessionAutoMemoryReading::ListedAtNextStart {
                enabled: None,
                can_change: None,
                status: None,
            },
            enabled_at_next_turn: stored_switch,
        },
    }
}

/// When a press of the switch takes effect: from the session's next turn, running process or
/// not, since the switch shows Claude Code's own answer, which only a process started after the
/// press gives.
#[expect(
    dead_code,
    reason = "the press of the Claude driver's memory switch reads it"
)]
pub(crate) const CLAUDE_AUTO_MEMORY_APPLIES_AT: SessionAutoMemoryAppliesAt =
    SessionAutoMemoryAppliesAt::NextTurn;

#[cfg(test)]
mod tests {
    use serde_json::json;
    use serde_json::value::to_raw_value;
    use sidekicks_contracts::session::inspector::SessionAutoMemoryReading;
    use sidekicks_contracts::wire::text::ComposedText;

    use super::{read_claude_auto_memory, read_claude_memory_dialog};
    use crate::session::inspector_reads::ClaudeKeptMemory;

    // The answer Claude Code gives where the person's settings file sets `autoMemoryEnabled: true`
    // and, in its `env`, the variable that turns auto memory off: its settings merge reads on, and
    // its memory dialog answers off in its own words. The switch reads that answer, and a stored
    // switch the process started with waits for nothing. Killed by a value worked out from the
    // settings, by a dropped status and by the stored switch read as the value.
    #[test]
    fn claude_codes_memory_answer_off_reads_off_with_its_words_where_its_settings_say_on() {
        let reply = to_raw_value(&json!({
            "files": [],
            "folders": [],
            "auto_memory": {"enabled": false, "toggleable": true, "status": "off"},
            "auto_dream": {"shown": false, "enabled": false, "toggleable": false, "status": "",
                "detail": ""},
        }))
        .expect("the scripted reply serializes");
        let kept = ClaudeKeptMemory {
            files: Vec::new(),
            stores: Vec::new(),
            auto_memory: read_claude_memory_dialog(Some(&*reply)),
            started_with_switch: Some(true),
        };

        let switch = read_claude_auto_memory(Some(&kept), Some(true));

        assert_eq!(
            switch.reading,
            SessionAutoMemoryReading::Read {
                enabled: false,
                can_change: true,
                status: ComposedText::new("off".to_owned()),
            }
        );
        assert_eq!(switch.enabled_at_next_turn, None);
    }
}
