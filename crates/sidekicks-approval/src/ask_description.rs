//! What a provider's permission ask is about, as its card draws it and a rule on it names it: the
//! category, the target as free text, and the subject a standing rule names, derived here once so
//! the card's button, the answer's check and the provider's rule all read the same words.
//!
//! - A command's subject is its program as the text writes it and, where the word right after it
//!   reads as one, its first subcommand (`cargo test`, `./cargo test`, `xcrun git`); git's own
//!   options are read past to its subcommand, and a package-script runner names its script
//!   (`npm run build`). Only a line read whole, of one plain command whose program the text spells
//!   as a plain name of the closed alphabet that is no reserved word of bash or zsh, and before
//!   which the shell assigns nothing, has one, and only where the list of programs that run their
//!   words gives one: a rule over a line of several, over a program only the run decides
//!   (`$TOOL build`), over a shell, a program that hands a shell a line (`su`, `eval`), an
//!   interpreter (`python3`), `rm`, `find` with an action, `git` alone, a runner alone or with an
//!   option before its script word, over a command run through another (`sudo`, `env`, `xargs`),
//!   or over a git command whose options change what it runs or run a line of their own
//!   (`git -c …`, `git rebase -x …`), would answer commands the card never named.
//! - A force push or a branch delete, wherever the line runs it, is `destructiveGit` and takes no
//!   standing allow, and no rule in force answers it: it always reaches the card. So does an ask
//!   the provider's own safety check flagged.
//! - A change to one file names its path, as does a read; a change to several files names none.
//! - A search names the folder it searches, as a read of that folder, or where it names none its
//!   tool, every use of which the rule covers.
//! - A host names itself, a tool its name; input to a running command takes no rule.
//!
//! A command's line is read once per ask, on the ask's one reader, and that reading is handed to
//! each function here; the `-c` and `eval` strings they reread come from the reader's own keep.

use std::borrow::Cow;

use sidekicks_contracts::approval::{ApprovalCategory, ApprovalScope, RememberedScopeKind};
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::wire::text::{NonEmptyText, is_ecmascript_whitespace};
use sidekicks_policy::destructive_git::{
    git_value_letters, is_git_option_among, read_git_subcommand, runs_destructive_git,
};
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_policy::shell_commands::{
    SHELL_RESERVED_WORDS, ShellCommand, ShellLineReader, ShellLineReading, StandingRule, WordText,
};
use sidekicks_provider::port::permission_ask::{
    McpToolAsk, ProviderAskAction, ProviderPermissionAsk,
};
use sidekicks_std::text_cut::cut_to_code_points;
use tokio::task::JoinError;

use crate::request_create::ApprovalResourceDescriptor;

/// A provider ask as the approval service raises it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProviderAskDescription {
    /// What the ask is about.
    pub(crate) category: ApprovalCategory,
    /// The target as free text, else the tool's name, else the action's kind.
    pub(crate) scope: ApprovalScope,
    /// What the card draws.
    pub(crate) resource_descriptor: ApprovalResourceDescriptor,
}

/// Records the tool's own name for cards and matches, preserving the delivered name for the
/// provider's rule files and hooks. An unresolved call keeps its delivered spelling.
pub(crate) fn set_tool_target(ask: &mut ProviderPermissionAsk) {
    if let Some(tool) = &ask.mcp_tool
        && tool.binding.is_some()
        && let Some(name) = &tool.tool_name
        && let ProviderAskAction::Tool { tool_name } = &mut ask.action
    {
        *tool_name = name.as_str().to_owned();
    }
}

/// The server binding the provider identified for this tool call.
pub(crate) fn tool_binding(ask: &ProviderPermissionAsk) -> Option<&McpServerBindingRef> {
    ask.mcp_tool.as_ref()?.binding.as_ref()
}

/// Describes one ask the approval service raises for a person's answer, whatever the provider
/// sent: an ask whose action names no target, or names it with no text, stands on its tool's
/// name, and one whose tool is nameless too on its action's kind, so no ask the provider raised is
/// refused for how it is worded. `reading` is the reading `reader` made of a command action's
/// line, `None` for any other action; a command with none reads as a line not read.
pub(crate) fn describe_provider_ask(
    reader: &mut ShellLineReader,
    reading: Option<&ShellLineReading>,
    ask: &ProviderPermissionAsk,
) -> ProviderAskDescription {
    let action = &ask.action;
    let category = category_of(reader, reading, action);
    let derived_subject = derive_ask_rule_subject(reading, ask);
    let scope = bounded_wire_text(&target_text_of(action))
        .or_else(|| bounded_wire_text(&ask.tool_name))
        .unwrap_or_else(|| {
            let kind: &'static str = ToolCallActionKind::from(action).into();
            ApprovalScope::new(kind.to_owned()).expect("an action kind's wire word is a scope")
        });
    let subject = derived_subject.as_deref().and_then(bounded_wire_text);
    // A subject the wire bound had to change no longer says exactly what the rule would cover.
    let is_subject_exact =
        subject.as_ref().map(ApprovalScope::as_str) == derived_subject.as_deref();
    let standing_allow_offered =
        may_allow_stand_on(ask, category, derived_subject.as_deref()) && is_subject_exact;
    ProviderAskDescription {
        category,
        resource_descriptor: ApprovalResourceDescriptor {
            subject: subject.unwrap_or_else(|| scope.clone()),
            standing_allow_offered,
            project_scope_offered: standing_allow_offered
                && ask.rule_scopes.contains(&RememberedScopeKind::Project),
            editable: action.corrected_subject().is_some(),
            action: Some(action.clone()),
            // A tool named with no text is no tool name.
            tool_name: NonEmptyText::new(ask.tool_name.clone()),
            tool_server: tool_binding(ask).cloned(),
            // A prompt with no text is no prompt.
            prompt: ask.prompt.clone().and_then(NonEmptyText::new),
        },
        scope,
    }
}

/// Whether a standing allow may stand on `ask`, made on its card or answering it while in force:
/// the provider keeps a rule on it, neither the daemon nor the provider's own safety check flagged
/// it, and it has a subject to name. `reading` is as [`describe_provider_ask`] takes it.
pub(crate) fn may_allow_stand(
    reader: &mut ShellLineReader,
    reading: Option<&ShellLineReading>,
    ask: &ProviderPermissionAsk,
) -> bool {
    let category = category_of(reader, reading, &ask.action);
    let subject = derive_ask_rule_subject(reading, ask);
    may_allow_stand_on(ask, category, subject.as_deref())
}

/// The subject a standing rule on `ask` names, of the kind [`ProviderAskAction::rule_kind`] gives:
/// as [`derive_rule_subject`] derives it from the ask's action, and for a search that names no
/// folder the tool's own name, which every use of the tool matches. `reading` is as
/// [`describe_provider_ask`] takes it.
pub(crate) fn derive_ask_rule_subject(
    reading: Option<&ShellLineReading>,
    ask: &ProviderPermissionAsk,
) -> Option<String> {
    // A delivered name alone can refer to different servers, accounts or tools.
    if let Some(tool) = &ask.mcp_tool {
        tool.binding.as_ref()?;
        return Some(tool.tool_name.as_ref()?.as_str().to_owned());
    }
    if let ProviderAskAction::Search { path: None, .. } = ask.action {
        return Some(ask.tool_name.clone());
    }
    derive_rule_subject(reading, &ask.action)
}

/// The subject a standing rule on `action` names, of the kind [`ProviderAskAction::rule_kind`]
/// gives, or `None` for an action no rule may name by itself: input to a running command, a change
/// to several files, a search that names no folder, or a line that is not one plain command read
/// whole. A search's is the folder it names. `reading` is as [`describe_provider_ask`] takes it.
pub(crate) fn derive_rule_subject(
    reading: Option<&ShellLineReading>,
    action: &ProviderAskAction,
) -> Option<String> {
    match action {
        ProviderAskAction::Command { .. } => {
            let reading = reading.filter(|reading| reading.is_whole())?;
            let mut commands = reading.commands();
            match (commands.next(), commands.next()) {
                (Some(only), None) => command_subject_of(only),
                (None, _) | (Some(_), Some(_)) => None,
            }
        }
        ProviderAskAction::FileChange { paths } => match paths.as_slice() {
            [only] => Some(only.clone()),
            [] | [_, _, ..] => None,
        },
        ProviderAskAction::FileRead { path } => Some(path.clone()),
        ProviderAskAction::Search { path, .. } => path.clone(),
        ProviderAskAction::Network { host, .. } => Some(host.clone()),
        ProviderAskAction::Tool { tool_name } => Some(tool_name.clone()),
        ProviderAskAction::CommandInput { .. } => None,
    }
}

/// Reads `action`'s command line once, on its own reader under the daemon-wide `shell_lines`
/// bound, and answers what `work` makes of the reader and that reading, `None` for an action that
/// runs no command. Fails when `work` panics.
pub(crate) async fn read_command_line<T: Send + 'static>(
    shell_lines: &ShellLineReadingBound,
    action: &ProviderAskAction,
    work: impl FnOnce(&mut ShellLineReader, Option<&ShellLineReading>) -> T + Send + 'static,
) -> Result<T, JoinError> {
    let line = action.command_line().map(str::to_owned);
    shell_lines
        .read(line.as_ref().map_or(0, String::len), move |reader| {
            let reading = line.map(|line| reader.read(&line));
            work(reader, reading.as_deref())
        })
        .await
}

/// Whether a standing allow may stand on an action of `category` whose rule names `subject`,
/// whoever raised its card: never on destructive git, and never without a subject to name.
pub(crate) fn may_allow_stand_over(category: ApprovalCategory, subject: Option<&str>) -> bool {
    category != ApprovalCategory::DestructiveGit && subject.is_some()
}

/// What a card over `action` is about: a command whose line runs destructive git anywhere is
/// `destructiveGit`. `reading` is as [`describe_provider_ask`] takes it.
pub(crate) fn category_of(
    reader: &mut ShellLineReader,
    reading: Option<&ShellLineReading>,
    action: &ProviderAskAction,
) -> ApprovalCategory {
    match action {
        // What a line not read whole still shows of a destructive git command counts.
        ProviderAskAction::Command { .. } => {
            if reading.is_some_and(|reading| runs_destructive_git(reader, reading)) {
                ApprovalCategory::DestructiveGit
            } else {
                ApprovalCategory::ToolExecution
            }
        }
        ProviderAskAction::FileChange { .. } => ApprovalCategory::FileWrite,
        ProviderAskAction::Network { .. } => ApprovalCategory::NetworkAccess,
        ProviderAskAction::CommandInput { .. }
        | ProviderAskAction::FileRead { .. }
        | ProviderAskAction::Search { .. }
        | ProviderAskAction::Tool { .. } => ApprovalCategory::ToolExecution,
    }
}

/// `text` as the wire carries a scope or a subject: no NUL, cut to the bound on a whole character,
/// and `None` where nothing but white space is left.
pub(crate) fn bounded_wire_text(text: &str) -> Option<ApprovalScope> {
    let without_nul = text.replace('\0', "");
    let bounded = cut_to_code_points(&without_nul, FILE_PATH_MAX_LEN);
    if bounded.chars().all(is_ecmascript_whitespace) {
        return None;
    }
    Some(
        ApprovalScope::new(bounded.to_owned())
            .expect("text with no NUL, cut to the cap and not blank is a scope"),
    )
}

/// A provider safety prompt or an explicit tool decision requires a fresh check.
pub(crate) fn allows_replay(ask: &ProviderPermissionAsk) -> bool {
    !ask.is_provider_flagged
        && !ask.is_asked_by_rule
        && ask.mcp_tool.as_ref().is_none_or(McpToolAsk::can_remember)
}

fn may_allow_stand_on(
    ask: &ProviderPermissionAsk,
    category: ApprovalCategory,
    subject: Option<&str>,
) -> bool {
    !ask.rule_scopes.is_empty() && allows_replay(ask) && may_allow_stand_over(category, subject)
}

fn command_subject_of(command: ShellCommand<'_>) -> Option<String> {
    // A wrapper's name, even one that only describes the command, makes a rule on every program,
    // a program the text does not spell names none, and the shell's own assignments before the
    // program change what it runs.
    if command.wrapper_words().next().is_some()
        || command.is_program_undecided()
        || command.has_leading_assignments()
    {
        return None;
    }
    // The program as written, so a rule on `cargo test` never answers `./cargo test`. A quoted
    // reserved word is a command's name to the shell, but written unquoted into a rule it is
    // grammar that runs the words after it (`coproc git push --force`), so it takes no rule.
    let program = command.written_program();
    if !is_program_name_word(program) || SHELL_RESERVED_WORDS.iter().any(|&word| program.is(word)) {
        return None;
    }
    let mut arguments = command.argument_words();
    match command.standing_rule() {
        StandingRule::Withheld => None,
        StandingRule::Program => Some(match arguments.next() {
            Some(word) if is_subcommand_word(word) => format!("{program} {word}"),
            Some(_) | None => program.to_string(),
        }),
        StandingRule::GitSubcommand => {
            let git_reading = read_git_subcommand(&mut arguments);
            let subcommand = git_reading
                .subcommand
                .filter(|&subcommand| is_subcommand_word(subcommand))?;
            if git_reading.changes_what_runs || runs_a_line_of_its_own(subcommand, arguments) {
                return None;
            }
            Some(format!("{program} {subcommand}"))
        }
        StandingRule::RunnerScript { script_word_index } => {
            // The runner's words through its script word, and the script it names after them:
            // package names before the script word, which is never an option, then script names.
            let words: Vec<_> = arguments.take(script_word_index + 2).collect();
            let (package_words, script_words) = words.split_at(script_word_index);
            if script_words.len() < 2
                || !package_words.iter().all(|&word| is_package_name_word(word))
                || !script_words.iter().all(|&word| is_script_name_word(word))
            {
                return None;
            }
            let subject: Vec<String> = std::iter::once(program.to_string())
                .chain(words.iter().map(ToString::to_string))
                .collect();
            Some(subject.join(" "))
        }
    }
}

// The options of a git subcommand that run a line of their own, alone or with their value: its long
// options and its short letters. push's `--exec` and clone's `-u` name the program git runs at the
// other end, as `--receive-pack` and `--upload-pack` do.
const GIT_LINE_OPTIONS: &[(&str, &[&str], &[char])] = &[
    ("rebase", &["--exec"], &['x']),
    ("difftool", &["--extcmd"], &['x']),
    ("grep", &["--open-files-in-pager"], &['O']),
    ("push", &["--exec"], &[]),
    ("clone", &[], &['u']),
];

// The options of any git subcommand that name the program git runs at the other end.
const GIT_REMOTE_PROGRAM_OPTIONS: &[&str] = &["--upload-pack", "--receive-pack"];

// The subcommands whose word, later among their arguments, runs a line: `git bisect run` and
// `git submodule foreach`.
const GIT_LINE_SUBCOMMAND_WORDS: &[(&str, &str)] = &[("bisect", "run"), ("submodule", "foreach")];

// Whether git's `subcommand` with the words after it, `arguments`, runs a line of its own: an
// option that runs one or a remote program's option, read as git reads options (a long one by any
// prefix, a short one in a cluster up to the first letter that takes a value), `bisect run`,
// `submodule foreach` or a `filter-branch` filter.
fn runs_a_line_of_its_own<W: WordText>(
    subcommand: W,
    mut arguments: impl Iterator<Item = W>,
) -> bool {
    let value_letters = git_value_letters(subcommand);
    let options: Vec<(&[&str], &[char])> = GIT_LINE_OPTIONS
        .iter()
        .filter(|(name, ..)| subcommand.is(name))
        .map(|&(_, long_options, short_letters)| (long_options, short_letters))
        .chain([(GIT_REMOTE_PROGRAM_OPTIONS, &[][..])])
        .collect();
    let line_words: Vec<&str> = GIT_LINE_SUBCOMMAND_WORDS
        .iter()
        .filter(|(name, _)| subcommand.is(name))
        .map(|&(_, word)| word)
        .collect();
    let is_filter_branch = subcommand.is("filter-branch");
    arguments.any(|word| {
        line_words.iter().any(|line_word| word.is(line_word))
            || options.iter().any(|&(long_options, short_letters)| {
                is_git_option_among(word, long_options, short_letters, value_letters)
            })
            || (is_filter_branch && is_filter_option(word))
    })
}

// Whether `word` is a `filter-branch` filter, `--<kind>-filter`, alone or with its value; the
// script reads each by its whole name.
fn is_filter_option(word: impl WordText) -> bool {
    let text: String = word.chars().collect();
    let name = text.split_once('=').map_or(text.as_str(), |(name, _)| name);
    name.starts_with("--") && name.ends_with("-filter")
}

// A program word a subject may carry, its decoded text: letters, digits, `-`, `_`, `.`, `/`, `+`,
// `@`, `%`, `,` and `:`, with `=` or `~` first only. Every subject word is drawn from this one
// alphabet, none of whose characters the shell reads as syntax, so Claude Code's compare of the
// rule's raw text and Codex's split words read the same subject. `=` and `~` lead only, where the
// shell reads them as zsh's `=name` and a home folder and the guard reads the name past them;
// further in, `=` makes the word an assignment, where `~` after `=` or `:` expands.
fn is_program_name_word(word: impl WordText) -> bool {
    let mut characters = word.chars();
    characters
        .next()
        .is_some_and(|first| matches!(first, '=' | '~') || is_program_name_character(first))
        && characters.all(is_program_name_character)
}

fn is_program_name_character(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(
            character,
            '-' | '_' | '.' | '/' | '+' | '@' | '%' | ',' | ':'
        )
}

// A word that reads as a subcommand: a lower-case letter, then lower-case letters, digits and
// dashes, never a path or a file.
fn is_subcommand_word(word: impl WordText) -> bool {
    let mut characters = word.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase())
        && characters.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
}

// A word that reads as a package script's name or a runner's script word: a letter or a digit,
// then letters of either case, digits, `-`, `_`, `.` and `:`, never an option, a path or a
// shell's own character.
fn is_script_name_word(word: impl WordText) -> bool {
    let mut characters = word.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | ':')
        })
}

// A word a runner reads before its script word, as a package's name (`@app/web`): letters of either
// case, digits, `-`, `_`, `.`, `@` and `/`, never a first `-` (an option), a blank, a pattern, a
// quote or a shell's own character.
fn is_package_name_word(word: impl WordText) -> bool {
    let mut characters = word.chars().peekable();
    characters.peek().is_some_and(|&first| first != '-')
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '@' | '/')
        })
}

// The target the card names in a line: the command or input whole, the files one per line, a
// search's pattern and its folder on the next line, the address reached or the tool.
fn target_text_of(action: &ProviderAskAction) -> Cow<'_, str> {
    match action.targets().as_slice() {
        [only] => Cow::Borrowed(*only),
        targets => Cow::Owned(targets.join("\n")),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;

    use super::*;

    // Far past every line here, so the cases read the walk and never the cap.
    const LIMIT: usize = 4096;

    #[rstest]
    // A plain command names its program and subcommand; a line of several or one not read
    // whole names none.
    #[case::plain_push("git push origin main", Some("git push"))]
    #[case::other_program("cargo test", Some("cargo test"))]
    #[case::one_command_not_read_whole(r#"git push origin main "unterminated"#, None)]
    #[case::force_push("git push --force", None)]
    #[case::expanded_subcommand("X=push; git $X -f", None)]
    #[case::expanded_refspec(r#"git push origin "$BRANCH""#, Some("git push"))]
    #[case::undecided_operand_of_a_wrapper(r#"timeout "$T" cargo test"#, None)]
    #[case::powershell_encoded_command("pwsh -EncodedCommand ZwBpAHQA", None)]
    #[case::shell_string_of_a_parameter(r#"sh -c "$CMD""#, None)]
    #[case::pipe_into_a_shell("echo 'git push --force' | sh", None)]
    // An interpreter names no rule, under a versioned name too.
    #[case::awk_program(r#"awk 'BEGIN { system("git push --force") }'"#, None)]
    #[case::versioned_interpreter("python3.12 -c 'print(1)'", None)]
    #[case::find_exec_of_a_found_path(r"find . -exec git push {} \;", None)]
    // A git command whose options change what runs or run a line, or one after the shell's own
    // assignments, names no rule; `git` alone names none.
    #[case::git_alias_of_a_reading_subcommand("git -c alias.l=log l --force", None)]
    #[case::git_editor_for_a_shell_string(
        "GIT_EDITOR='git push --force' sh -c 'git commit --allow-empty'",
        None
    )]
    #[case::rebase_exec("git rebase -x 'git push --force' HEAD~1", None)]
    #[case::upload_pack_program("git ls-remote --upload-pack='git push --force;' .", None)]
    #[case::manual_pager("man -P 'git push --force' ls", Some("man"))]
    #[case::runner_alone("npm run", None)]
    // Only a first argument that reads as a subcommand becomes part of the subject.
    #[case::provider_expanded_prompt(r#"stand-in-a -p "$PROMPT""#, Some("stand-in-a"))]
    #[case::provider_prompt_naming_a_subcommand(
        r#"stand-in-a "list the agents""#,
        Some("stand-in-a")
    )]
    #[case::provider_subcommand_after_the_prompt(
        r#"stand-in-a "explain" agents"#,
        Some("stand-in-a explain")
    )]
    #[case::provider_rebase_exec("git rebase --exec 'stand-in-a --bg x' HEAD~1", None)]
    #[case::clone_upload_pack_letter("git clone -u 'touch x; git-upload-pack' file:///r d", None)]
    #[case::push_receive_pack_by_prefix(
        "git push --receive-p='touch x; git-receive-pack' origin",
        None
    )]
    #[case::grep_pager_by_prefix("git grep --open-files=true -e a", None)]
    #[case::push_set_upstream("git push -u origin main", Some("git push"))]
    // A program named by a path keeps its folder in the subject. Killed by the subject read off
    // the program's name without its folder.
    #[case::program_named_by_a_path("./cargo test", Some("./cargo test"))]
    #[case::git_named_by_a_path("./git status", Some("./git status"))]
    // A runner's script word is `run` or one of npm's aliases of it, and an option before it
    // withholds the subject. Killed by the aliases dropped, by the subject spelling `run` for an
    // alias, and by a word before the script word read as a package's name though it begins
    // with `-`.
    #[case::npm_script_alias("npm run-script deploy", Some("npm run-script deploy"))]
    #[case::runner_option_before_its_script("npm --prefix x run build", None)]
    #[case::runner_subcommand_before_the_word_run("npm install run", Some("npm install"))]
    // A short option that takes a value ends its cluster: rebase's `-X` value holds no `-x`, and
    // grep's `-O` both runs a pager and takes its value. Killed by letters compared without their
    // case, and by a cluster stopped before its value letter is read.
    #[case::rebase_strategy_option_value("git rebase -Xours HEAD~1", Some("git rebase"))]
    // A script's name may hold either case, digits, `-`, `_`, `.` and `:`. Killed by the script
    // read as a lower-case subcommand word.
    #[case::script_name_with_a_colon("npm run test:unit", Some("npm run test:unit"))]
    // A runner's subject runs through its script when the words before the script word read as
    // package names, a scoped one among them; an option or a word holding a blank before it
    // withholds one, and a runner subcommand that names a program keeps two words. Killed by the
    // subject cut at the runner's first word, by the option `-A` read as a package's name, by a
    // package's name held to a script's characters, by a word holding a blank read as a
    // package's name, and by `exec` read as a script word.
    #[case::workspaces_foreach_script(
        "yarn workspaces foreach run build",
        Some("yarn workspaces foreach run build")
    )]
    #[case::scoped_workspace_script(
        "yarn workspace @app/web run build",
        Some("yarn workspace @app/web run build")
    )]
    #[case::workspace_name_holding_a_blank("yarn workspace 'a b' run build", None)]
    // The script word is the last one with a word after it. Killed by the first script word
    // taken, and by the last script word taken though no word follows it.
    #[case::workspace_named_like_the_script_word(
        "yarn workspace run run build",
        Some("yarn workspace run run build")
    )]
    // Past its script word a runner reads no option of its own. Killed by the walk read past the
    // runner's `--`.
    #[case::script_word_past_the_runners_end_of_options(
        "pnpm run test -- run src/",
        Some("pnpm run test")
    )]
    // zsh's `=name` keeps its `=` in the subject, the program as written. Killed by the subject
    // read off the program's name.
    #[case::zsh_path_of_a_program("=cargo test", Some("=cargo test"))]
    // An ANSI-C string is the text the shells decode it to. Killed by the program word written as
    // its source text.
    #[case::ansi_c_program("$'git' status", Some("git status"))]
    #[case::program_holding_a_backslash(r"'g\it' push origin", None)]
    #[case::program_holding_a_dollar("'$G' push origin", None)]
    // The same word can be a command when quoted and shell syntax when written into a rule.
    #[case::quoted_coproc("'coproc' git push origin", None)]
    // A program under the home folder keeps its `~` first. Killed by `~` refused as the program
    // word's first character.
    #[case::program_under_the_home_folder("~/bin/cargo test", Some("~/bin/cargo test"))]
    // A name off the list that folds to a listed one runs that program on a file system that
    // ignores case or on Windows, so it takes no standing rule. Killed by the fold left to the
    // guard alone.
    #[case::git_name_folded_by_the_os("GIT.EXE push origin main", None)]
    #[case::shell_in_capitals("SH -c 'ls'", None)]
    // A versioned name whose stem is a listed name only once folded reaches that entry too. Killed
    // by a versioned stem looked up unfolded on the folded path.
    #[case::versioned_listed_interpreter_in_lower_case("rscript4.3 x.R", None)]
    #[case::quoted_path_holding_a_space(r#""/usr/bin/git push" origin main"#, None)]
    #[case::ansi_c_program_holding_a_tab(r"$'git\tpush' origin main", None)]
    #[case::empty_program("'' push", None)]
    // bun can offer a rule for a package script through a versioned name, but refuses other code.
    #[case::bun_file("bun file.ts", None)]
    #[case::versioned_bun_script("bun1.2 run build", Some("bun1.2 run build"))]
    fn a_command_offers_its_standing_allow(#[case] line: &str, #[case] offered: Option<&str>) {
        let action = ProviderAskAction::Command {
            command: line.to_owned(),
        };
        let ask = ProviderPermissionAsk {
            session_id: SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id"),
            run_id: RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id"),
            request_id: "ask".to_owned(),
            tool_name: "Bash".to_owned(),
            input: json!({}),
            action,
            rule_scopes: vec![RememberedScopeKind::Session],
            is_provider_flagged: false,
            is_asked_by_rule: false,
            tool_call_id: None,
            prompt: None,
            mcp_tool: None,
            correction_of: None,
        };
        let mut reader = ShellLineReader::new(LIMIT);
        let reading = reader.read(line);

        let descriptor =
            describe_provider_ask(&mut reader, Some(&reading), &ask).resource_descriptor;
        assert_eq!(
            descriptor
                .standing_allow_offered
                .then_some(descriptor.subject.as_str()),
            offered
        );
    }
}
