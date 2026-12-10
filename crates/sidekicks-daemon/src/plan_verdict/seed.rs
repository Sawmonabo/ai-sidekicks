//! The seed a plan's fresh session starts from: a fixed opening, the plan's Markdown, then the
//! pointer at the planning conversation's transcript file. A seed that crosses to another provider
//! first loses the writer's own words: each name the planning session knows, as its provider
//! reports it, becomes its description, or goes where it has none, and its attribution and
//! commit-trailer lines and every line naming one of its provider's permission identifiers go
//! whole. The pointer is added after that, so nothing rewrites it.

use std::collections::HashMap;
use std::path::Path;

mod writer_vocabulary;

/// The line every seed opens with, on every provider.
const SEED_OPENING: &str = "Implement the following plan:";

/// The pointer sentence up to the transcript file's absolute path.
const POINTER_BEFORE_PATH: &str = "If you need specific details from the planning conversation \
     (like exact code snippets, error messages, or content you generated), read its whole \
     transcript, one plain file at `";

/// The pointer sentence after the transcript file's absolute path.
const POINTER_AFTER_PATH: &str = "`, with your file tools.";

/// The words an attribution line starts with once its leading marks (an emoji, a bullet) are
/// passed.
const ATTRIBUTION_OPENING: &str = "generated with ";

/// One name the planning session knows, exactly as its provider reports it, with what it does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WriterName {
    /// The name as the provider reports it, with no mark added: `review`, `deploy`, `reviewer`,
    /// or a tool's delivered name from Claude Code's `mcpTools`, `mcp__github__create_issue`.
    pub(crate) name: String,
    /// What it does; `None` where its source publishes nothing, and the name is then dropped.
    pub(crate) description: Option<String>,
}

/// What a bare name names, which sets the words it is rewritten beside.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriterNameKind {
    /// A provider's command.
    Command,
    /// A skill.
    Skill,
    /// A tool server's prompt.
    Prompt,
    /// An agent the session offers.
    Agent,
}

/// A command, skill, prompt or agent name, bare as every provider reports one, with its kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WriterBareName {
    /// What it names.
    pub(crate) kind: WriterNameKind,
    /// The name and its description.
    pub(crate) name: WriterName,
}

/// What a seed crossing to another provider is cleaned of: every name the planning session knows
/// (its tool servers' tools, its commands, skills and prompts and its agents) and its provider's
/// permission identifiers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WriterVocabulary {
    /// The names matched whole wherever they stand, inside code too: the tools' delivered names,
    /// each replaced by its description or dropped.
    pub(crate) names: Vec<WriterName>,
    /// The bare names, matched ignoring ASCII case only as a whole inline code span or directly
    /// beside their kind word, each replaced by its description or dropped there.
    pub(crate) bare_names: Vec<WriterBareName>,
    /// The provider's own words for its permission machinery; a line naming one is dropped.
    pub(crate) permission_identifiers: Vec<String>,
}

/// The known names by their first character, each list longest first, so the longest name a
/// position starts with wins: the whole names by that character, the bare names by it in ASCII
/// lower case.
struct NameIndex<'a> {
    whole_names: HashMap<char, Vec<IndexedName<'a>>>,
    bare_names: HashMap<char, Vec<IndexedName<'a>>>,
}

/// A known name, the kind words a bare name is rewritten beside (none for a whole name) and what
/// replaces it: its description on one line, or nothing.
struct IndexedName<'a> {
    name: &'a str,
    kind_words: &'static [&'static str],
    replacement: Option<String>,
}

/// Composes a fresh session's seed: the opening, a blank line, the plan's Markdown, a blank line,
/// then the pointer naming `transcript_file`, an absolute path. `crossing` holds the writer's
/// vocabulary when the fresh session runs on another provider, and is `None` on the same one,
/// where the plan goes as written.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the plan verdict's hand-off composes the fresh session's opening message with it"
    )
)]
pub(crate) fn compose_seed(
    plan_markdown: &str,
    transcript_file: &Path,
    crossing: Option<&WriterVocabulary>,
) -> String {
    let plan = match crossing {
        Some(vocabulary) => rewrite_for_crossing(plan_markdown, vocabulary),
        None => plan_markdown.to_owned(),
    };
    format!(
        "{SEED_OPENING}\n\n{}\n\n{POINTER_BEFORE_PATH}{}{POINTER_AFTER_PATH}",
        plan.trim_end(),
        transcript_file.to_string_lossy()
    )
}

/// The plan with every attribution, commit-trailer and permission-identifier line dropped and every
/// known name rewritten where it is matched.
fn rewrite_for_crossing(plan_markdown: &str, vocabulary: &WriterVocabulary) -> String {
    let names = NameIndex::new(&vocabulary.names, &vocabulary.bare_names);
    let identifiers: Vec<String> = vocabulary
        .permission_identifiers
        .iter()
        .map(|identifier| identifier.trim().to_ascii_lowercase())
        .filter(|identifier| !identifier.is_empty())
        .collect();
    let mut rewritten = String::with_capacity(plan_markdown.len());
    for line in plan_markdown.split_inclusive('\n') {
        let is_dropped = is_attribution_or_trailer(line) || {
            let lowered = line.to_ascii_lowercase();
            identifiers
                .iter()
                .any(|identifier| names_identifier(&lowered, identifier))
        };
        if !is_dropped {
            names.rewrite_line(line, &mut rewritten);
        }
    }
    rewritten
}

/// Whether `line` credits a tool (`Generated with …`) or is a `…-by:` commit trailer
/// (`Co-Authored-By:`, `Signed-off-by:`, `Reviewed-by:`).
fn is_attribution_or_trailer(line: &str) -> bool {
    let text = line.trim();
    let words = text.trim_start_matches(|character: char| !character.is_alphanumeric());
    if words
        .get(..ATTRIBUTION_OPENING.len())
        .is_some_and(|opening| opening.eq_ignore_ascii_case(ATTRIBUTION_OPENING))
    {
        return true;
    }
    let Some((token, value)) = text.split_once(':') else {
        return false;
    };
    let mut token_words = token.split('-');
    let is_by_token = token.len() > "-by".len()
        && token
            .get(token.len() - "-by".len()..)
            .is_some_and(|ending| ending.eq_ignore_ascii_case("-by"))
        && token_words
            .all(|word| !word.is_empty() && word.chars().all(|c| c.is_ascii_alphabetic()));
    is_by_token && !value.trim().is_empty()
}

/// Whether `line` names `identifier`, both in ASCII lower case so the match ignores ASCII case,
/// matched whole: at each end of the identifier that is a letter, digit or `_`, the character
/// beside it is none of those, or the line's edge.
fn names_identifier(line: &str, identifier: &str) -> bool {
    let starts_with_word = identifier.chars().next().is_some_and(is_word_character);
    let ends_with_word = identifier
        .chars()
        .next_back()
        .is_some_and(is_word_character);
    line.match_indices(identifier).any(|(start, found)| {
        let is_open_before = !starts_with_word
            || !line[..start]
                .chars()
                .next_back()
                .is_some_and(is_word_character);
        let is_closed_after = !ends_with_word
            || !line[start + found.len()..]
                .chars()
                .next()
                .is_some_and(is_word_character);
        is_open_before && is_closed_after
    })
}

impl<'a> NameIndex<'a> {
    fn new(names: &'a [WriterName], bare_names: &'a [WriterBareName]) -> Self {
        let no_kind_words: &'static [&'static str] = &[];
        let whole = names.iter().map(move |name| (name, no_kind_words));
        let bare = bare_names
            .iter()
            .map(|bare| (&bare.name, kind_words(bare.kind)));
        Self {
            whole_names: index_names(whole, |character| character),
            bare_names: index_names(bare, |character| character.to_ascii_lowercase()),
        }
    }

    /// Appends `line` to `rewritten` with each known name it matches replaced by its description,
    /// or dropped with one space beside it.
    fn rewrite_line(&self, line: &str, rewritten: &mut String) {
        let mut copied_up_to = 0;
        for (index, character) in line.char_indices() {
            if index < copied_up_to {
                continue;
            }
            if line[..index]
                .chars()
                .next_back()
                .is_some_and(is_name_character)
            {
                continue;
            }
            let Some((start, end, replacement)) = self.match_at(line, index, character) else {
                continue;
            };
            if start < copied_up_to {
                continue;
            }
            rewritten.push_str(&line[copied_up_to..start]);
            copied_up_to = end;
            if let Some(description) = replacement {
                rewritten.push_str(description);
            } else if line[..start]
                .chars()
                .next_back()
                .is_none_or(char::is_whitespace)
                && line[copied_up_to..].starts_with(' ')
            {
                // Dropped between two spaces, or at the line's start before one, the space after
                // it goes too, so no double space is left.
                copied_up_to += 1;
            }
        }
        rewritten.push_str(&line[copied_up_to..]);
    }

    /// The span a known name starting at `index` replaces and what replaces it: a whole name
    /// wherever it stands; a bare name only as a whole inline code span, where its description
    /// keeps the backticks and with none the span goes, or directly beside its kind word.
    fn match_at(
        &self,
        line: &str,
        index: usize,
        character: char,
    ) -> Option<(usize, usize, Option<&str>)> {
        let rest = &line[index..];
        let whole = self.whole_names.get(&character).and_then(|candidates| {
            candidates.iter().find(|candidate| {
                rest.starts_with(candidate.name) && ends_a_name(&rest[candidate.name.len()..])
            })
        });
        if let Some(name) = whole {
            return Some((index, index + name.name.len(), name.replacement.as_deref()));
        }
        let candidates = self.bare_names.get(&character.to_ascii_lowercase())?;
        candidates.iter().find_map(|candidate| {
            let end = index + candidate.name.len();
            let is_name = rest
                .get(..candidate.name.len())
                .is_some_and(|text| text.eq_ignore_ascii_case(candidate.name))
                && ends_a_name(&line[end..]);
            if !is_name {
                return None;
            }
            let is_code_span = line[..index].ends_with('`') && line[end..].starts_with('`');
            if is_code_span {
                return Some(match candidate.replacement.as_deref() {
                    Some(description) => (index, end, Some(description)),
                    None => (index - 1, end + 1, None),
                });
            }
            stands_beside_kind_word(line, index, end, candidate.kind_words).then_some((
                index,
                end,
                candidate.replacement.as_deref(),
            ))
        })
    }
}

/// `names` with their kind words, each list keyed by `key` of its first character and sorted
/// longest first; a name listed twice with the same kind words keeps the description either gives.
fn index_names<'a>(
    names: impl Iterator<Item = (&'a WriterName, &'static [&'static str])>,
    key: fn(char) -> char,
) -> HashMap<char, Vec<IndexedName<'a>>> {
    let mut by_name: HashMap<(&'a str, &'static [&'static str]), Option<String>> = HashMap::new();
    for (name, kind_words) in names {
        let description = name
            .description
            .as_deref()
            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|text| !text.is_empty());
        let entry = by_name.entry((name.name.trim(), kind_words)).or_default();
        if entry.is_none() {
            *entry = description;
        }
    }
    let mut by_first_character: HashMap<char, Vec<IndexedName<'a>>> = HashMap::new();
    for ((name, kind_words), replacement) in by_name {
        if let Some(first) = name.chars().next() {
            by_first_character
                .entry(key(first))
                .or_default()
                .push(IndexedName {
                    name,
                    kind_words,
                    replacement,
                });
        }
    }
    for candidates in by_first_character.values_mut() {
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.name.len()));
    }
    by_first_character
}

/// The words a bare name of `kind` is rewritten directly beside.
fn kind_words(kind: WriterNameKind) -> &'static [&'static str] {
    match kind {
        // A driver may list a skill as a command row, telling the two apart nowhere.
        WriterNameKind::Command => &["command", "skill"],
        WriterNameKind::Skill => &["skill"],
        WriterNameKind::Prompt => &["prompt"],
        WriterNameKind::Agent => &["agent", "subagent"],
    }
}

/// Whether the name at `start..end` of `line` stands directly before or after one of
/// `kind_words`, a space or tab between, the word whole and its case ignored.
fn stands_beside_kind_word(line: &str, start: usize, end: usize, kind_words: &[&str]) -> bool {
    let before = &line[..start];
    let after = &line[end..];
    let word_before = before.trim_end_matches([' ', '\t']);
    let word_after = after.trim_start_matches([' ', '\t']);
    kind_words.iter().any(|word| {
        let is_before = word_before.len() < before.len()
            && word_before
                .len()
                .checked_sub(word.len())
                .is_some_and(|word_start| {
                    word_before
                        .get(word_start..)
                        .is_some_and(|found| found.eq_ignore_ascii_case(word))
                        && !word_before[..word_start]
                            .chars()
                            .next_back()
                            .is_some_and(is_word_character)
                });
        let is_after = word_after.len() < after.len()
            && word_after.get(..word.len()).is_some_and(|found| {
                found.eq_ignore_ascii_case(word)
                    && !word_after[word.len()..]
                        .chars()
                        .next()
                        .is_some_and(is_word_character)
            });
        is_before || is_after
    })
}

/// Whether `character` continues a name, a path or an address, so a name starts at no position
/// after it and a name followed by it ends at no token boundary.
fn is_name_character(character: char) -> bool {
    character.is_alphanumeric() || "_-/:@$\\".contains(character)
}

/// Whether `character` is a letter, a digit or `_`, the characters an identifier's edge is read
/// against.
fn is_word_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Whether `rest`, what follows a matched name, leaves it a whole token: a sentence's full stop or
/// a trailing colon ends a name, while a dot before more of a word (`@example.com`) or a colon
/// before more of a name does not.
fn ends_a_name(rest: &str) -> bool {
    let mut characters = rest.chars();
    match characters.next() {
        None => true,
        Some('.') => !characters.next().is_some_and(char::is_alphanumeric),
        Some(':') => !characters.next().is_some_and(is_name_character),
        Some(next) => !is_name_character(next),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{
        POINTER_BEFORE_PATH, SEED_OPENING, WriterBareName, WriterName, WriterNameKind,
        WriterVocabulary, compose_seed,
    };
    use crate::hand_over::PLANNING_TRANSCRIPT_FILE_NAME;

    fn known(name: &str, description: Option<&str>) -> WriterName {
        WriterName {
            name: name.to_owned(),
            description: description.map(str::to_owned),
        }
    }

    fn bare(kind: WriterNameKind, name: &str, description: Option<&str>) -> WriterBareName {
        WriterBareName {
            kind,
            name: known(name, description),
        }
    }

    // The names as the providers report them, with the identifiers a crossing seed drops by line.
    fn vocabulary() -> WriterVocabulary {
        WriterVocabulary {
            names: vec![known("mcp__tracker__create_issue", None)],
            bare_names: vec![
                bare(
                    WriterNameKind::Command,
                    "review",
                    Some("review the current diff"),
                ),
                // A skill Claude Code lists as a command row.
                bare(
                    WriterNameKind::Command,
                    "deploy",
                    Some("deploy the  staging\nbuild"),
                ),
                bare(WriterNameKind::Agent, "reviewer", Some("a reviewing agent")),
                bare(WriterNameKind::Command, "review", None),
            ],
            permission_identifiers: vec![
                "plan mode".to_owned(),
                "ExitPlanMode".to_owned(),
                "<proposed_plan>".to_owned(),
            ],
        }
    }

    #[test]
    fn a_crossing_seed_rewrites_only_the_plan() {
        let transcript = std::env::temp_dir()
            .join(" reviewer agent notes")
            .join(PLANNING_TRANSCRIPT_FILE_NAME);
        let plan = "Run the review command with the reviewer agent.\n\
                    Copy /usr/bin/env, mail @example.com, pay $5 and see a/review.\n\
                    Then call mcp__tracker__create_issue to file it.\n\
                    ```\nmcp__tracker__create_issue `deploy`\n```\n\
                    Plan mode is on.\n\
                    🛠 Generated with a planning assistant\n\
                    Signed-off-by: A Writer\n  Reviewed-by: Another\n";
        let unchanged = compose_seed(plan, &transcript, None);
        let rewritten = compose_seed(plan, &transcript, Some(&vocabulary()));
        let (opening, rest) = unchanged.split_once("\n\n").expect("the seed opens");
        let (unchanged_plan, pointer) = rest.rsplit_once("\n\n").expect("the pointer follows");
        assert_eq!(opening, "Implement the following plan:");
        assert_eq!(unchanged_plan, plan.trim_end());
        assert!(pointer.contains(&format!("`{}`", transcript.display())));

        let expected_plan = "Run the review the current diff command with the a reviewing agent \
                             agent.\n\
                             Copy /usr/bin/env, mail @example.com, pay $5 and see a/review.\n\
                             Then call to file it.\n\
                             ```\n`deploy the staging build`\n```";
        assert_eq!(
            rewritten,
            format!("{opening}\n\n{expected_plan}\n\n{pointer}")
        );
    }

    #[rstest]
    #[case::a_permission_identifier_ignoring_case("Plan mode is on.", "")]
    #[case::a_permission_identifier_whole("Call ExitPlanMode.", "")]
    #[case::no_identifier_inside_a_longer_word("Use ExitPlanModeTool.", "Use ExitPlanModeTool.")]
    #[case::a_later_whole_identifier("Use ExitPlanModeTool, then ExitPlanMode.", "")]
    #[case::an_identifier_with_no_word_edge("Wrap it in <proposed_plan>.", "")]
    #[case::a_delivered_tool_name("Call mcp__tracker__create_issue next.", "Call next.")]
    #[case::a_name_with_a_provider_mark("Run /review first.", "Run /review first.")]
    #[case::a_bare_name_in_a_code_span("Spawn `reviewer` here.", "Spawn `a reviewing agent` here.")]
    #[case::a_bare_name_before_its_kind_word(
        "Ask the reviewer agent.",
        "Ask the a reviewing agent agent."
    )]
    #[case::a_command_before_its_kind_word(
        "Run the review command.",
        "Run the review the current diff command."
    )]
    #[case::a_command_before_the_skill_word(
        "Run the deploy skill.",
        "Run the deploy the staging build skill."
    )]
    #[case::a_bare_name_in_prose("Ask the reviewer.", "Ask the reviewer.")]
    fn a_crossing_line(#[case] line: &str, #[case] expected: &str) {
        let transcript = std::env::temp_dir().join(PLANNING_TRANSCRIPT_FILE_NAME);
        let plan = format!("Keep this.\n{line}\n");
        let seed = compose_seed(&plan, &transcript, Some(&vocabulary()));
        let expected_plan = if expected.is_empty() {
            "Keep this.".to_owned()
        } else {
            format!("Keep this.\n{expected}")
        };
        assert!(
            seed.starts_with(&format!(
                "{SEED_OPENING}\n\n{expected_plan}\n\n{POINTER_BEFORE_PATH}"
            )),
            "{seed}"
        );
    }
}
