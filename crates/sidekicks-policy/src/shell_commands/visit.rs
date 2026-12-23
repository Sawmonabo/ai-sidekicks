//! Visit the commands a line can run, including shell input and lines from Git settings.

use std::sync::Arc;

use super::command_string::{CommandStringWords, command_string_words, runs_its_words_as_a_line};
use super::{ShellCommand, ShellLineReader, ShellLineReading};
use crate::destructive_git::{GitRunSettings, read_git_run_settings};

/// One part of a shell line that a command check can judge.
#[derive(Clone, Copy)]
pub enum ShellVisit<'a> {
    /// The line was incomplete, even if no words could be read.
    IncompleteLine,
    /// A possible command in the visible words of an incomplete line.
    PossibleCommand {
        /// The possible program name, without its folder.
        program: &'a str,
        /// The remaining words up to the next operator.
        arguments: &'a [String],
    },
    /// A command the parser identified.
    Command {
        /// The command past its wrappers.
        command: ShellCommand<'a>,
        /// Settings supplied to this invocation of Git, absent for other programs.
        git: Option<&'a GitRunSettings>,
    },
}

impl ShellLineReader {
    /// Visit each line's commands and the strings they hand to shells. The first value
    /// returned by `visit` ends the walk, so a conclusive refusal can stop further reads.
    pub fn visit_commands<T>(
        &mut self,
        reading: &ShellLineReading,
        mut visit: impl FnMut(ShellVisit<'_>) -> Option<T>,
    ) -> Option<T> {
        // Nested strings cost list entries instead of stack frames.
        let mut pending = Vec::new();
        let mut nested: Option<Arc<ShellLineReading>> = None;
        loop {
            let line = nested.as_deref().unwrap_or(reading);
            if !line.is_whole() {
                if let Some(value) = visit(ShellVisit::IncompleteLine) {
                    return Some(value);
                }
                for run in line.unread_word_runs() {
                    for (index, word) in run.iter().enumerate() {
                        let program = word.rsplit('/').next().unwrap_or(word);
                        let arguments = &run[index + 1..];
                        if let Some(value) =
                            visit(ShellVisit::PossibleCommand { program, arguments })
                        {
                            return Some(value);
                        }
                        self.read_possible_command_strings(program, arguments, &mut pending);
                    }
                }
            }
            for command in line.commands() {
                let settings = read_git_run_settings(line, command);
                if let Some(value) = visit(ShellVisit::Command {
                    command,
                    git: settings.as_ref(),
                }) {
                    return Some(value);
                }
                pending.extend(self.read_command_strings(command));
                if let Some(settings) = settings {
                    pending.extend(settings.shell_lines().map(|line| self.read(line)));
                }
            }
            nested = Some(pending.pop()?);
        }
    }

    // On an incomplete line only listed shells and eval can supply another line.
    fn read_possible_command_strings(
        &mut self,
        program: &str,
        arguments: &[String],
        pending: &mut Vec<Arc<ShellLineReading>>,
    ) {
        if !runs_its_words_as_a_line(program) {
            return;
        }
        for string in command_string_words(program, arguments.iter().map(String::as_str)) {
            pending.push(match string {
                CommandStringWords::Joined { from, end } => {
                    self.read(&arguments[from..end].join(" "))
                }
                CommandStringWords::One {
                    index,
                    skipped_bytes,
                } => self.read(&arguments[index][skipped_bytes..]),
            });
        }
    }
}
