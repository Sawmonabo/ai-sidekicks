//! Git operations whose options or operands can discard work. The same walk judges a complete
//! command and a prefix that a provider could extend with more arguments.

use super::{WordText, git_value_letters, is_git_option_among};

// Only options that can take the following word as a value matter here. For an optional
// argument Git requires the value in the option word itself.
const OPERATIONS: &[(&str, &[&str])] = &[
    (
        "push",
        &["--push-option", "--repo", "--receive-pack", "--exec"],
    ),
    ("branch", &["--set-upstream-to", "--sort", "--format"]),
    (
        "reset",
        &["--pathspec-from-file", "--unified", "--inter-hunk-context"],
    ),
    (
        "checkout",
        &[
            "--conflict",
            "--orphan",
            "--pathspec-from-file",
            "--unified",
            "--inter-hunk-context",
        ],
    ),
    (
        "switch",
        &["--create", "--force-create", "--conflict", "--orphan"],
    ),
    (
        "restore",
        &[
            "--source",
            "--conflict",
            "--pathspec-from-file",
            "--unified",
            "--inter-hunk-context",
        ],
    ),
    ("clean", &["--exclude"]),
    ("stash", &[]),
    ("worktree", &[]),
    ("reflog", &[]),
    ("gc", &["--expire-to", "--max-cruft-size"]),
    ("prune", &["--expire"]),
    ("update-ref", &[]),
];

/// Whether this command discards work, or could do so with more words after a rule prefix.
pub(super) fn can_discard_work<W: WordText>(
    subcommand: W,
    mut words: impl Iterator<Item = W>,
    is_prefix: bool,
) -> bool {
    let Some(&(name, value_options)) = OPERATIONS.iter().find(|(name, _)| subcommand.is(name))
    else {
        return false;
    };
    // A later argument of a different operation (e.g. `stash push -m drop`) is just data.
    if matches!(name, "stash" | "worktree" | "reflog") {
        let Some(operation) = words.next() else {
            return is_prefix;
        };
        if operation.spells_alternatives() {
            return true;
        }
        if name == "stash" {
            return operation.is("drop") || operation.is("clear");
        }
        if name == "worktree" && !operation.is("remove")
            || name == "reflog" && !operation.is("expire") && !operation.is("delete")
        {
            return false;
        }
    }

    let value_letters = git_value_letters(subcommand);
    let mut options_ended = false;
    let mut dry_run = false;
    let mut destructive = matches!(name, "prune" | "reflog");
    let mut force = false;
    let mut delete = false;
    let mut staged = false;
    let mut worktree = false;
    let mut has_path = false;
    while let Some(word) = words.next() {
        if word.spells_alternatives() {
            return true;
        }
        if !options_ended && (word.is("--") || word.is("--end-of-options")) {
            options_ended = true;
            continue;
        }
        if options_ended || !word.starts_with("-") || word.is("-") {
            has_path = true;
            if name == "checkout" && options_ended {
                return true;
            }
            // A bare colon pushes matching branches. A colon followed by a name deletes it.
            if name == "push" && (word.starts_with("+") || word.starts_with(":") && !word.is(":")) {
                destructive = true;
            }
            continue;
        }
        let has = |options: &[&str], letters: &[char]| {
            is_git_option_among(word, options, letters, value_letters)
        };
        if matches!(name, "push" | "clean" | "reflog" | "prune") {
            if has(&["--dry-run"], &['n']) && !(name == "push" && word.is("--d")) {
                dry_run = true;
            } else if has(&["--no-dry-run"], &[]) {
                dry_run = false;
            }
        }
        match name {
            "push" => {
                destructive |= has(
                    &[
                        "--force",
                        "--force-with-lease",
                        "--force-if-includes",
                        "--delete",
                        "--mirror",
                        "--prune",
                    ],
                    &['f', 'd'],
                );
            }
            "branch" => {
                destructive |= has(&[], &['D']);
                delete |= has(&["--delete"], &['d']);
                force |= has(&["--force"], &['f']);
            }
            "reset" => destructive |= has(&["--hard"], &[]),
            "switch" | "checkout" => {
                destructive |= has(&["--force", "--discard-changes"], &['f'])
                    || name == "checkout" && has(&["--pathspec-from-file"], &[]);
            }
            "restore" => {
                if has(&["--staged"], &['S']) && !word.is("--s") {
                    staged = true;
                } else if has(&["--no-staged"], &[]) {
                    staged = false;
                }
                worktree |= has(&["--worktree"], &['W']);
                has_path |= has(&["--pathspec-from-file", "--patch"], &['p']);
            }
            "clean" | "worktree" => destructive |= has(&["--force"], &['f']),
            "gc" => {
                if has(&["--prune"], &[]) {
                    destructive = word.chars().skip_while(|&c| c != '=').eq("=now".chars());
                } else if has(&["--no-prune"], &[]) {
                    destructive = false;
                }
            }
            "update-ref" => destructive |= has(&[], &['d']),
            _ => {}
        }
        if takes_next_word(word, value_options, value_letters)
            && words.next().is_some_and(WordText::spells_alternatives)
        {
            return true;
        }
    }
    if is_prefix && (!options_ended || matches!(name, "checkout" | "push")) {
        return true;
    }
    !dry_run
        && (destructive
            || force && delete
            || name == "restore" && (worktree || !staged) && (has_path || is_prefix))
}

fn takes_next_word(word: impl WordText, options: &[&str], letters: &[char]) -> bool {
    if word.starts_with("--") {
        return is_git_option_among(word, options, &[], &[])
            && !word.chars().any(|character| character == '=');
    }
    let mut cluster = word.chars().skip(1);
    cluster.any(|letter| letters.contains(&letter)) && cluster.next().is_none()
}
