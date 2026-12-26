//! The one-time prefix cleanup Codex applies only to default.rules before
//! loading a home. A copy has a different name, so project the same exclusions
//! without marking or changing the original. Spaces preserve byte offsets.

use std::io;
use std::path::Path;

use sidekicks_provider::installation::UpdateSource;

pub(super) fn pending(root: &Path) -> io::Result<bool> {
    let marker = root.join(".sandbox_migration");
    // Codex checks the target, so a dangling link is not a completed migration.
    UpdateSource::require_native_path(&marker)?;
    Ok(!marker.try_exists()?)
}

/// Replace only migrated lines with spaces so all surviving calls retain
/// their original byte spans when evaluated for a revocation.
pub(crate) fn masked(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let body = body.strip_suffix('\r').unwrap_or(body);
        if let Some(pattern) = body
            .strip_prefix("prefix_rule(pattern=")
            .and_then(|value| value.strip_suffix(r#", decision="allow")"#))
            && let Ok(mut prefix) = serde_json::from_str::<Vec<String>>(pattern)
        {
            for word in &mut prefix {
                word.make_ascii_lowercase();
            }
            if banned(&prefix) {
                result.extend(std::iter::repeat_n(' ', body.len()));
                result.push_str(&line[body.len()..]);
                continue;
            }
        }
        result.push_str(line);
    }
    result
}

// Exact, case-insensitive command vectors in Codex's prefix migration. In
// particular a longer invocation starting with a shell is not a match.
fn banned(prefix: &[String]) -> bool {
    let (command, arg) = match prefix {
        [command] => (command.as_str(), None),
        [command, arg] => (command.as_str(), Some(arg.as_str())),
        _ => return false,
    };
    match command {
        "bash" | "sh" | "zsh" | "/bin/bash" | "/bin/sh" | "/bin/zsh" => {
            matches!(arg, None | Some("-c" | "-lc"))
        }
        "cmd" | "cmd.exe" => matches!(arg, None | Some("/c" | "/k")),
        "dash" | "fish" | "ksh" => matches!(arg, None | Some("-c")),
        "julia" | "lua" | "node" | "nodejs" | "perl" | "ruby" => matches!(arg, None | Some("-e")),
        "bun" => matches!(arg, None | Some("-e" | "run")),
        "deno" => matches!(arg, None | Some("eval")),
        "npm" | "pnpm" | "yarn" => arg == Some("run"),
        "php" => matches!(arg, None | Some("-r")),
        "powershell" | "powershell.exe" | "pwsh" => {
            matches!(
                arg,
                None | Some("-command" | "-encodedcommand" | "-file" | "-c")
            ) || (command == "pwsh" && matches!(arg, Some("-e" | "-ec" | "-f")))
        }
        "py" => matches!(arg, None | Some("-3")),
        "python" | "python3" => matches!(arg, None | Some("-" | "-c")),
        "rscript" | "env" | "git" | "osascript" | "pypy" | "pypy3" | "pythonw" | "pyw" | "rm"
        | "sudo" => arg.is_none(),
        _ => false,
    }
}
