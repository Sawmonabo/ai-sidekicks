//! Retain only the latest command boundaries. A read uses the existing
//! scrollback, with neither a subscription nor an independent history.

use sidekicks_contracts::terminal::{OutputOffset, TerminalOutputSelection};
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_std::mutex_lock::lock;
use sidekicks_terminal::command_output::CommandOutput;

use super::{ShellMark, ShellMarkFilter, ShellRecord, lock_screen};

/// The start and first end of one marked command, excluding the prompt and typed line.
pub(super) struct MarkedOutput {
    id: ClientUuid,
    start: u64,
    end: Option<u64>,
}

impl ShellMarkFilter {
    pub(super) fn note_output(&mut self, bytes: usize) {
        let base = self.offset;
        self.offset += u64::try_from(bytes).expect("a terminal read fits");
        if self.marks.is_empty() {
            return;
        }
        let cursor = |index| base + u64::try_from(index).expect("a mark falls inside a read");
        let mut latest = lock(&self.state.recent_output);
        for mark in &self.marks {
            match *mark {
                ShellMark::CommandStart { offset } => {
                    *latest = Some(MarkedOutput {
                        id: ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID"),
                        start: cursor(offset),
                        end: None,
                    });
                }
                ShellMark::CommandEnd { offset, .. } | ShellMark::Prompt { offset } => {
                    if let Some(command) = latest.as_mut() {
                        command.end.get_or_insert_with(|| cursor(offset));
                    }
                }
            }
        }
    }
}

impl ShellRecord {
    /// A local clear can only narrow the output available to an agent.
    pub(crate) fn forget_output_selection(&self) {
        if lock(&self.marks.recent_output).take().is_some() {
            self.list.mark_changed();
        }
    }

    /// No output is copied to the picker. Even a running command offers only
    /// the bytes already on the screen when the terminal list was read.
    pub(crate) fn recent_output(&self) -> Option<TerminalOutputSelection> {
        let screen = self.lock_state().screen.clone()?;
        let latest = lock(&self.marks.recent_output);
        let command = latest.as_ref()?;
        let screen = lock_screen(&screen);
        let from = command.start.max(screen.retained_from());
        let through = command
            .end
            .unwrap_or_else(|| screen.output_offset())
            .min(screen.output_offset());
        (through > from).then_some(TerminalOutputSelection {
            id: command.id.clone(),
            from: OutputOffset::new(from)?,
            through: OutputOffset::new(through)?,
        })
    }

    /// The filter sees marks before the native or guest screen commits the
    /// bytes. Publish a changed range only after the output reaches that screen.
    pub(crate) fn output_committed(&self, previous: &mut Option<TerminalOutputSelection>) {
        if self.list.follower_count() == 0 {
            *previous = None;
            return;
        }
        let current = self.recent_output();
        if current != *previous {
            *previous = current;
            self.list.refresh();
        }
    }

    /// Whether this shell still holds the exact selected bytes.
    pub(crate) fn retains(&self, selection: &TerminalOutputSelection) -> bool {
        !self.is_removed()
            && self.recent_output().is_some_and(|latest| {
                latest.id == selection.id
                    && latest.from <= selection.from
                    && selection.from < selection.through
                    && latest.through >= selection.through
            })
    }

    /// Never substitute later output or shorten the authorized input range.
    pub(crate) fn selected_output(&self, selection: &TerminalOutputSelection) -> Option<String> {
        if !self.retains(selection) {
            return None;
        }
        let (screen, size) = {
            let state = self.lock_state();
            (state.screen.clone()?, state.size)
        };
        let length = usize::try_from(selection.through.get() - selection.from.get()).ok()?;
        let bytes = lock_screen(&screen).output_after(selection.from.get(), length)?;
        if bytes.len() != length {
            return None;
        }
        let mut output = CommandOutput::new(size.rows, size.columns);
        output.push(&bytes);
        let answer = crate::command::answer_text(&output.read());
        self.retains(selection).then_some(answer)
    }
}
