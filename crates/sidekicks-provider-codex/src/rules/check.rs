//! Ask the installed CLI about the exact bytes being listed or published.
//! Each check gets an isolated snapshot on the filesystem that owns the rules.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_platforms::wsl::{guest_environment, guest_folders};
use sidekicks_platforms::{LoginEnvironment, Spawner};
use sidekicks_provider::command_search::ProviderCommandSearch;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::installation::installation_environment;
use sidekicks_provider::spawned_version::resolve_provider_executable;
use sidekicks_provider::wsl;
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::service::command::{CodexCommandError, run_codex_command};
use crate::service::supervisor::start::compose_codex_native_launch;

/// A missing, unsupported or unavailable command gives no verdict.
pub(crate) enum Verdict {
    /// Codex loaded the supplied rule text.
    Accepted,
    /// Codex rejected the file and supplied a reason.
    Refused(String),
    /// The command could not provide a usable verdict.
    Unavailable,
}

/// Resolve on the machine doing the read. A guest uses its login and its
/// distribution's configured override, never a program found on the host.
#[derive(Clone)]
pub(crate) enum RuleChecker {
    /// The daemon's native installation search.
    Native {
        /// Launches the local rule check.
        spawner: Spawner,
        /// Resolves the selected Codex installation.
        search: Arc<ProviderCommandSearch>,
        /// Supplies the local installation environment.
        login: LoginEnvironment,
        /// Data folder for the launch and temporary rule file.
        data: PathBuf,
    },
    /// A request already executing in the selected distribution.
    Guest {
        /// Launches the check inside the distribution.
        spawner: Spawner,
        /// The distribution's Codex command override, if configured.
        command: Option<String>,
    },
    /// Deterministic response in the existing filesystem fixtures.
    #[cfg(test)]
    Fixture(fn(&str) -> Verdict),
}

impl RuleChecker {
    /// No check is retried or treated as a provider decision if the command could not run.
    pub(super) async fn check(&self, home: &Path, path: &Path, text: &str) -> Verdict {
        self.run(home, path, text)
            .await
            .unwrap_or(Verdict::Unavailable)
    }

    async fn run(&self, home: &Path, path: &Path, text: &str) -> Option<Verdict> {
        let (spawner, data, executable) = match self {
            Self::Native {
                spawner,
                search,
                login,
                data,
            } => {
                let env = installation_environment(&login.snapshot(), &DESCRIPTOR, data)
                    .await
                    .ok()?;
                let command = search.native_command(&DESCRIPTOR).await.ok()?;
                let selected = resolve_provider_executable(search, &DESCRIPTOR, command, env, home)
                    .await
                    .ok()?;
                (spawner, data, selected)
            }
            Self::Guest { spawner, command } => {
                let data = &guest_folders(spawner).ok()?.data;
                let login = guest_environment(spawner).ok()?.snapshot();
                let env = installation_environment(&login, &DESCRIPTOR, data)
                    .await
                    .ok()?;
                let selected = wsl::executable(spawner, &DESCRIPTOR, command.clone(), env)
                    .await
                    .ok()?;
                (spawner, data, selected)
            }
            #[cfg(test)]
            Self::Fixture(check) => return Some(check(text)),
        };
        let executable = executable.into_launch().ok()?;
        let bytes = text.as_bytes().to_owned();
        let scratch = data.clone();
        let snapshot = tokio::task::spawn_blocking(move || {
            let mut file = tempfile::Builder::new()
                .suffix(".rules")
                .tempfile_in(scratch)
                .ok()?;
            file.write_all(&bytes).ok()?;
            Some(file.into_temp_path())
        })
        .await
        .ok()??;
        let temporary = snapshot.to_str()?;
        let arguments = ["execpolicy", "check", "--rules", temporary, "true"]
            .map(str::to_owned)
            .into();
        let launch = compose_codex_native_launch(data, &executable, arguments)
            .await
            .ok()?
            .launch;
        let until = Instant::now() + Duration::from_secs(10);
        match run_codex_command(spawner, launch, until, None).await {
            Ok(stdout) => {
                let reply = serde_json::from_str::<serde_json::Value>(&stdout).ok()?;
                reply
                    .get("matchedRules")?
                    .is_array()
                    .then_some(Verdict::Accepted)
            }
            Err(CodexCommandError::Refused { words, .. }) => {
                refusal(&words, temporary, path).map(Verdict::Refused)
            }
            Err(_) => None,
        }
    }
}

// A missing command and a failed file read say nothing about the rules.
// Keep Codex's reason and the line, never its traceback or source excerpts.
fn refusal(words: &str, temporary: &str, path: &Path) -> Option<String> {
    let heading = format!("Error: failed to parse policy at {temporary}");
    let mut lines = words.lines().map(str::trim);
    lines.find(|line| *line == heading)?;
    let location = format!("--> {temporary}:");
    let mut reason = None;
    let mut line_number = None;
    for line in lines {
        if let Some(coordinates) = line.strip_prefix(&location) {
            line_number = coordinates.split(':').next()?.parse::<usize>().ok();
            break;
        }
        if let Some(message) = line.strip_prefix("error: ") {
            reason = Some(message);
        } else if let Some(message) = line.strip_prefix("starlark error: error: ") {
            reason = Some(message);
        }
    }
    let reason = reason.unwrap_or("failed to parse policy");
    let reason = reason.replace(temporary, &path.to_string_lossy());
    let reason = match line_number {
        Some(number) => format!("Line {number} · {reason}"),
        None => reason,
    };
    Some(read_provider_words(&reason).map_or_else(
        || "failed to parse policy".to_owned(),
        |message| message.as_str().to_owned(),
    ))
}
