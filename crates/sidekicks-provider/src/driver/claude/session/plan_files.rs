//! The plan files Claude Code keeps for one conversation: `<slug>.md`, its `<slug>.workshop.md`,
//! and each helper's `<slug>-agent-<agent id>.md`, in the plans folder its `plansDirectory`
//! setting names, relative to the project and inside it, else `<config folder>/plans`.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sidekicks_platforms::{PathRules, resolve_path, resolve_path_against};

use crate::driver::claude::session::rules::{
    CLAUDE_SHARED_SETTINGS_FILE, CLAUDE_USER_SETTINGS_FILE, local_settings_path, settings_path,
};
use crate::driver::claude::session::settings_file::{
    is_unreadable_path, read_claude_settings_file,
};

/// One conversation with a plan: the folder it started in, the local settings file Claude Code
/// keeps for that project (at the repository's root in the normal case), and the name its plan
/// files carry.
pub(crate) struct ClaudePlan<'a> {
    /// The folder the conversation started in.
    pub(crate) project_folder: &'a Path,
    /// The project's local settings file Claude Code reads.
    pub(crate) root_local_settings: PathBuf,
    /// The name of the conversation's plan files.
    pub(crate) plan_slug: String,
}

// The names of one conversation's plan files: its plan, its workshop and each helper's.
#[derive(Clone, PartialEq, Eq)]
struct PlanFileNames {
    plan_file_name: String,
    workshop_file_name: String,
    helper_file_prefix: String,
}

/// The plan files of each of `plans`, in the plans folder its settings name and the default one,
/// since the setting may have changed while the conversation lived, each folder listed once for
/// them all. A folder counts as inside the project lexically, as Claude Code reads it, so a link
/// inside it still reaches out. Fails with `InvalidData` on a folder that is not UTF-8, and with
/// any read failure but an unreadable path.
pub(crate) async fn find_claude_plan_files(
    config_folder: &Path,
    plans: &[ClaudePlan<'_>],
) -> io::Result<Vec<PathBuf>> {
    let default_folder = resolve_path(to_folder_text(&config_folder.join("plans"))?)?;
    let mut plans_by_folder: BTreeMap<String, Vec<PlanFileNames>> = BTreeMap::new();
    for plan in plans {
        let names = PlanFileNames::new(&plan.plan_slug);
        let configured_folder = read_configured_plans_folder(
            config_folder,
            plan.project_folder,
            &plan.root_local_settings,
        )
        .await?;
        for folder in std::iter::once(default_folder.clone()).chain(configured_folder) {
            let folder_plans = plans_by_folder.entry(folder).or_default();
            if !folder_plans.contains(&names) {
                folder_plans.push(names.clone());
            }
        }
    }

    let mut found = Vec::new();
    for (folder, folder_plans) in plans_by_folder {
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
            if folder_plans
                .iter()
                .any(|names| names.is_plan_file(file_name))
            {
                found.push(entry.path());
            }
        }
    }
    Ok(found)
}

impl PlanFileNames {
    fn new(plan_slug: &str) -> Self {
        Self {
            plan_file_name: format!("{plan_slug}.md"),
            workshop_file_name: format!("{plan_slug}.workshop.md"),
            helper_file_prefix: format!("{plan_slug}-agent-"),
        }
    }

    fn is_plan_file(&self, file_name: &str) -> bool {
        file_name == self.plan_file_name
            || file_name == self.workshop_file_name
            // The prefix leaves a stem, so the extension is exactly the `.md` the name ends in.
            || (file_name.starts_with(&self.helper_file_prefix)
                && Path::new(file_name)
                    .extension()
                    .is_some_and(|extension| extension == "md"))
    }
}

// The plans folder the settings name, resolved, read where Claude Code reads `plansDirectory`,
// lowest precedence first: the home's settings, the project's shared settings, the starting
// folder's local settings, then the root's, whose value wins where both set it. `None` where none
// names one inside the project, or it is empty or holds a backslash where that separates nothing,
// each of which makes Claude Code fall back to the default folder.
async fn read_configured_plans_folder(
    config_folder: &Path,
    project_folder: &Path,
    root_local_settings: &Path,
) -> io::Result<Option<String>> {
    let local_settings = local_settings_path(project_folder);
    let mut settings_files = vec![
        config_folder.join(CLAUDE_USER_SETTINGS_FILE),
        settings_path(project_folder, CLAUDE_SHARED_SETTINGS_FILE),
    ];
    if root_local_settings != local_settings {
        settings_files.push(local_settings);
    }
    settings_files.push(root_local_settings.to_path_buf());
    let mut configured = None;
    for settings_file in settings_files {
        let settings = read_claude_settings_file(&settings_file).await?;
        if let Some(value) = settings
            .as_ref()
            .and_then(|settings| settings.get("plansDirectory"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            configured = Some(value.to_owned());
        }
    }
    let Some(configured) = configured else {
        return Ok(None);
    };
    let project_root = resolve_path(to_folder_text(project_folder)?)?;
    // Claude Code, a JavaScript program, reads a bare drive naming the project's own (`C:`) as the
    // project, where the shared join reads the drive's root.
    let folder = if PathRules::NATIVE.is_drive_of(&configured, &project_root) {
        project_root.clone()
    } else {
        resolve_path_against(&project_root, &configured)?
    };
    let is_inside_project = Path::new(&folder).starts_with(&project_root);
    let has_refused_backslash = !PathRules::NATIVE.is_separator('\\') && folder.contains('\\');
    Ok((is_inside_project && !has_refused_backslash).then_some(folder))
}

// The folder as text for the resolver, which folds paths as UTF-8 and never through a lossy step.
fn to_folder_text(folder: &Path) -> io::Result<&str> {
    folder
        .to_str()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "a Claude Code folder is not UTF-8"))
}
