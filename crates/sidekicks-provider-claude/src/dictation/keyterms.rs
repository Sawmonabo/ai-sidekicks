//! Speech recognition hints, measured before the header's ASCII cleanup.

use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use std::collections::HashSet;

const HINTS: [&str; 18] = [
    "VS Code",
    "IDE",
    "webview",
    "IntelliSense",
    "MCP",
    "symlink",
    "grep",
    "regex",
    "localhost",
    "codebase",
    "TypeScript",
    "JSON",
    "OAuth",
    "webhook",
    "gRPC",
    "dotfiles",
    "subagent",
    "worktree",
];

pub(super) fn hints(folder: Option<&str>, branch: Option<&str>) -> String {
    let mut terms = HINTS.to_vec();
    let keep = |term: &&str, limit| (3..=limit).contains(&term.encode_utf16().count());
    terms.extend(
        folder
            .map(|name| name.trim_matches(is_ecmascript_whitespace))
            .filter(|name| keep(name, 50)),
    );
    let mut separated = String::new();
    let mut lower = false;
    for character in branch.unwrap_or_default().chars() {
        if lower && character.is_ascii_uppercase() {
            separated.push(' ');
        }
        lower = character.is_ascii_lowercase();
        separated.push(character);
    }
    terms.extend(
        separated
            .split(|character| {
                matches!(character, '-' | '_' | '.' | '/') || is_ecmascript_whitespace(character)
            })
            .filter(|word| keep(word, 20)),
    );
    let mut seen = HashSet::new();
    let mut result = String::new();
    for raw in terms {
        let clean = raw
            .replace(',', " ")
            .chars()
            .filter(|character| matches!(*character, ' '..='~'))
            .collect::<String>();
        let term = clean.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
        if term.is_empty() || !seen.insert(term.clone()) {
            continue;
        }
        if result.len() + usize::from(!result.is_empty()) + term.len() > 1024 {
            break;
        }
        if !result.is_empty() {
            result.push(',');
        }
        result.push_str(&term);
    }
    result
}
