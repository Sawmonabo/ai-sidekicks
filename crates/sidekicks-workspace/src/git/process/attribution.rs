//! Only a provider command paired to a run receives Git settings, in its own environment.
//! The hook checks the repository before editing Git's message. No personal config changes.

use std::env::consts::EXE_SUFFIX;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{PathRules, create_missing_private_folders};
use sidekicks_std::file::atomic_write::write_and_flush_if_changed;
use sidekicks_std::standard_error::write_error_line;

use super::version::GitFeature;
use super::{GitError, GitRunner};

mod message;

const PROGRAM: &str = "sidekicks-daemon";
const FORWARDERS: &str = "git-hooks";
const EVENT: &str = "prepare-commit-msg";
const SESSION: &str = "SIDEKICKS_GIT_SESSION";
const RUN: &str = "SIDEKICKS_GIT_RUN";
const CONFIG_COUNT: &str = "GIT_CONFIG_COUNT";
const HOOKS_PATH: &str = "core.hooksPath";

// Restore the original settings before asking Git for the configured or common hook path.
// Leave the arguments, working directory, input and veto of each hook intact. Never pretend
// a receiving hook updated a branch if no such hook was installed.
const FORWARDER: &[u8] = br#"#!/bin/sh
event=${0##*/}
export GIT_CONFIG_COUNT="$SIDEKICKS_GIT_OLD_COUNT"
original=$(git --no-optional-locks rev-parse --git-path "hooks/$event") || exit 1
if test -x "$original" && test ! -d "$original"; then
    if test "$original" -ef "$0"; then exit 1; fi
    if test "$event" != prepare-commit-msg; then exec "$original" "$@"; fi
    "$original" "$@" || exit $?
elif test "$event" = push-to-checkout || test "$event" = proc-receive; then
    exit 1
fi
if test "$event" = prepare-commit-msg; then
    exec "$SIDEKICKS_GIT_PROGRAM" hook git "$event" "$@"
fi
"#;

/// Registration available on the Git selected for the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentHook {
    /// A named command alongside the user's hooks.
    Configured,
    /// A forwarding folder on Git before 2.54.
    Forwarded,
}

/// The agent whose admitted command may activate the hook for its session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandOwner {
    /// The session that supplied the marker.
    pub session_id: SessionId,
    /// The run established by the command's provider call.
    pub run_id: RunId,
}

impl GitRunner {
    /// Select the registration when preparing a Git session in its own place. Fails when
    /// the selected Git cannot report a version.
    pub async fn agent_hook(&self, place: Option<&Place>) -> Result<AgentHook, GitError> {
        let feature = GitFeature::ConfiguredHooks;
        Ok(
            if self
                .clone()
                .running_guests_only()
                .version(place, feature)
                .await?
                .has(feature)
            {
                AgentHook::Configured
            } else {
                AgentHook::Forwarded
            },
        )
    }
}

impl AgentHook {
    /// A provider can outlive many turns. Its session marker records no particular run.
    pub fn marker(self, session: SessionId, common: &Path) -> Option<(String, String)> {
        let mode = match self {
            Self::Configured => "configured",
            Self::Forwarded => "forwarded",
        };
        Some((
            SESSION.to_owned(),
            format!("{mode}:{session}:{}", common.to_str()?),
        ))
    }

    fn read(marker: &str) -> Option<(Self, SessionId, &Path)> {
        let (mode, tail) = marker.split_once(':')?;
        let (session, common) = tail.split_once(':')?;
        let session = SessionId::new(session).ok()?;
        let registration = match mode {
            "configured" => Self::Configured,
            "forwarded" => Self::Forwarded,
            _ => return None,
        };
        Some((registration, session, Path::new(common)))
    }
}

/// Settings for one admitted command. Preserve the inherited config sequence and decline
/// a command with an existing hooks path override.
pub fn command_environment(
    owner: CommandOwner,
    wrapper: &Path,
    rules: PathRules,
    read: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let Some(marker) = read(SESSION) else {
        return Vec::new();
    };
    let Some((registration, session, _)) = AgentHook::read(&marker) else {
        return Vec::new();
    };
    if session != owner.session_id {
        return Vec::new();
    }
    let run = owner.run_id;
    let Some(wrapper) = wrapper
        .to_str()
        .filter(|name| rules.names_complete_location(name))
    else {
        return Vec::new();
    };
    let Some((folder, _)) = wrapper.rsplit_once(|c| rules.is_separator(c)) else {
        return Vec::new();
    };
    let Ok(count) = read(CONFIG_COUNT).map_or(Ok(0), |value| value.parse::<u16>()) else {
        return Vec::new();
    };
    for index in 0..count {
        let Some(key) = read(&format!("GIT_CONFIG_KEY_{index}")) else {
            return Vec::new();
        };
        if key.eq_ignore_ascii_case(HOOKS_PATH) {
            return Vec::new();
        }
    }
    let suffix = if rules == PathRules::Posix {
        ""
    } else {
        EXE_SUFFIX
    };
    let program = rules.join(folder, &format!("{PROGRAM}{suffix}"));
    let program = rules.posix_form(Path::new(&program));
    let mut pairs = vec![
        (RUN.to_owned(), run.to_string()),
        ("SIDEKICKS_GIT_PROGRAM".to_owned(), program),
    ];
    let mut next = usize::from(count);
    let mut add = |key: &str, value: &str| {
        pairs.push((format!("GIT_CONFIG_KEY_{next}"), key.to_owned()));
        pairs.push((format!("GIT_CONFIG_VALUE_{next}"), value.to_owned()));
        next += 1;
    };
    match registration {
        AgentHook::Configured => {
            // Events accumulate. Reset only our private name before assigning its event.
            let key = format!("hook.sidekicks-{run}");
            add(&format!("{key}.event"), "");
            add(&format!("{key}.event"), EVENT);
            add(
                &format!("{key}.command"),
                &format!("\"$SIDEKICKS_GIT_PROGRAM\" hook git {EVENT}"),
            );
        }
        AgentHook::Forwarded => {
            add(HOOKS_PATH, &rules.join(folder, FORWARDERS));
            pairs.push(("SIDEKICKS_GIT_OLD_COUNT".to_owned(), count.to_string()));
        }
    }
    pairs.push((CONFIG_COUNT.to_owned(), next.to_string()));
    pairs
}

/// The daemon's ordinary name beside the wrapper, including in a guest installation.
pub fn hook_program_path(folder: &Path) -> PathBuf {
    folder.join(format!("{PROGRAM}{EXE_SUFFIX}"))
}

/// Install the hooks for older Git in the daemon's private program folder. Fail on an
/// inaccessible folder or a script that could not be installed.
pub fn install_forwarders(folder: &Path) -> io::Result<()> {
    let hooks = folder.join(FORWARDERS);
    create_missing_private_folders(&hooks)?;
    for event in [
        "applypatch-msg",
        "pre-applypatch",
        "post-applypatch",
        "pre-commit",
        "pre-merge-commit",
        EVENT,
        "commit-msg",
        "post-commit",
        "pre-rebase",
        "post-checkout",
        "post-merge",
        "pre-push",
        "pre-receive",
        "update",
        "proc-receive",
        "post-receive",
        "post-update",
        "reference-transaction",
        "push-to-checkout",
        "pre-auto-gc",
        "post-rewrite",
        "sendemail-validate",
        "fsmonitor-watchman",
        "p4-changelist",
        "p4-prepare-changelist",
        "p4-post-changelist",
        "p4-pre-submit",
        "post-index-change",
    ] {
        write_and_flush_if_changed(&hooks.join(event), FORWARDER, 0o700)
            .map_err(io::Error::other)?;
    }
    Ok(())
}

/// Run the daemon's hook before a service runtime starts. An unsuccessful edit stops Git.
pub fn run_git_hook(arguments: &[OsString]) -> ExitCode {
    let [event, path, rest @ ..] = arguments else {
        return ExitCode::FAILURE;
    };
    if event != EVENT {
        return ExitCode::FAILURE;
    }
    let Some(run) = std::env::var(RUN)
        .ok()
        .and_then(|value| RunId::new(&value).ok())
    else {
        return ExitCode::SUCCESS;
    };
    let marker = std::env::var(SESSION).unwrap_or_default();
    let Some((registration, _, common)) = AgentHook::read(&marker) else {
        return ExitCode::SUCCESS;
    };
    let explicit = rest.first().is_some_and(|source| source == "message");
    match message::prepare(registration, common, Path::new(path), run, explicit) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            write_error_line(&format!("Git could not record the agent run: {error}"));
            ExitCode::FAILURE
        }
    }
}
