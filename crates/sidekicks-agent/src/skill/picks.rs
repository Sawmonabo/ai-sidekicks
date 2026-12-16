//! The target session's pack is authoritative. A pick selects a complete listed identity,
//! never an arbitrary path or a command that happens to share its name.

use sidekicks_contracts::run::queue::{MessageText, QueuedSkillPick};
use sidekicks_provider::driver::session_pack::{SkillGrant, SkillPack};

/// Matches the selected folders and writes only their command tokens in the target's form.
/// Returns the first unavailable pick for the queue's typed refusal.
pub fn apply_picks<'pick>(
    pack: &SkillPack,
    picks: &'pick [QueuedSkillPick],
    text: &mut MessageText,
) -> Result<(), &'pick QueuedSkillPick> {
    let mut resolved = Vec::with_capacity(picks.len());
    for pick in picks {
        resolved.push(
            pack.grants
                .iter()
                .find(|grant| &grant.source == pick)
                .ok_or(pick)?,
        );
    }
    let words = text.as_str();
    let mut output = String::new();
    let mut written = 0;
    for (start, character) in words.char_indices() {
        if start < written
            || !character.is_ascii_punctuation()
            || words[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '/' | '\\'))
        {
            continue;
        }
        if let Some((form, grant)) = matching_form(&words[start..], &resolved) {
            output.push_str(&words[written..start]);
            output.push_str(&grant.command);
            written = start + form.len();
        }
    }
    if written > 0 {
        output.push_str(&words[written..]);
        *text = MessageText::new(output).expect("the message and skill forms have no NUL");
    }
    Ok(())
}

fn matching_form<'grant>(
    words: &str,
    grants: &[&'grant SkillGrant],
) -> Option<(&'grant str, &'grant SkillGrant)> {
    grants
        .iter()
        .flat_map(|&grant| {
            grant.alternatives.iter().filter_map(move |command| {
                let rest = words.strip_prefix(command.as_str())?;
                if rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | ':' | '/'))
                {
                    return None;
                }
                Some((command.as_str(), grant))
            })
        })
        .max_by_key(|(form, _)| form.len())
}
