//! Which shell lines start a provider's background work, read wherever a line runs it, the strings
//! its shells run included: work no agent of the session holds, that `Stop` and `Interrupt` never
//! reach and that the session's receipt never shows, refused at every level in every session. The
//! forms come from each registered provider's own background-work facts, which the daemon's start
//! gathers once, so nothing here names a provider.

use std::sync::Arc;

use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_policy::shell_commands::{
    ShellLineReader, ShellLineReading, ShellVisit, WordText, is_option,
};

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

    /// The first provider or agent restriction that applies to this command. A partial line
    /// can still name a forbidden program in its visible words.
    pub fn refusal(
        &self,
        visit: ShellVisit<'_>,
        denied_programs: &[(&str, &'static str)],
    ) -> Option<&'static str> {
        match visit {
            ShellVisit::IncompleteLine => None,
            ShellVisit::PossibleCommand { program, arguments } => command_refusal(
                self,
                denied_programs,
                program,
                &arguments.iter().map(String::as_str),
            ),
            ShellVisit::Command { command, .. } => command_refusal(
                self,
                denied_programs,
                command.program(),
                &command.argument_words(),
            ),
        }
    }
}

/// Check provider and agent restrictions throughout the line, including nested shell input
/// and commands from Git settings.
pub fn refuse_shell_command(
    forms: &BackgroundWorkForms,
    denied_programs: &[(&str, &'static str)],
    reader: &mut ShellLineReader,
    reading: &ShellLineReading,
) -> Option<&'static str> {
    reader.visit_commands(reading, |visit| forms.refusal(visit, denied_programs))
}

/// Each of `forms`' background-work forms written plainly, `<program> <subcommand or flag>`, once
/// each, for the provider's native deny rules. Drivers can also check shell commands through
/// [`refuse_shell_command`] where their command grammar matches the reader.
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
