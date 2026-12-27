//! The Claude Code sessions a person runs in their own terminal, listed from Claude Code's own
//! answer, `claude agents --json`, its supported read of session state from outside Claude Code,
//! with each session's status, what it waits on and a background job's state in Claude Code's
//! words. Only processes started by this daemon are left out.
//! The session directory joins saved conversations to a terminal in their original home.
//! The directory and independent writer watch share the list. The watch asks only for a
//! home whose external membership or activity changed, never on a timer. A read runs
//! one list process per registry home, one after another, and the driver runs
//! one read at a time, so at most one list process runs, at about 0.08 s and 98 MB at its peak,
//! each ended past 10 s and none left running.

mod distribution;
mod handoff;
mod observer;
mod ownership;
mod queries;

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::error::Category;
use sidekicks_contracts::place::WslPlace;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    StandaloneTerminalActivity, StandaloneTerminalSession,
};
use sidekicks_provider::driver::session_messages::conversation_reference;
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::spawn_environment::remove_environment_names;

use crate::DESCRIPTOR;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::live_sessions::{ClaudeRegistryHome, personal_registry_folder};
use crate::session::distribution::Request;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::environment::{
    ClaudeAccountFolders, ClaudeProcessHome, compose_claude_scratch_folder,
};
use crate::spawn::launch::ClaudeProcessLauncher;
use crate::spawn::launch::installed_build::{resolve_claude_build, resolve_guest_build};
use crate::spawn::one_shot_command::{
    ClaudeCommandInput, ClaudeOneShotError, ClaudeOneShotExit, run_claude_one_shot_reply,
};

impl ClaudeDriver {
    /// Runs one listing at a time across the registered homes and the person's own home.
    pub(crate) async fn list_standalone_terminal_sessions(
        &self,
    ) -> Result<Vec<StandaloneTerminalSession>, DriverError> {
        let _one_read = self.standalone_list.lock().await;
        let homes = distribution::terminal_homes(&self.sources).await?;
        read_standalone_sessions(
            &self.sources,
            &homes,
            &self.launcher,
            ListPurpose::Directory,
        )
        .await
    }
}

// The arguments after the Claude Code command that list its running sessions as JSON.
const CLAUDE_AGENTS_LIST_ARGUMENTS: [&str; 2] = ["agents", "--json"];

// The longest one run of the list may take, its build's resolution included, before it is ended:
// it takes about a tenth of a second.
const CLAUDE_AGENTS_LIST_TIMEOUT: Duration = Duration::from_secs(10);

// The most bytes of the list's reply read: far past any machine's running sessions, whose entries
// run under a kilobyte each. A reply past it is never parsed.
const CLAUDE_AGENTS_LIST_MAX_BYTES: usize = 4 * 1024 * 1024;

// Claude Code's status words: a turn runs, the session asks the person, no turn runs.
const BUSY: &str = "busy";
const WAITING: &str = "waiting";
const IDLE: &str = "idle";

// One entry of the list, each member kept only where it reads as its type; every other member is
// skipped unread.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAgentsListRow {
    #[serde(default, deserialize_with = "read_lenient")]
    pid: Option<u64>,
    #[serde(default, deserialize_with = "read_lenient")]
    session_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    cwd: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    status: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    waiting_for: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    state: Option<String>,
}

lenient_object!(ClaudeAgentsListRow);

// Why one home's list was not read; Claude Code's own words on its error output, credentials
// scrubbed, where it gave any.
#[derive(Debug, thiserror::Error)]
enum ClaudeAgentsListError {
    #[error("the Claude Code build the session list runs on could not be resolved")]
    Build(#[source] DriverError),
    #[error("the home's scratch folder the session list runs in could not be made")]
    ScratchFolder(#[source] io::Error),
    #[error("Claude Code's session list did not run")]
    Run(#[source] ClaudeOneShotError),
    #[error("Claude Code's session list ran past its time bound and was ended")]
    PastTimeBound,
    #[error("Claude Code's session list was ended by {signal}")]
    Signaled { signal: String },
    #[error("Claude Code's session list exited with code {exit_code}: {words}")]
    Failed { exit_code: i64, words: String },
    #[error("Claude Code's session list answered past its size bound")]
    PastSizeBound,
    #[error("Claude Code's session list answered no JSON ({category:?}): {words}")]
    Unparsed { category: Category, words: String },
    #[error("Claude Code's session list answered with JSON that is not a list: {words}")]
    NotTheList { words: String },
}

#[derive(Clone, Copy)]
enum ListPurpose {
    Directory,
    Activity,
}

/// The sessions Claude Code lists in each of `homes`, in the homes' order and the list's own,
/// each named by its session id, one with none left out as nothing could address it. A session
/// whose process `launcher` started is left out. Fails as a home's list cannot be run or read.
async fn read_standalone_sessions(
    sources: &ClaudeSpawnSources,
    homes: &[ClaudeRegistryHome],
    launcher: &ClaudeProcessLauncher,
    purpose: ListPurpose,
) -> Result<Vec<StandaloneTerminalSession>, DriverError> {
    let mut sessions = Vec::new();
    for home in homes {
        let rows = list_claude_agents(sources, home, purpose)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        // A process started before Claude Code listed it is among these.
        sessions.extend(keep_standalone(
            rows,
            home.config_folder(),
            home.place(),
            &launcher.live_process_ids(home.place()),
        ));
    }
    Ok(sessions)
}

/// One optional activity read after a new transcript appears. A conflicting PID or
/// session cannot name this pull. Never adopt an alternate id from the registry.
pub(crate) async fn pull_ready(
    sources: &ClaudeSpawnSources,
    home: &ClaudeRegistryHome,
    pid: u32,
    requested: &str,
) -> Result<bool, DriverError> {
    let Ok(rows) = list_claude_agents(sources, home, ListPurpose::Activity).await else {
        return Ok(false);
    };
    let mut ready = false;
    for row in rows {
        let same_process = row.pid == Some(u64::from(pid));
        let same_session = row.session_id.as_deref() == Some(requested);
        if same_process && same_session {
            ready = matches!(
                read_activity(row.status.or(row.state), row.waiting_for),
                StandaloneTerminalActivity::Idle
                    | StandaloneTerminalActivity::WaitingOnPerson { .. }
            );
        } else if same_process && row.session_id.is_some() || same_session && row.pid.is_some() {
            return Err(DriverError::Internal(
                "Claude Code reported a different owner for the local copy.".into(),
            ));
        }
    }
    Ok(ready)
}

// One run of the list on `home`, ended past its time bound.
async fn list_claude_agents(
    sources: &ClaudeSpawnSources,
    home: &ClaudeRegistryHome,
    purpose: ListPurpose,
) -> Result<Vec<ClaudeAgentsListRow>, ClaudeAgentsListError> {
    match tokio::time::timeout(
        CLAUDE_AGENTS_LIST_TIMEOUT,
        run_claude_agents(sources, home, purpose),
    )
    .await
    {
        Ok(listed) => listed,
        Err(_elapsed) => Err(ClaudeAgentsListError::PastTimeBound),
    }
}

async fn registry_environment<'home>(
    sources: &ClaudeSpawnSources,
    home: &'home ClaudeRegistryHome,
) -> Result<(Vec<(String, String)>, Option<&'home std::path::Path>), DriverError> {
    match home {
        ClaudeRegistryHome::Person(folder) => {
            let environment = sources.environment_without_home(&[], &[])?;
            let current = personal_registry_folder(sources, &environment).await?;
            if current.as_ref() != Some(folder) {
                return Err(internal(io::Error::other(
                    "Claude Code's personal configuration folder changed",
                )));
            }
            Ok((environment, None))
        }
        ClaudeRegistryHome::Distribution { guest, folder } => {
            if let Some(account) = &guest.account {
                let folders = ClaudeAccountFolders::from(account);
                Ok((
                    sources.read_environment(
                        Some(guest),
                        ClaudeProcessHome::Account { folders: &folders },
                    )?,
                    Some(folder),
                ))
            } else {
                Ok((
                    sources.read_environment(Some(guest), ClaudeProcessHome::Plugins { folder })?,
                    None,
                ))
            }
        }
        ClaudeRegistryHome::Account(folders) => {
            let folder = folders.configuration_folder.as_path();
            Ok((
                sources.account_process_environment(folders, &[], &[])?,
                Some(folder),
            ))
        }
    }
}

// Runs the list on `home`, in the environment a session on that home starts with but for the
// switch that turns `claude agents` off, which every process the daemon starts carries, unless the
// person's own environment sets it; its build resolved there and its scratch folder made first.
async fn run_claude_agents(
    sources: &ClaudeSpawnSources,
    home: &ClaudeRegistryHome,
    purpose: ListPurpose,
) -> Result<Vec<ClaudeAgentsListRow>, ClaudeAgentsListError> {
    let (mut environment, account_home) = registry_environment(sources, home)
        .await
        .map_err(ClaudeAgentsListError::Build)?;
    // Watching activity must leave the active profile and its setup alone.
    if matches!(purpose, ListPurpose::Directory)
        && let Some(folder) = account_home
        && home.place().is_none()
    {
        sources
            .own_setup
            .hand_over_for(folder, None)
            .await
            .map_err(internal)
            .map_err(ClaudeAgentsListError::Build)?;
    }
    if let Some(background_work) = &DESCRIPTOR.background_work {
        let off_switch = background_work.off_switch.0;
        let native = sources.base_environment.snapshot();
        let (rules, login) = match home {
            ClaudeRegistryHome::Distribution { guest, .. } => {
                (PathRules::Posix, guest.environment.as_slice())
            }
            _ => (PathRules::NATIVE, &*native),
        };
        if rules.environment_value(login, off_switch).is_none() {
            remove_environment_names(&mut environment, &[off_switch], rules);
        }
    }
    let (executable, working_folder) = if let ClaudeRegistryHome::Distribution { guest, .. } = home
    {
        let executable = resolve_guest_build(&sources.spawner, guest, &environment)
            .await
            .map_err(ClaudeAgentsListError::Build)?;
        let working_folder = Request::ControlFolder
            .send::<PathBuf>(&sources.spawner, guest)
            .await
            .map_err(ClaudeAgentsListError::Build)?;
        (executable, working_folder)
    } else {
        let executable =
            resolve_claude_build(&sources.command_search, &sources.home_folder, environment)
                .await
                .map_err(ClaudeAgentsListError::Build)?;
        let working_folder =
            compose_claude_scratch_folder(&sources.provider_scratch_folder, home.config_folder());
        tokio::fs::create_dir_all(&working_folder)
            .await
            .map_err(ClaudeAgentsListError::ScratchFolder)?;
        (executable, working_folder)
    };
    let (ended, reply) = run_claude_one_shot_reply(
        &sources.spawner,
        &executable,
        &CLAUDE_AGENTS_LIST_ARGUMENTS,
        account_home,
        &working_folder,
        CLAUDE_AGENTS_LIST_MAX_BYTES,
        ClaudeCommandInput::KeepErrors,
    )
    .await
    .map_err(ClaudeAgentsListError::Run)?;
    read_agents_list(&ended, reply)
}

// The entries of a clean exit's whole reply.
fn read_agents_list(
    ended: &ClaudeOneShotExit,
    reply: Option<Vec<u8>>,
) -> Result<Vec<ClaudeAgentsListRow>, ClaudeAgentsListError> {
    if let Some(signal) = &ended.exit.signal_name {
        return Err(ClaudeAgentsListError::Signaled {
            signal: signal.clone(),
        });
    }
    let words = scrub_credentials(ended.error_output.as_deref().unwrap_or_default());
    if !ended.is_success() {
        return Err(ClaudeAgentsListError::Failed {
            exit_code: ended.exit.exit_code,
            words,
        });
    }
    let reply = reply.ok_or(ClaudeAgentsListError::PastSizeBound)?;
    parse_agents_list(&reply, words)
}

// The entries `reply` lists; `words`, Claude Code's error output, explains a reply that is no
// list, as when its agent view is switched off.
fn parse_agents_list(
    reply: &[u8],
    words: String,
) -> Result<Vec<ClaudeAgentsListRow>, ClaudeAgentsListError> {
    let reply = decode_inbound_json(reply);
    let mut deserializer = serde_json::Deserializer::from_str(&reply);
    let rows = <LenientList<ClaudeAgentsListRow> as Lenient>::read(&mut deserializer)
        .and_then(|rows| deserializer.end().map(|()| rows));
    match rows {
        Ok(Some(rows)) => Ok(rows.0),
        Ok(None) => Err(ClaudeAgentsListError::NotTheList { words }),
        Err(error) => Err(ClaudeAgentsListError::Unparsed {
            category: error.classify(),
            words,
        }),
    }
}

// Keep the home alongside the provider's id until the directory can match its owner.
fn keep_standalone(
    rows: Vec<ClaudeAgentsListRow>,
    home: &Path,
    place: Option<&WslPlace>,
    started_processes: &HashSet<u32>,
) -> Vec<StandaloneTerminalSession> {
    rows.into_iter()
        .filter_map(|row| {
            let id = row.session_id.filter(|id| !id.is_empty())?;
            let process_id = row
                .pid
                .and_then(|pid| u32::try_from(pid).ok())
                .filter(|pid| *pid != 0);
            if process_id.is_some_and(|pid| started_processes.contains(&pid)) {
                return None;
            }
            Some(StandaloneTerminalSession {
                reference: conversation_reference(&DESCRIPTOR.provider_id(), place, home, &id),
                distribution: place.cloned(),
                process_id,
                id,
                name: row.name,
                folder: row.cwd.map(PathBuf::from),
                activity: read_activity(row.status.or(row.state), row.waiting_for),
            })
        })
        .collect()
}

// What a session is doing from Claude Code's `status`, else a background job's `state`, and
// `waitingFor`; a word this reader does not know, or none, is carried as it came and never read as
// idle.
fn read_activity(
    status: Option<String>,
    waiting_for: Option<String>,
) -> StandaloneTerminalActivity {
    match status.as_deref() {
        Some(BUSY) => StandaloneTerminalActivity::Working,
        Some(WAITING) => StandaloneTerminalActivity::WaitingOnPerson { waiting_for },
        Some(IDLE) => StandaloneTerminalActivity::Idle,
        Some(_) | None => StandaloneTerminalActivity::Reported { status },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use serde_json::json;
    use sidekicks_provider::driver::contract::params_and_results::{
        StandaloneTerminalActivity, StandaloneTerminalSession,
    };

    use super::{DESCRIPTOR, conversation_reference, keep_standalone, parse_agents_list};

    // The list preserves waiting and unknown status words while excluding our live processes.
    #[test]
    fn an_agents_entry_lists_in_claude_codes_words_and_a_hosted_one_stays_out() {
        let reply = json!([
            {"pid": 4101, "cwd": "/work/tax", "kind": "interactive", "startedAt": 1,
             "sessionId": "s-typed", "name": "tax", "status": "waiting",
             "waitingFor": "permission prompt"},
            {"pid": 4102, "cwd": "/work/shop", "kind": "interactive", "startedAt": 2,
             "sessionId": "s-hosted", "name": "planner", "status": "busy"},
            {"pid": 4103, "cwd": "/work/shop", "kind": "interactive", "startedAt": 3,
             "sessionId": "s-helper", "status": "idle"},
            {"pid": 4104, "kind": "background", "startedAt": 4, "sessionId": "s-new",
             "status": "napping"},
        ])
        .to_string();
        let rows = parse_agents_list(reply.as_bytes(), String::new()).expect("the reply is a list");

        let home = PathBuf::from("/config");
        let listed = keep_standalone(rows, &home, None, &HashSet::from([4102, 4103]));

        assert_eq!(
            listed,
            [
                StandaloneTerminalSession {
                    reference: conversation_reference(
                        &DESCRIPTOR.provider_id(),
                        None,
                        &home,
                        "s-typed"
                    ),
                    distribution: None,
                    process_id: Some(4101),
                    id: "s-typed".to_owned(),
                    name: Some("tax".to_owned()),
                    folder: Some(PathBuf::from("/work/tax")),
                    activity: StandaloneTerminalActivity::WaitingOnPerson {
                        waiting_for: Some("permission prompt".to_owned()),
                    },
                },
                StandaloneTerminalSession {
                    reference: conversation_reference(
                        &DESCRIPTOR.provider_id(),
                        None,
                        &home,
                        "s-new"
                    ),
                    distribution: None,
                    process_id: Some(4104),
                    id: "s-new".to_owned(),
                    name: None,
                    folder: None,
                    activity: StandaloneTerminalActivity::Reported {
                        status: Some("napping".to_owned()),
                    },
                },
            ]
        );
    }
}
