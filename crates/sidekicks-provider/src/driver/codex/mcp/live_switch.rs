//! A Codex session's own switch of its tool servers on its live conversation: Codex takes a
//! changed server table only through a start, resume or fork, so the record takes the set and owes
//! a fork onto it, which runs at once while the session is idle and once its running turn settles
//! otherwise.

use std::sync::Arc;

use crate::driver::codex::mcp::session_table::is_run_by_codex_table;
use crate::driver::codex::permission_level::codex_repository_root;
use crate::driver::codex::session::fork::config_change::CodexConfigForks;
use crate::driver::codex::session::state::CodexSessionRecord;
use crate::driver::mcp_server::session_switch::McpSessionSwitch;
use crate::driver::mcp_server::status::{McpServerReading, McpServerStatusEmission};
use crate::driver::session_control::SessionToolServer;

/// Puts `tool_servers` on `record`, which every resume and fork composes its table from, and owes
/// the fork onto it through `config_forks`. Answers `Applied` when the session is idle, the fork
/// then running, for the caller to wait on; `AtNextTurn` while a turn runs, starts or still ends,
/// the fork running once it settles, and while the service is coming back, the fork only marked
/// owed, as the resume carries the set. Called on the session's task.
pub(crate) fn switch_codex_session_servers(
    record: &mut CodexSessionRecord,
    config_forks: &Arc<CodexConfigForks>,
    tool_servers: Vec<SessionToolServer>,
) -> McpSessionSwitch {
    record.thread_settings.tool_servers = tool_servers;
    if record.service.is_coming_back() {
        record.is_config_fork_owed = true;
        return McpSessionSwitch::AtNextTurn;
    }
    let is_turn_in_flight = record.is_turn_in_flight(None);
    config_forks.owe(record);
    if is_turn_in_flight {
        McpSessionSwitch::AtNextTurn
    } else {
        McpSessionSwitch::Applied
    }
}

/// Reports to `record`'s status leg each server a startup was heard for on its conversation that
/// the record's table no longer runs, as switched off: a fork that stays on the leg runs the new
/// table, and its conversation sends no startup for a server it does not run.
pub(crate) fn report_codex_servers_switched_off(record: &CodexSessionRecord) {
    let Some(producer) = &record.on_mcp_server_status else {
        return;
    };
    let settings = &record.thread_settings;
    let repository_root = codex_repository_root(&settings.profile_folders);
    for server_name in record.mcp_server_startups.server_names() {
        if !is_run_by_codex_table(
            &settings.tool_servers,
            repository_root,
            server_name.as_str(),
        ) {
            producer.report_status(McpServerStatusEmission {
                server_name: server_name.clone(),
                reading: McpServerReading::SwitchedOff,
                failure_text: None,
                tool_names: None,
            });
        }
    }
}
