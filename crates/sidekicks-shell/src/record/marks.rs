//! Read authenticated shell marks and maintain the offsets of live command output.
use super::{ShellMark, ShellMarkFilter};
use bytes::Bytes;
use sidekicks_contracts::command::ExitCode;
use sidekicks_contracts::terminal::TerminalCommandEnd;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::mutex_lock::lock;
use sidekicks_terminal::OutputFilter;
use std::sync::atomic::Ordering;

impl ShellMarkFilter {
    /// Count display history before the first mark so a command selection never includes it.
    pub(crate) fn with_history(mut self, history: Bytes) -> Self {
        self.offset = u64::try_from(history.len()).expect("a window fits");
        self.history = history;
        self
    }
}

impl OutputFilter for ShellMarkFilter {
    fn take_history(&mut self) -> Bytes {
        std::mem::take(&mut self.history)
    }

    fn filter(&mut self, chunk: &[u8], kept: &mut Vec<u8>) {
        self.marks.clear();
        self.reader.read(chunk, kept, &mut self.marks);
        self.note_output(kept.len());
        // Write admission must see a command and the marks from the same output chunk.
        let command = lock(&self.state.command);
        if let Some(command) = command.as_ref() {
            command.read(kept, &self.marks);
        }
        if self.marks.is_empty() {
            return;
        }
        if self
            .marks
            .iter()
            .any(|mark| matches!(mark, ShellMark::Prompt { .. }))
        {
            *lock(&self.state.prompt_folder) = self.reader.take_prompt_folder();
            self.state
                .has_input_since_prompt
                .store(false, Ordering::SeqCst);
            self.state.is_reporting.store(true, Ordering::SeqCst);
        }
        // An end mark with no exit code follows a prompt at which no command ran, so it ends none.
        let last_exit_code = self.marks.iter().rev().find_map(|mark| match mark {
            ShellMark::CommandEnd {
                exit_code: Some(exit_code),
                ..
            } => Some(*exit_code),
            ShellMark::Prompt { .. }
            | ShellMark::CommandStart { .. }
            | ShellMark::CommandEnd {
                exit_code: None, ..
            } => None,
        });
        if let Some(exit_code) = last_exit_code {
            *lock(&self.state.last_command_end) = Some(TerminalCommandEnd {
                exit_code: ExitCode::new(exit_code)
                    .expect("a mark's exit code has at most ten digits, far inside 2^53"),
                ended_at: WireInstant::now(),
            });
        }
        let marks = &self.marks;
        self.state.seen.send_modify(|seen| {
            for mark in marks {
                seen.at_prompt = matches!(mark, ShellMark::Prompt { .. });
                match *mark {
                    ShellMark::Prompt { .. } => {
                        seen.is_running = false;
                        seen.prompts += 1;
                    }
                    ShellMark::CommandStart { .. } => {
                        self.state.no_command_marks.store(false, Ordering::SeqCst);
                        seen.is_running = true;
                        seen.command_starts += 1;
                    }
                    ShellMark::CommandEnd { exit_code, .. } => {
                        seen.is_running = false;
                        seen.command_ends += 1;
                        seen.last_exit_code = exit_code;
                    }
                }
            }
        });
        self.list.mark_changed();
    }

    fn finish(&mut self, kept: &mut Vec<u8>) {
        self.reader.finish(kept);
        if let Some(command) = lock(&self.state.command).as_ref() {
            command.read(kept, &[]);
        }
    }
}
