//! A deliberate restart keeps an empty prompt's tab, never its PTY or authority.
//! Snapshot the order after admission closes, then read folders without table locks.
//! The process and prompt must still be the ones observed before the read.

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::{TerminalId, TerminalShellStatus};
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_platforms::{
    DOES_SHELL_MODE_KEEP_ITS_FOLDER, PathRules, read_process_working_folder, wsl,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::retry::waits::RETRY_WAITS;
use sidekicks_terminal::SCROLLBACK_WINDOW_BYTES;
use sidekicks_terminal::command_output::CommandOutput;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use super::ShellTable;
use crate::output::stream::ShellOutputSource as _;
use crate::record::{ShellOpenKey, ShellOrigin, ShellRecord};
use crate::resize::ShellSize;

/// One JSON record can escape every byte and includes the folder and tab metadata.
const MAX_RECORD_BYTES: usize = 6 * SCROLLBACK_WINDOW_BYTES + 1024 * 1024;

/// A restart reading. The scrollback stays in its current window until written.
pub struct ShellRestart {
    blocked: usize,
    folder_unavailable: bool,
    tabs: Vec<IdleTab>,
}

/// An update follows prompt changes and guest recovery. Only an unavailable
/// folder in a live shell also needs a finite series of scheduled rereads.
pub struct RestartChanges {
    table: Arc<ShellTable>,
    activity: watch::Receiver<()>,
    guests: watch::Receiver<Vec<WslPlace>>,
    retry: Option<Instant>,
    failures: usize,
}

impl RestartChanges {
    /// Arm notifications before reading. Unrelated commits never defer a retry.
    pub async fn read(&mut self) -> ShellRestart {
        self.activity.mark_unchanged();
        self.guests.mark_unchanged();
        let reading = self.table.prepare_restart().await;
        self.retry = if reading.folder_unavailable {
            RETRY_WAITS.get(self.failures).map(|wait| {
                self.failures += 1;
                Instant::now() + *wait
            })
        } else {
            self.failures = 0;
            None
        };
        reading
    }

    /// Check for a race with the latest reading, including at the final idle decision.
    pub fn has_changed(&self) -> Result<bool, watch::error::RecvError> {
        Ok(self.activity.has_changed()? || self.guests.has_changed()?)
    }

    /// Wait for a prompt, a live guest change or the next scheduled folder read.
    /// Return an error when the shell table closes.
    pub async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        tokio::select! {
            change = self.activity.changed() => change,
            change = self.guests.changed() => change,
            () = async {
                if let Some(at) = self.retry {
                    sleep_until(at).await;
                }
            }, if self.retry.is_some() => Ok(()),
        }
    }
}

struct IdleTab {
    shell: Arc<ShellRecord>,
    prompt: u64,
    folder: PathBuf,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SavedTab {
    session_id: SessionId,
    tab_id: TerminalId,
    place: Option<Place>,
    folder: PathBuf,
    rows: u16,
    columns: u16,
    text: String,
}

impl ShellTable {
    /// Subscribe before reading the list. An opening, input, lease change, prompt
    /// or exit can change the answer, even when no window follows this session.
    pub fn restart_changes(self: &Arc<Self>) -> RestartChanges {
        RestartChanges {
            table: Arc::clone(self),
            activity: self.shared.activity.subscribe(),
            guests: wsl::running_distributions(self.shared.deps.terminals.spawner()),
            retry: None,
            failures: 0,
        }
    }

    /// Count unresolved starts and live shells without a proven empty prompt.
    /// Read the folder where each eligible shell runs, including inside a distribution.
    pub async fn prepare_restart(&self) -> ShellRestart {
        let (mut blocked, shells) = {
            let sessions = self.shared.lock_sessions();
            let mut shells = Vec::new();
            let mut blocked = 0;
            for session in sessions.values() {
                blocked += session.opening.len();
                for id in &session.order {
                    if let Some(shell) = session.shells.get(id)
                        && matches!(shell.status(), TerminalShellStatus::Running {})
                    {
                        if session.close_holds != 0 {
                            blocked += 1;
                        } else {
                            shells.push(Arc::clone(shell));
                        }
                    }
                }
            }
            (blocked, shells)
        };
        let mut tabs = Vec::new();
        let mut folder_unavailable = false;
        for shell in shells {
            if let Some(prompt) = shell.restart_prompt()
                && let Some(folder) = shell.restart_folder().await.unwrap_or_else(|_| {
                    folder_unavailable = true;
                    None
                })
                && valid_folder(shell.place.as_ref(), &folder)
                && shell.restart_prompt() == Some(prompt)
            {
                tabs.push(IdleTab {
                    shell,
                    prompt,
                    folder,
                });
            } else {
                blocked += 1;
            }
        }
        ShellRestart {
            blocked,
            folder_unavailable,
            tabs,
        }
    }

    /// Read one bounded tab at a time, in saved order, before publishing the gateway.
    /// Invalid data aborts the read. A deleted session cannot prevent another one returning.
    pub async fn restore_tabs(&self, mut input: impl AsyncBufRead + Unpin) -> io::Result<()> {
        let mut line = Vec::new();
        let mut restored = HashSet::new();
        loop {
            line.clear();
            let mut record =
                (&mut input).take(u64::try_from(MAX_RECORD_BYTES).expect("the bound fits"));
            if record.read_until(b'\n', &mut line).await? == 0 {
                return Ok(());
            }
            if line.last() != Some(&b'\n') {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let tab: SavedTab = serde_json::from_slice(&line)?;
            if !tab.is_valid() || !restored.insert(tab.tab_id.clone()) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let session_id = tab.session_id;
            let key = ShellOpenKey {
                resume_binding_id: None,
                client_idempotency_key: ClientUuid::new(mint_uuid_v7().to_string())
                    .expect("a minted UUID"),
                sandbox: None,
            };
            if self
                .shared
                .start_shell(
                    &session_id,
                    key,
                    None,
                    self.shared.next_sequence(),
                    Some(tab),
                )
                .await
                .is_err()
            {
                tracing::warn!("a terminal's session or location is no longer available");
            }
        }
    }
}

impl ShellRestart {
    /// An update must wait while this count is nonzero. A deliberate runtime restart
    /// may still bring back the idle tabs.
    pub fn blocker_count(&self) -> usize {
        self.blocked
    }

    /// Whether any history needs publishing.
    pub fn has_tabs(&self) -> bool {
        !self.tabs.is_empty()
    }

    /// Called once more immediately before publishing the private handoff.
    pub fn is_current(&self) -> bool {
        self.tabs
            .iter()
            .all(|tab| tab.shell.restart_prompt() == Some(tab.prompt))
    }

    /// Write only display text. The same listener-free rendering used for command
    /// output handles redraws without copying OSC, device queries or executable controls.
    pub fn write(&self, mut output: impl Write) -> io::Result<()> {
        for tab in &self.tabs {
            let shell = &tab.shell;
            let size = shell.size();
            let mut display = CommandOutput::new(size.rows, size.columns);
            display.push(&shell.read_window().bytes);
            let saved = SavedTab {
                session_id: shell.session_id,
                tab_id: shell
                    .restored_tab_id
                    .as_ref()
                    .unwrap_or(&shell.terminal_id)
                    .clone(),
                folder: tab.folder.clone(),
                place: shell.place.clone(),
                rows: size.rows,
                columns: size.columns,
                text: display.read().text,
            };
            serde_json::to_writer(&mut output, &saved)?;
            output.write_all(b"\n")?;
        }
        output.flush()
    }
}

fn valid_folder(place: Option<&Place>, folder: &Path) -> bool {
    let rules = match place {
        Some(Place::Wsl(_)) => PathRules::Posix,
        _ => PathRules::NATIVE,
    };
    folder
        .to_str()
        .is_some_and(|path| !path.contains('\0') && rules.names_complete_location(path))
}

impl SavedTab {
    fn is_valid(&self) -> bool {
        self.text.len() <= SCROLLBACK_WINDOW_BYTES
            && sidekicks_terminal::check_screen_size(self.rows, self.columns).is_ok()
            && valid_folder(self.place.as_ref(), &self.folder)
    }

    pub(super) fn into_launch(self) -> (ShellOrigin, Bytes) {
        let origin = ShellOrigin {
            folder: self.folder,
            place: self.place,
            size: ShellSize {
                rows: self.rows,
                columns: self.columns,
            },
            restored_tab_id: Some(self.tab_id),
        };
        // Never let even a damaged handoff ask the pane a question or set its title.
        let mut text = self.text;
        text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
        let mut history = text.replace('\n', "\r\n");
        if !history.is_empty() && !history.ends_with('\n') {
            history.push_str("\r\n");
        }
        history.push_str("\x1b[2mTerminal restored\x1b[0m\r\n");
        (origin, history.into())
    }
}

impl ShellRecord {
    fn restart_prompt(&self) -> Option<u64> {
        if self.key.sandbox.is_some()
            || self.key.is_conversation()
            || self.is_removed()
            || self.handle().is_none()
        {
            return None;
        }
        self.lease.restart_prompt(|| {
            let command = lock(&self.marks.command);
            let seen = *self.marks.subscribe().borrow();
            (self.marks.is_reporting()
                && seen.at_prompt
                && !seen.is_running
                && !self.marks.has_input_since_prompt()
                && !self.input.has_pending_input()
                && !self.marks.reserved.load(Ordering::Acquire)
                && command.is_none())
            .then_some(seen.prompts)
        })
    }

    async fn restart_folder(self: &Arc<Self>) -> io::Result<Option<PathBuf>> {
        if let Some(Place::Wsl(place)) = &self.place {
            let folder = wsl::request_if_running::<Option<PathBuf>>(
                self.terminals().spawner(),
                place,
                &crate::wsl::Request::WorkingFolder(self.terminal_id.clone()),
            )
            .await?;
            // A missing channel clears only when the guest returns. Keep the
            // prompt blocked without spending retries or starting a guest.
            return folder
                .map(|folder| folder.ok_or_else(|| io::ErrorKind::NotFound.into()))
                .transpose();
        }
        if DOES_SHELL_MODE_KEEP_ITS_FOLDER {
            return Ok(self.marks.prompt_folder());
        }
        let shell = Arc::clone(self);
        let Some(handle) = self.handle() else {
            return Ok(None);
        };
        tokio::task::spawn_blocking(move || process_folder(|| shell.terminals().process_id(handle)))
            .await?
            .map(Some)
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }
}

/// Read the folder only while the same live handle vouches for the process id.
pub(crate) fn process_folder(process_id: impl Fn() -> Option<u32>) -> Option<PathBuf> {
    let pid = process_id()?;
    let folder = read_process_working_folder(pid).ok()?;
    (process_id() == Some(pid)).then_some(folder)
}
