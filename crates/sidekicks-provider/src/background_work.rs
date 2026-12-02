//! Which shell lines start a provider's background work, read wherever a line runs it, the strings
//! its shells run included: work no agent of the session holds, that `Stop` and `Interrupt` never
//! reach and that the session's receipt never shows, refused at every level in every session. The
//! forms come from each registered provider's own background-work facts, which the daemon's start
//! gathers once, so nothing here names a provider.

use std::sync::Arc;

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
struct ProviderBackgroundWork {
    command_names: Vec<&'static str>,
    work: &'static BackgroundWork,
}

impl BackgroundWorkForms {
    /// The background work of each of `descriptors` that has any, in their order.
    pub fn of_providers(descriptors: &[&'static ProviderDescriptor]) -> Self {
        Self {
            providers: descriptors
                .iter()
                .filter_map(|descriptor| {
                    Some(ProviderBackgroundWork {
                        command_names: descriptor.command_names().collect(),
                        work: descriptor.background_work.as_ref()?,
                    })
                })
                .collect(),
        }
    }
}

/// The reason the agent reads when the line `reading` holds starts background work of one of
/// `forms`' providers, or `None` when it starts none. The lines its listed programs hand a shell,
/// the here-document or here-string a shell reads as its input on its own statement and the lines
/// its git settings hand a shell are reread on `reader` and judged as the line is; a shell fed by
/// a pipe or a file is not read; a line not read whole is also judged by the words it shows.
pub fn refuse_background_work(
    forms: &BackgroundWorkForms,
    reader: &mut ShellLineReader,
    reading: &ShellLineReading,
) -> Option<&'static str> {
    // The strings still to judge, so a nesting depth costs a list entry and never a stack frame.
    let mut rereads: Vec<Arc<ShellLineReading>> = Vec::new();
    if let Some(refusal) = refusal_in(forms, reader, reading, &mut rereads) {
        return Some(refusal);
    }
    while let Some(reread) = rereads.pop() {
        if let Some(refusal) = refusal_in(forms, reader, &reread, &mut rereads) {
            return Some(refusal);
        }
    }
    None
}

/// Each of `forms`' background-work forms written plainly, `<program> <subcommand or flag>`, once
/// each, for a provider's own deny rules at the levels that never ask; every other spelling is
/// read by [`refuse_background_work`] in the provider's pre-tool hook.
pub(crate) fn plain_background_work_forms(forms: &BackgroundWorkForms) -> Vec<String> {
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
                if let Some(refusal) = forms
                    .providers
                    .iter()
                    .find_map(|provider| background_work_refusal(provider, program, &arguments))
                {
                    return Some(refusal);
                }
            }
        }
    }
    for command in reading.commands() {
        rereads.extend(reader.read_command_strings(command));
        let settings = read_git_run_settings(reading, command);
        rereads.extend(settings.shell_lines().map(|line| reader.read(line)));
        let arguments = command.argument_words();
        if let Some(refusal) = forms
            .providers
            .iter()
            .find_map(|provider| background_work_refusal(provider, command.program(), &arguments))
        {
            return Some(refusal);
        }
    }
    None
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
    use rstest::rstest;
    use sidekicks_policy::shell_commands::ShellLineReader;

    use super::{BackgroundWorkForms, refuse_background_work};
    use crate::driver::PROVIDERS;

    // Far past every line here, so the cases read the walk and never the cap.
    const LIMIT: usize = 4096;

    #[rstest]
    #[case::subcommand("claude --model opus agents", true)]
    #[case::flag_with_value("claude --background=yes x", true)]
    #[case::literal_prompt(r#"claude "list the agents""#, false)]
    #[case::session_listing("claude attach 7c5dcf5d", false)]
    #[case::nested_shell(r#"sh -c "bash -c 'claude agents'""#, true)]
    #[case::split_wrapper("env -S'-u HOME claude --bg x'", true)]
    #[case::unread_line(r#"claude --bg x && echo "unterminated"#, true)]
    #[case::here_document("sh <<E\nclaude --bg x\nE", true)]
    #[case::git_alias("git -c alias.x='!claude --bg' x", true)]
    #[case::xargs_input("xargs sh <<< 'claude --bg x'", false)]
    #[case::xargs_input_file("xargs -a f sh <<< 'claude --bg x'", true)]
    fn a_line_starts_background_work(#[case] line: &str, #[case] is_refused: bool) {
        let mut reader = ShellLineReader::new(LIMIT);
        let reading = reader.read(line);

        assert_eq!(
            refuse_background_work(
                &BackgroundWorkForms::of_providers(PROVIDERS),
                &mut reader,
                &reading
            )
            .is_some(),
            is_refused
        );
    }
}
