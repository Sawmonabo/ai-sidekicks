//! Git: the one runner every git call goes through, the reading of `cat-file`'s batch answers, the
//! branch-name pattern's check, a repository's exclude list, the objects an index names, turn
//! snapshots and worktrees.

pub mod actions;
pub mod apply;
pub mod branch_name_pattern;
pub mod cat_file;
pub mod diff;
pub mod exclude;
pub mod hosting;
pub mod index_objects;
pub mod links;
pub mod operations;
pub mod process;
pub mod repository;
pub mod transfer;
pub mod turn_snapshot;
pub mod worktree;

/// The mode git records for a gitlink, a repository embedded in the tree whose commit lives in
/// that repository, not this one.
pub const GITLINK_MODE: &str = "160000";

/// The `.git` entry at the top of a work tree: the repository's folder in a main tree, and in a
/// linked tree the `gitdir:` file that names its record.
pub const GIT_ENTRY_NAME: &str = ".git";

/// Whether a file name stays relative to its checkout and outside Git's own metadata.
pub fn is_checkout_path(path: &std::path::Path) -> bool {
    use std::ffi::OsStr;
    use std::path::Component;

    !path.as_os_str().is_empty() && path.components().all(|part| {
        matches!(part, Component::Normal(name) if !name.eq_ignore_ascii_case(OsStr::new(GIT_ENTRY_NAME)))
    })
}
