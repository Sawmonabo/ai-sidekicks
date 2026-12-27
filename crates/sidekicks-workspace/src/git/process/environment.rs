//! The environment every git call runs with: the login shell's, cleared of the variables that point
//! git at another repository and pinned to English messages and no prompt; the common folder a call
//! in a main checkout's top folder names for itself; the variables that keep git and ssh from
//! asking for a credential; and the git program found along its search path.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use sidekicks_platforms::find_executables;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use tokio::sync::Mutex;

use super::version::GitBuild;
use super::{GitError, GitRunner};
use crate::git::GIT_ENTRY_NAME;
use crate::git::worktree::reads::LINKED_RECORDS_FOLDER_NAME;

/// The variable that names the folder git reads a repository's shared files from, in place of the
/// one a `commondir` file in its git folder names.
const COMMON_FOLDER_VARIABLE: &str = "GIT_COMMON_DIR";

/// The variable by which a call names its git folder itself.
const GIT_FOLDER_VARIABLE: &str = "GIT_DIR";

/// The global option by which a call names its git folder.
const GIT_FOLDER_OPTION: &str = "--git-dir";

/// The global option by which a call names its work tree.
const WORK_TREE_OPTION: &str = "--work-tree";

/// The variable that keeps git from asking on a terminal, and its value.
pub const GIT_TERMINAL_PROMPT_OFF: (&str, &str) = ("GIT_TERMINAL_PROMPT", "0");

/// The environment that keeps git and ssh from asking anyone for a credential: no askpass
/// program, no credential manager dialog, no ssh askpass and no terminal prompt, so a question
/// fails at once instead of waiting.
pub const NO_PROMPT_ENVIRONMENT: [(&str, &str); 4] = [
    ("GIT_ASKPASS", ""),
    ("GCM_INTERACTIVE", "never"),
    ("SSH_ASKPASS_REQUIRE", "never"),
    GIT_TERMINAL_PROMPT_OFF,
];

/// The variables git reads as this repository's own (`git rev-parse --local-env-vars`), and four
/// more that move where it looks for one or its refs; an inherited one would point a call at
/// another repository, index, object store, ref store or history. The person's own config files
/// stay theirs.
const STRIPPED_GIT_ENVIRONMENT_NAMES: [&str; 19] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    GIT_FOLDER_VARIABLE,
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    COMMON_FOLDER_VARIABLE,
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_NAMESPACE",
    "GIT_REFERENCE_BACKEND",
];

/// Set on every call after the strip: git's messages in English, which callers read refusals
/// from, and no prompt, which would wait on a terminal the daemon lacks until the timeout.
const PINNED_GIT_ENVIRONMENT: [(&str, &str); 3] =
    [("LC_ALL", "C"), ("LANG", "C"), GIT_TERMINAL_PROMPT_OFF];

/// A weak key lets an old capture, including its secrets, go as soon as its last call ends.
pub(super) struct GitLookup {
    environment: Weak<[(String, String)]>,
    path: Option<Arc<Path>>,
    build_record: Arc<Mutex<Option<GitBuild>>>,
}

/// The executable, build facts and environment from one lookup, held for a single operation.
pub(super) struct GitLaunch {
    pub(super) path: Arc<Path>,
    pub(super) login: Arc<[(String, String)]>,
    pub(super) build_record: Arc<Mutex<Option<GitBuild>>>,
}

impl GitRunner {
    /// Resolves git once per login environment. A missing command fails when first needed.
    pub(super) async fn local_executable(&self) -> Result<GitLaunch, GitError> {
        let mut cached = self.lookup.lock().await;
        let login = self.login_environment.snapshot();
        let environment = Arc::downgrade(&login);
        if cached
            .as_ref()
            .is_none_or(|entry| !entry.environment.ptr_eq(&environment))
        {
            let values = Arc::clone(&login);
            let path = tokio::task::spawn_blocking(move || find_git_executable(&values))
                .await
                .map_err(|error| GitError::Start(io::Error::other(error)))?;
            *cached = Some(GitLookup {
                environment,
                path: path.map(Arc::from),
                build_record: Arc::default(),
            });
        }
        let lookup = cached.as_ref().expect("git was looked up for this capture");
        Ok(GitLaunch {
            path: lookup.path.clone().ok_or(GitError::NotFound)?,
            login,
            build_record: Arc::clone(&lookup.build_record),
        })
    }
}

/// The first absolute `git` along `environment`'s search path, the person's own (the login
/// shell's on macOS and Linux); a relative entry is passed over, since it would name the daemon's
/// working folder. `None` when there is none. Reads the file system, so it runs on the spawner's
/// thread or in `spawn_blocking`.
pub fn find_git_executable(environment: &[(String, String)]) -> Option<PathBuf> {
    find_executables("git", environment, Path::new(""), &[])
        .find(|candidate| candidate.is_absolute())
}

/// Adds to `environment` the common folder a call of `arguments` runs with, where its git folder
/// is a main one and so its own common folder: the absolute folder its `--git-dir` names, unless
/// that sits in the common folder's linked records, or else the `.git` folder of the one absolute
/// folder its `-C` names; git then follows no `commondir` file a sandboxed command planted there.
/// Reads only the global options before the subcommand. Adds nothing for a call whose environment
/// names its git folder, that names a relative or non-UTF-8 `--git-dir`, a work tree alone, no
/// folder or several, or that runs in a linked worktree or outside a checkout's top folder. Fails
/// with the read's error for any answer but not found.
pub(super) async fn add_checkout_common_folder(
    arguments: &[OsString],
    environment: &mut Vec<(OsString, OsString)>,
) -> io::Result<()> {
    if let Some(common_folder) = read_checkout_common_folder(arguments, environment).await? {
        environment.push((OsString::from(COMMON_FOLDER_VARIABLE), common_folder));
    }
    Ok(())
}

// The main git folder a call names, as the doc of `add_checkout_common_folder` says.
async fn read_checkout_common_folder(
    arguments: &[OsString],
    environment: &[(OsString, OsString)],
) -> io::Result<Option<OsString>> {
    let names_own_folder = environment.iter().any(|(name, _)| {
        name.eq_ignore_ascii_case(GIT_FOLDER_VARIABLE)
            || name.eq_ignore_ascii_case(COMMON_FOLDER_VARIABLE)
    });
    if names_own_folder {
        return Ok(None);
    }
    let Some(options) = read_folder_options(arguments) else {
        return Ok(None);
    };
    let git_folder = match options {
        FolderOptions::GitFolder(git_folder) => {
            let is_linked_record = git_folder
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == LINKED_RECORDS_FOLDER_NAME);
            if !git_folder.is_absolute() || is_linked_record {
                return Ok(None);
            }
            git_folder
        }
        FolderOptions::Checkout(folder) => {
            if !folder.is_absolute() {
                return Ok(None);
            }
            folder.join(GIT_ENTRY_NAME)
        }
    };
    match read_within_ceiling(&git_folder, |folder| std::fs::symlink_metadata(folder)).await {
        Ok(metadata) if metadata.is_dir() => Ok(Some(git_folder.into_os_string())),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

// The folder a call's global options name for its repository.
enum FolderOptions {
    // The git folder its `--git-dir` names.
    GitFolder(PathBuf),
    // The one folder its `-C` names.
    Checkout(PathBuf),
}

// Stop at the subcommand. An option's value may itself look like an option or command.
fn global_options(arguments: &[OsString]) -> impl Iterator<Item = (&OsStr, Option<&OsStr>)> {
    let mut remaining = arguments.iter();
    std::iter::from_fn(move || {
        let option = remaining.next()?.as_os_str();
        if !option.as_encoded_bytes().starts_with(b"-") {
            return None;
        }
        let value = match option.to_str() {
            Some(
                "-C" | "-c" | "--namespace" | "--config-env" | GIT_FOLDER_OPTION | WORK_TREE_OPTION,
            ) => remaining.next().map(OsString::as_os_str),
            _ => None,
        };
        Some((option, value))
    })
}

/// Index of the Git subcommand after all global settings and their arguments.
pub(super) fn command_start(arguments: &[OsString]) -> usize {
    global_options(arguments)
        .map(|(_, value)| 1 + usize::from(value.is_some()))
        .sum()
}

// The folder `arguments`' global options name, read up to the subcommand, the first argument that
// is not an option; `None` for a work tree named alone, a `--git-dir` that is not UTF-8 text, and
// no `-C` or several.
fn read_folder_options(arguments: &[OsString]) -> Option<FolderOptions> {
    let mut git_folder = None;
    let mut work_tree = false;
    let mut checkouts = Vec::new();
    for (option, argument) in global_options(arguments) {
        let text = option.to_str()?;
        if let Some(value) = text
            .strip_prefix(GIT_FOLDER_OPTION)
            .and_then(|rest| rest.strip_prefix('='))
        {
            git_folder = Some(PathBuf::from(value));
        } else if text == GIT_FOLDER_OPTION {
            git_folder = Some(PathBuf::from(argument?.to_str()?));
        } else if text.starts_with(WORK_TREE_OPTION) {
            work_tree = true;
        } else if text == "-C" {
            checkouts.push(PathBuf::from(argument?));
        }
    }
    if let Some(git_folder) = git_folder {
        return Some(FolderOptions::GitFolder(git_folder));
    }
    match (work_tree, checkouts.as_slice()) {
        (false, [folder]) => Some(FolderOptions::Checkout(folder.clone())),
        _ => None,
    }
}

/// `variables` without the stripped names, compared case-blind since Windows keeps an inherited
/// name's own spelling (`Git_Dir`), then the pinned locale and prompt, then `overrides`; a later
/// pair of the same name replaces an earlier one when the command applies them.
pub(super) fn git_environment(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
    overrides: Vec<(OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    variables
        .into_iter()
        .filter(|(name, _)| {
            !STRIPPED_GIT_ENVIRONMENT_NAMES
                .iter()
                .any(|stripped| name.eq_ignore_ascii_case(stripped))
        })
        .chain(
            PINNED_GIT_ENVIRONMENT
                .iter()
                .map(|(name, value)| (OsString::from(name), OsString::from(value))),
        )
        .chain(overrides)
        .collect()
}
