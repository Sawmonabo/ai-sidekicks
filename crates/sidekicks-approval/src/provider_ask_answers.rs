//! The file exception for one agent's own Markdown notes. The provider's native
//! memory and the person's explicit decisions stay with their own permission gates.

use std::io;
use std::path::Path;

use sidekicks_platforms::PathRules;
use sidekicks_provider::port::permission_ask::{AgentNoteGrant, ProviderAskAction};
use sidekicks_workspace::folder::canonical_path::live_folder_key;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::trust_envelope::is_contained_at;
use sidekicks_workspace::wsl::{EntryKind, distribution_place, live_entry_kind};

/// Only an active grant for every named file can answer automatically.
/// Explicit asks still require a decision. Failure to inspect a path fails the check.
pub(crate) async fn allows_agent_note(
    git: &GitRunner,
    grant: &AgentNoteGrant,
    action: &ProviderAskAction,
    is_asked_by_rule: bool,
) -> io::Result<bool> {
    let paths: &[String] = match action {
        ProviderAskAction::FileChange { paths } => paths,
        ProviderAskAction::FileRead { path } => std::slice::from_ref(path),
        ProviderAskAction::Command { .. }
        | ProviderAskAction::CommandInput { .. }
        | ProviderAskAction::Search { .. }
        | ProviderAskAction::Network { .. }
        | ProviderAskAction::Tool { .. } => return Ok(false),
    };
    if paths.is_empty() || is_asked_by_rule || !(grant.current)() {
        return Ok(false);
    }
    for path in paths {
        if !is_agent_note(git, grant, Path::new(path)).await? {
            return Ok(false);
        }
    }
    Ok((grant.current)())
}

async fn is_agent_note(git: &GitRunner, grant: &AgentNoteGrant, path: &Path) -> io::Result<bool> {
    let place = grant.place.as_ref();
    let guest = distribution_place(place).is_some();
    let rules = if guest {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    };
    let text = path.to_string_lossy();
    if !rules.is_absolute(&text)
        || (guest && text.contains('\\'))
        || text
            .split(|character| rules.is_separator(character))
            .any(|part| part == "." || part == "..")
        || path.extension().is_none_or(|extension| extension != "md")
    {
        return Ok(false);
    }
    let folder = grant.folder.as_path();
    let Some(root) = folder.parent() else {
        return Ok(false);
    };
    let owner = if is_contained_at(place, path, folder) {
        folder
    } else {
        let Some(alias) = grant.alias.as_deref().filter(|alias| {
            alias.file_name() == folder.file_name() && is_contained_at(place, path, alias)
        }) else {
            return Ok(false);
        };
        // Only the account-home link may point elsewhere. Resolve it on the
        // owning disk each time, including before creating a new note.
        let Some(link) = alias.parent() else {
            return Ok(false);
        };
        let Some(target) = live_folder_key(git, place, root).await? else {
            return Ok(false);
        };
        if live_folder_key(git, place, link).await?.as_ref() != Some(&target) {
            return Ok(false);
        }
        alias
    };
    // Inspect the directory chain before the file. A missing parent permits a
    // new note, but even a dangling link must stop the automatic answer.
    let depth = path
        .components()
        .count()
        .saturating_sub(owner.components().count());
    if depth == 0 || live_entry_kind(git, place, root).await? != Some(EntryKind::Folder) {
        return Ok(false);
    }
    let entries: Vec<_> = path.ancestors().take(depth + 1).collect();
    for entry in entries.into_iter().rev() {
        let expected = if entry == path {
            EntryKind::File
        } else {
            EntryKind::Folder
        };
        match live_entry_kind(git, place, entry).await? {
            None => return Ok(true),
            Some(kind) if kind != expected => return Ok(false),
            Some(_) => {}
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use sidekicks_platforms::make_folder_link;
    use sidekicks_provider::port::permission_ask::{AgentNoteGrant, ProviderAskAction};
    use sidekicks_workspace::git::process::test_git_runner;

    use super::allows_agent_note;

    fn change(paths: &[&Path]) -> ProviderAskAction {
        ProviderAskAction::FileChange {
            paths: paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        }
    }

    #[tokio::test]
    async fn only_a_change_to_agent_notes_is_allowed() {
        let root = tempfile::tempdir().expect("a scratch folder");
        let root = root.path();
        fs::create_dir_all(root.join("memory/agent")).expect("the memory folder");
        fs::create_dir_all(root.join("config")).expect("the config home");
        fs::create_dir_all(root.join("outside")).expect("a folder outside");
        make_folder_link(&root.join("memory"), &root.join("config/agent-memory"))
            .expect("the home's link is made");
        make_folder_link(&root.join("outside"), &root.join("memory/agent/escape"))
            .expect("the link out is made");
        let git = test_git_runner();
        let memory = AgentNoteGrant {
            folder: root.join("memory/agent"),
            alias: Some(root.join("config/agent-memory/agent")),
            place: None,
            current: Arc::new(|| true),
        };
        let linked_note = root.join("config/agent-memory/agent/notes.md");
        let answer = allows_agent_note(&git, &memory, &change(&[&linked_note]), false)
            .await
            .expect("the linked note resolves");
        assert!(answer);
        // The person's own ask rule on the note gets its card, as the provider's allowance yields.
        let answer = allows_agent_note(&git, &memory, &change(&[&linked_note]), true)
            .await
            .expect("the linked note resolves");
        assert!(!answer);

        let outside = root.join("outside/notes.md");
        let answer = allows_agent_note(&git, &memory, &change(&[&outside]), false)
            .await
            .expect("the outside note resolves");
        assert!(!answer);

        for relative_path in [
            "memory/agent/../agent/notes.md",
            "memory/agent/escape/notes.md",
            "memory/agent/script.sh",
        ] {
            let other = root.join(relative_path);
            let answer = allows_agent_note(&git, &memory, &change(&[&linked_note, &other]), false)
                .await
                .expect("the paths resolve");
            assert!(!answer, "{relative_path}");
        }
    }
}
