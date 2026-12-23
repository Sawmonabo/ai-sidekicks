//! Which shell lines start a provider's background work, read wherever a line runs it, the strings
//! its shells run included: work no agent of the session holds, that `Stop` and `Interrupt` never
//! reach and that the session's receipt never shows, refused at every level in every session. The
//! forms come from each registered provider's own background-work facts, which the daemon's start
//! gathers once, so nothing here names a provider.

use std::sync::Arc;

use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_policy::destructive_git::read_git_run_settings;
use sidekicks_policy::shell_commands::{ShellLineReader, ShellLineReading, WordText, is_option};

use crate::driver::{BackgroundWork, ProviderDescriptor};

/// Every registered provider's background work: the names its command runs under, the
/// subcommands and flags that start the work, and the refusal an agent reads. Built once at the
/// daemon's start.
pub struct BackgroundWorkForms {
    providers: Vec<ProviderBackgroundWork>,
}

// One provider's background work and the program names that run it.
#[derive(Clone)]
struct ProviderBackgroundWork {
    provider: &'static str,
    command_names: Vec<&'static str>,
    work: &'static BackgroundWork,
}

impl BackgroundWorkForms {
    /// Uses the selected provider's own refusal first where command names overlap. A command
    /// starting another provider's background work is still refused.
    pub fn for_provider(self: &Arc<Self>, provider: Option<&ProviderId>) -> Arc<Self> {
        let Some(index) = provider.and_then(|id| {
            self.providers
                .iter()
                .position(|forms| forms.provider == id.as_str())
        }) else {
            return Arc::clone(self);
        };
        if index == 0 {
            return Arc::clone(self);
        }
        let mut providers = self.providers.clone();
        providers[..=index].rotate_right(1);
        Arc::new(Self { providers })
    }

    /// The background work of each of `descriptors` that has any, in their order.
    pub fn of_providers(descriptors: &[&'static ProviderDescriptor]) -> Self {
        Self {
            providers: descriptors
                .iter()
                .filter_map(|descriptor| {
                    Some(ProviderBackgroundWork {
                        provider: descriptor.id,
                        command_names: descriptor.command_names().collect(),
                        work: descriptor.background_work.as_ref()?,
                    })
                })
                .collect(),
        }
    }
}

/// The reason a command starts forbidden background work or runs one of the agent's
/// `denied_programs`, or `None` if it does neither. The lines its listed programs hand a shell,
/// the here-document or here-string a shell reads as its input on its own statement and the lines
/// its git settings hand a shell are reread on `reader` and judged as the line is; a shell fed by
/// a pipe or a file is not read; a line not read whole is also judged by the words it shows.
pub fn refuse_shell_command(
    forms: &BackgroundWorkForms,
    denied_programs: &[(&str, &'static str)],
    reader: &mut ShellLineReader,
    reading: &ShellLineReading,
) -> Option<&'static str> {
    inspect_lines(forms, denied_programs, reader, reading, |_| {})
}

/// Inspect nested shell commands too. Only the person's selected cases add a terminal prompt.
pub fn check_shared_shell_line(
    forms: &BackgroundWorkForms,
    reader: &mut ShellLineReader,
    reading: &ShellLineReading,
    choices: &sidekicks_contracts::machine::settings::CommandApprovalSettings,
) -> Result<bool, &'static str> {
    let mut needs_confirmation = false;
    let refusal = inspect_lines(forms, &[], reader, reading, |line| {
        needs_confirmation |= choices.yolo_confirm_unknown && !line.is_whole()
            || line.commands().any(|command| {
                choices.yolo_confirm_unknown && command.is_program_undecided()
                    || choices.yolo_confirm_removals && command.removes_files()
            });
    });
    match refusal {
        Some(reason) => Err(reason),
        None => Ok(needs_confirmation),
    }
}

fn inspect_lines(
    forms: &BackgroundWorkForms,
    denied_programs: &[(&str, &'static str)],
    reader: &mut ShellLineReader,
    reading: &ShellLineReading,
    mut inspect: impl FnMut(&ShellLineReading),
) -> Option<&'static str> {
    inspect(reading);
    // The strings still to judge, so a nesting depth costs a list entry and never a stack frame.
    let mut rereads: Vec<Arc<ShellLineReading>> = Vec::new();
    if let Some(refusal) = refusal_in(forms, denied_programs, reader, reading, &mut rereads) {
        return Some(refusal);
    }
    while let Some(reread) = rereads.pop() {
        inspect(&reread);
        if let Some(refusal) = refusal_in(forms, denied_programs, reader, &reread, &mut rereads) {
            return Some(refusal);
        }
    }
    None
}

/// Each of `forms`' background-work forms written plainly, `<program> <subcommand or flag>`, once
/// each, for a provider's own deny rules at the levels that never ask; every other spelling is
/// read by [`refuse_shell_command`] in the provider's pre-tool hook.
pub fn plain_background_work_forms(forms: &BackgroundWorkForms) -> Vec<String> {
    let mut plain: Vec<String> = Vec::new();
    for provider in &forms.providers {
        let work = provider.work;
        for name in &provider.command_names {
            for word in work.subcommands.iter().chain(work.flags) {
                let form = format!("{name} {word}");
                if !plain.contains(&form) {
                    plain.push(form);
                }
            }
        }
    }
    plain
}

// The refusal for a command of `reading` that starts background work, or for the words the line
// shows when it is not read whole, as the destructive-git reader reads both; each string a
// command hands a shell, or its git settings do, or a listed shell or `eval` in a run of a line
// not read whole does, is read and left in `rereads` to be judged in its place. A command is read
// by the words its text spells, so one whose program only the run decides is judged by those
// words alone.
fn refusal_in(
    forms: &BackgroundWorkForms,
    denied_programs: &[(&str, &'static str)],
    reader: &mut ShellLineReader,
    reading: &ShellLineReading,
    rereads: &mut Vec<Arc<ShellLineReading>>,
) -> Option<&'static str> {
    if !reading.is_whole() {
        for run in reading.unread_word_runs() {
            rereads.extend(reader.read_run_strings(&run));
            for (index, word) in run.iter().enumerate() {
                let program = word.rsplit('/').next().unwrap_or(word);
                let arguments = run[index + 1..].iter().map(String::as_str);
                if let Some(refusal) = command_refusal(forms, denied_programs, program, &arguments)
                {
                    return Some(refusal);
                }
            }
        }
    }
    for command in reading.commands() {
        rereads.extend(reader.read_command_strings(command));
        if let Some(settings) = read_git_run_settings(reading, command) {
            rereads.extend(settings.shell_lines().map(|line| reader.read(line)));
        }
        let arguments = command.argument_words();
        if let Some(refusal) =
            command_refusal(forms, denied_programs, command.program(), &arguments)
        {
            return Some(refusal);
        }
    }
    None
}

fn command_refusal<W: WordText>(
    forms: &BackgroundWorkForms,
    denied_programs: &[(&str, &'static str)],
    program: impl WordText,
    arguments: &(impl Iterator<Item = W> + Clone),
) -> Option<&'static str> {
    if let Some((_, reason)) = denied_programs.iter().find(|(name, _)| program.is(name)) {
        return Some(*reason);
    }
    forms
        .providers
        .iter()
        .find_map(|provider| background_work_refusal(provider, program, arguments))
}

// The provider's refusal when `program` with `arguments` is its own program in a background-work
// form.
fn background_work_refusal<W: WordText>(
    provider: &ProviderBackgroundWork,
    program: impl WordText,
    arguments: &(impl Iterator<Item = W> + Clone),
) -> Option<&'static str> {
    let work = provider.work;
    if !provider.command_names.iter().any(|name| program.is(name)) {
        return None;
    }
    // A word that spells alternatives, a brace expansion's, may be any flag among them; a word
    // only the run decides is none.
    let is_background = names_background_subcommand(work, arguments.clone())
        || arguments.clone().any(|word| {
            word.spells_alternatives() || work.flags.iter().any(|flag| is_option(word, flag))
        });
    is_background.then_some(work.refusal)
}

// The subcommand is the first word that is no option. A word right after an option may be that
// option's value or the subcommand, so it counts when it names one and is skipped otherwise; any
// other word is the prompt, and no word after it is a subcommand.
fn names_background_subcommand<W: WordText>(
    work: &BackgroundWork,
    arguments: impl Iterator<Item = W>,
) -> bool {
    let mut may_be_option_value = false;
    for word in arguments {
        if word.is("--") {
            may_be_option_value = false;
        } else if word.starts_with("-") {
            may_be_option_value = !word.chars().any(|character| character == '=');
        } else if work
            .subcommands
            .iter()
            .any(|subcommand| word.is(subcommand))
        {
            return true;
        } else if may_be_option_value {
            may_be_option_value = false;
        } else {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use sidekicks_policy::shell_commands::ShellLineReader;

    use super::{BackgroundWorkForms, refuse_shell_command};
    use crate::driver::stand_in_providers::STAND_IN_PROVIDERS;

    #[test]
    fn background_work_is_distinguished_from_text_and_found_in_nested_commands() {
        let forms = BackgroundWorkForms::of_providers(STAND_IN_PROVIDERS);
        let mut reader = ShellLineReader::new(4096);
        for (line, is_refused) in [
            ("stand-in-a --model opus agents", true),
            ("sh -c 'env /bin/forbidden --run'", true),
            ("echo forbidden", false),
            ("stand-in-a --background=yes x", true),
            (r#"stand-in-a "list the agents""#, false),
            (r#"sh -c "bash -c 'stand-in-a agents'""#, true),
            ("env -S'-u HOME stand-in-a --bg x'", true),
            (r#"stand-in-a --bg x && echo "unterminated"#, true),
            ("sh <<E\nstand-in-a --bg x\nE", true),
            ("git -c alias.x='!stand-in-a --bg' x", true),
            ("xargs sh <<< 'stand-in-a --bg x'", false),
            ("xargs -a f sh <<< 'stand-in-a --bg x'", true),
        ] {
            let reading = reader.read(line);
            assert_eq!(
                refuse_shell_command(
                    &forms,
                    &[("forbidden", "not available")],
                    &mut reader,
                    &reading
                )
                .is_some(),
                is_refused,
                "{line}"
            );
        }
    }
}
