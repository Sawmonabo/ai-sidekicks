//! The string shape Claude Code hands its shell prefix for a Bash tool call, which tells an agent's
//! command from the hooks, status line and tool-server starts it runs through the same prefix.

use std::sync::LazyLock;

use regex::Regex;

use crate::driver::ShellPrefixCommand;

/// The variable Claude Code reads its shell prefix's absolute path from.
const SHELL_PREFIX_VARIABLE: &str = "CLAUDE_CODE_SHELL_PREFIX";

/// The variable Claude Code sets, in a Bash command's environment, to the bash or zsh it wrote the
/// command's line for.
const LINE_SHELL_VARIABLE: &str = "SHELL";

/// A Bash tool call's line: any setup parts joined by ` && `, then `eval <command>`, the command
/// single-quoted with each of its own quotes written `'"'"'` or left bare when it is one plain
/// word, its input closed with `< /dev/null` unless it redirects its own, then
/// `pwd -P >| <file>`. The first `eval` at a part's start is the command's: a quoted command holds
/// no bare quote, so no later one can close its quotes.
static BASH_COMMAND_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?:^| && )eval (?:'((?:[^']|'"'"')*)'|([A-Za-z0-9_./:=@+,-]+))"#,
        r#"(?: < /dev/null)? && pwd -P >\| [^\n]+$"#,
    ))
    .expect("the pattern is valid")
});

/// What Claude Code's line rewrites in a command before it runs it: a redirect to `nul` becomes
/// one to `/dev/null`, unless the command holds a `<`, a `$` or a backquote.
static NUL_REDIRECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\d?&?>+[ \t]*)[Nn][Uu][Ll]([\s|&;)]|$)").expect("the pattern is valid")
});

/// Claude Code's contract with the command wrapper's link.
pub(super) const CLAUDE_SHELL_PREFIX_COMMAND: ShellPrefixCommand = ShellPrefixCommand {
    variable: SHELL_PREFIX_VARIABLE,
    shell_variable: LINE_SHELL_VARIABLE,
    read_agent_command: read_bash_command,
};

/// The command a Bash tool call's `line` runs, its quotes unescaped; `None` for any other line.
fn read_bash_command(line: &str) -> Option<String> {
    let captures = BASH_COMMAND_LINE.captures(line)?;
    if let Some(quoted) = captures.get(1) {
        return Some(quoted.as_str().replace(r#"'"'"'"#, "'"));
    }
    Some(captures.get(2)?.as_str().to_owned())
}

/// The text Claude Code's line runs for the Bash tool call `command`, which a wrapper names when it
/// starts and its row is paired by.
pub(super) fn bash_line_text(command: &str) -> String {
    if command.contains(['<', '$', '`']) {
        return command.to_owned();
    }
    NUL_REDIRECT
        .replace_all(command, "${1}/dev/null${2}")
        .into_owned()
}
