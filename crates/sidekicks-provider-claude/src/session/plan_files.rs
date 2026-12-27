//! The plan files Claude Code keeps for a conversation: `<slug>.md` and each helper's
//! `<slug>-agent-<agent id>.md`, beside it in that plan’s own directory.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use crate::session::settings_file::is_unreadable_path;

/// List each plan directory once. Only a listed entry whose name is one of
/// those plan names is answered, so a reported path never names any other file. A folder that is
/// missing or unreadable holds none; fails with any other read failure.
pub(crate) async fn find_claude_plan_files(
    plan_folders: &BTreeMap<PathBuf, BTreeSet<String>>,
) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for (folder, plan_slugs) in plan_folders {
        let mut entries = match tokio::fs::read_dir(folder).await {
            Ok(entries) => entries,
            Err(error) if is_unreadable_path(&error) => continue,
            Err(error) => return Err(error),
        };
        while let Some(entry) = entries.next_entry().await? {
            // Claude Code names its plan files in UTF-8, so a name that is not names none of them.
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if plan_slugs
                .iter()
                .any(|plan_slug| is_plan_file(file_name, plan_slug))
            {
                found.push(entry.path());
            }
        }
    }
    Ok(found)
}

// Whether `file_name` is the plan `<slug>.md` or a helper's `<slug>-agent-<agent id>.md`.
fn is_plan_file(file_name: &str, plan_slug: &str) -> bool {
    let Some(rest) = file_name.strip_prefix(plan_slug) else {
        return false;
    };
    // The prefix leaves a stem, so the extension is exactly the `.md` the name ends in.
    rest == ".md"
        || (rest.starts_with("-agent-")
            && Path::new(file_name)
                .extension()
                .is_some_and(|extension| extension == "md"))
}
