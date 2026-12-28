//! The search a shell makes for the executable a command names, along a child's own environment
//! rather than the daemon's, and the person's own programs folder a provider's installer may put
//! its command under.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use windows_sys::Win32::UI::Shell::FOLDERID_UserProgramFiles;

use crate::path::rules::PathRules;
#[cfg(unix)]
use crate::posix::executable_file::is_executable_file;
#[cfg(windows)]
use crate::windows::executable_file::is_executable_file;
#[cfg(windows)]
use crate::windows::known_folder::known_folder;

// The extensions cmd.exe tries when the environment sets no `PATHEXT`.
const DEFAULT_PATH_EXTENSIONS: [&str; 4] = [".COM", ".EXE", ".BAT", ".CMD"];

/// Whether native lookup may inspect this name without opening a WSL share.
/// On Windows this checks each link before following it. Run on a disk worker.
pub fn is_native_command_path(path: &Path) -> bool {
    !cfg!(windows) || visit_command_links(path, |_| {})
}

/// Visits links in lookup order and the first missing entry, so a watch can follow
/// repairs. Returns false for an unreadable entry, a loop or a Windows path into WSL.
pub fn visit_command_links(path: &Path, mut visit: impl FnMut(&Path)) -> bool {
    let mut current = path.to_owned();
    // Follow the outermost link first. Inspecting the leaf first can open the
    // distribution before we learn that a parent points into it.
    'follow: for _ in 0..64 {
        if cfg!(windows) {
            // Windows folds a relative drive name and `..` before traversing
            // links. Make that lexical adjustment without canonicalizing a file.
            let Ok(absolute) = std::path::absolute(&current) else {
                return false;
            };
            if crate::distribution_of(&absolute).is_some() {
                return false;
            }
            current = absolute;
        }
        let ancestors: Vec<_> = current.ancestors().collect();
        for entry in ancestors.into_iter().rev() {
            let Some(folder) = entry.parent() else {
                continue;
            };
            match std::fs::symlink_metadata(entry) {
                Ok(metadata) if !metadata.is_symlink() => continue,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    visit(entry);
                    return true;
                }
                Err(_) => return false,
            }
            visit(entry);
            let Ok(target) = std::fs::read_link(entry) else {
                return false;
            };
            let suffix = current.strip_prefix(entry).expect("ancestor of command");
            let mut next = folder.join(target);
            if !suffix.as_os_str().is_empty() {
                next.push(suffix);
            }
            current = next;
            continue 'follow;
        }
        return true;
    }
    false
}

/// Each path where `command` names an executable file, in the order a shell tries them, read from
/// `environment`, the child's own: a command the system reads as a path is joined onto
/// `working_folder`; a bare one is searched along the environment's `PATH`, a relative entry
/// joined onto `working_folder` as `execvp` resolves it from the child's own folder (an empty
/// folder leaving it relative), every entry under one of `skipped_folders` passed over (the WSL
/// server passes the Windows drive mounts it read, so its search stays inside the distribution;
/// every other caller passes none). No file is examined until the iterator is advanced, and each
/// step reads the file system, so it runs on the daemon's spawner thread or in `spawn_blocking`.
pub fn find_executables<'a>(
    command: &'a str,
    environment: &'a [(String, String)],
    working_folder: &'a Path,
    skipped_folders: &'a [PathBuf],
) -> impl Iterator<Item = PathBuf> + 'a {
    PathRules::NATIVE
        .executable_candidates(command, environment, working_folder, skipped_folders)
        .filter(|candidate| is_executable_file(candidate))
}

/// The person's own programs folder a provider's installer may put its command under: on Windows
/// the known folder `%LOCALAPPDATA%\Programs`, or `AppData\Local\Programs` under the home folder
/// when the system cannot report it; `None` on macOS and Linux, which have none, and where neither
/// the known folder nor the home folder reads.
pub fn user_programs_folder() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        match known_folder(&FOLDERID_UserProgramFiles) {
            Ok(folder) => Some(folder),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the person's programs folder could not be read; the one under the home \
                     folder is used"
                );
                std::env::home_dir().map(|home| home.join(r"AppData\Local\Programs"))
            }
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Whether the system reads `command` as a path, absolute or holding a separator, which a search
/// takes as typed, rather than a bare name it looks up along `PATH`.
pub fn is_path_command(command: &str) -> bool {
    is_path_command_with_rules(PathRules::NATIVE, command)
}

fn is_path_command_with_rules(rules: PathRules, command: &str) -> bool {
    rules.is_absolute(command)
        || command
            .chars()
            .any(|character| rules.is_separator(character))
}

impl PathRules {
    /// A PATH a child can search for `commands` without opening a WSL share.
    /// Windows programs doing their own lookup cannot skip individual links, so omit
    /// a directory if any candidate in it could enter WSL. Run on a disk worker.
    /// Returns `None` when the child's existing PATH can be used unchanged.
    pub fn native_command_search_path(
        self,
        environment: &[(String, String)],
        commands: &[&str],
    ) -> io::Result<Option<String>> {
        if self == Self::Posix {
            return Ok(None);
        }
        let path = self
            .environment_value(environment, "PATH")
            .unwrap_or_default();
        let extensions = read_path_extensions(environment, self);
        let folders = std::env::split_paths(path).filter(|folder| {
            folder.is_absolute()
                && folder.to_str().is_some_and(|name| !name.contains(';'))
                && commands.iter().all(|command| {
                    list_candidates(self, folder.join(command), &extensions)
                        .iter()
                        .all(|candidate| is_native_command_path(candidate))
                })
        });
        let filtered = std::env::join_paths(folders)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let Ok(filtered) = filtered.into_string() else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if filtered.is_empty() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok((path != filtered).then_some(filtered))
    }

    /// The names a lookup tries before checking their existence or execute permissions.
    /// A watch also needs the earlier names whose links are currently broken.
    pub fn executable_candidates<'a>(
        self,
        command: &'a str,
        environment: &'a [(String, String)],
        working_folder: &'a Path,
        skipped_folders: &'a [PathBuf],
    ) -> impl Iterator<Item = PathBuf> + 'a {
        let rules = self;
        let search_roots: Vec<PathBuf> = if is_path_command_with_rules(rules, command) {
            vec![working_folder.join(command)]
        } else {
            rules
                .environment_value(environment, "PATH")
                .unwrap_or_default()
                .split(rules.search_path_separator())
                .filter(|entry| !entry.is_empty())
                .map(|entry| working_folder.join(entry))
                .filter(|entry| {
                    !skipped_folders
                        .iter()
                        .any(|skipped| entry.starts_with(skipped))
                })
                .map(|entry| entry.join(command))
                .collect()
        };
        let path_extensions = match rules {
            PathRules::Posix => Vec::new(),
            PathRules::Windows => read_path_extensions(environment, rules),
        };
        search_roots
            .into_iter()
            .flat_map(move |root| list_candidates(rules, root, &path_extensions))
    }
}

// The extensions `PATHEXT` lists, trimmed, or cmd.exe's own where it lists none.
fn read_path_extensions(environment: &[(String, String)], rules: PathRules) -> Vec<String> {
    let listed: Vec<String> = rules
        .environment_value(environment, "PATHEXT")
        .unwrap_or_default()
        .split(';')
        .map(str::trim)
        .filter(|extension| !extension.is_empty())
        .map(str::to_owned)
        .collect();
    if listed.is_empty() {
        DEFAULT_PATH_EXTENSIONS
            .into_iter()
            .map(str::to_owned)
            .collect()
    } else {
        listed
    }
}

// The files a shell tries for `root`, in order: on macOS and Linux the root alone; on Windows a
// name with an extension as written first and then through `PATHEXT`, a name without one through
// `PATHEXT` first and bare last.
fn list_candidates(rules: PathRules, root: PathBuf, path_extensions: &[String]) -> Vec<PathBuf> {
    match rules {
        PathRules::Posix => vec![root],
        PathRules::Windows => {
            let mut candidates: Vec<PathBuf> = path_extensions
                .iter()
                .map(|extension| {
                    let mut candidate = OsString::from(root.as_os_str());
                    candidate.push(extension);
                    PathBuf::from(candidate)
                })
                .collect();
            if root.extension().is_none() {
                candidates.push(root);
            } else {
                candidates.insert(0, root);
            }
            candidates
        }
    }
}
