//! Validates the whole request before creating any folder or moving the first file.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::skill::{SkillFile, SkillFileChange, SkillPathRefusedReason as Reason};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{PathRules, entry_identity, real_path};

use super::Change;
use crate::skill::folder::ENTRY;
use crate::skill::refusal::{internal, path_refused};

/// A single namespace counts destinations and sources, including removals.
pub(super) fn check(
    folder: &Path,
    listed: &[SkillFile],
    files: Vec<SkillFileChange>,
    removals: Vec<FilesystemPath>,
) -> Result<Vec<Change>, HandlerError> {
    let mut paths = Paths {
        folder,
        listed,
        seen: BTreeSet::new(),
        folds_case: PathRules::NATIVE.folds_case_in(folder).map_err(internal)?,
    };
    let mut changes = Vec::new();
    for change in files {
        let (source, destination, text) = match change {
            SkillFileChange::Write(write) => {
                let path = paths.take(&write.path, false)?;
                let existing = paths.was_listed(&path);
                if !existing && fs::symlink_metadata(folder.join(&path)).is_ok() {
                    return Err(path_refused(write.path.as_str(), Reason::DuplicatePath));
                }
                (existing.then(|| path.clone()), path, Some(write.content))
            }
            SkillFileChange::Rename(rename) => {
                let from = paths.take(&rename.renamed_from, true)?;
                let to = paths.take(&rename.path, false)?;
                if paths.was_listed(&to) || fs::symlink_metadata(folder.join(&to)).is_ok() {
                    return Err(path_refused(rename.path.as_str(), Reason::DuplicatePath));
                }
                (Some(from), to, rename.content)
            }
        };
        changes.push(Change {
            source,
            destination: Some(destination),
            text,
            keep_body_at: None,
        });
    }
    for path in removals {
        let source = paths.take(&path, true)?;
        changes.push(Change {
            source: Some(source),
            destination: None,
            text: None,
            keep_body_at: None,
        });
    }
    Ok(changes)
}

struct Paths<'entries> {
    folder: &'entries Path,
    listed: &'entries [SkillFile],
    seen: BTreeSet<PathBuf>,
    folds_case: bool,
}

impl Paths<'_> {
    fn was_listed(&self, path: &Path) -> bool {
        self.listed
            .iter()
            .any(|file| Path::new(file.path.as_str()) == path)
    }

    fn take(&mut self, input: &FilesystemPath, required: bool) -> Result<PathBuf, HandlerError> {
        let text = input.as_str();
        let mut path = PathBuf::new();
        for segment in text
            .split(['/', '\\'])
            .filter(|part| !matches!(*part, "" | "." | ".."))
        {
            if segment.contains('\0')
                || (PathRules::NATIVE.has_drive_letters()
                    && (segment.contains(':') || segment.ends_with(['.', ' '])))
            {
                return Err(path_refused(text, Reason::EscapesFolder));
            }
            path.push(segment);
        }
        if path.as_os_str().is_empty() {
            return Err(path_refused(text, Reason::EmptyName));
        }
        let key = if self.folds_case {
            PathBuf::from(fold_name(&path.to_string_lossy()))
        } else {
            path.clone()
        };
        if path.starts_with(ENTRY) || (self.folds_case && key.starts_with(fold_name(ENTRY))) {
            return Err(path_refused(text, Reason::NamesEntryFile));
        }
        if key.ancestors().any(|parent| self.seen.contains(parent))
            || self
                .seen
                .range(key.clone()..)
                .next()
                .is_some_and(|next| next.starts_with(&key))
        {
            return Err(path_refused(text, Reason::DuplicatePath));
        }
        self.seen.insert(key);
        let target = self.folder.join(&path);
        ensure_contained(&target).map_err(|_error| path_refused(text, Reason::EscapesFolder))?;
        if required && !self.was_listed(&path) {
            return Err(path_refused(text, Reason::NotListed));
        }
        Ok(path)
    }
}

/// A changed path or recovery target must still resolve through the original real directories.
pub(super) fn ensure_contained(path: &Path) -> std::io::Result<()> {
    for existing in path.ancestors() {
        match entry_identity(existing) {
            Ok(entry)
                if (!entry.is_folder && existing != path)
                    || entry.metadata.file_type().is_symlink()
                    || real_path(existing)? != existing =>
            {
                return Err(std::io::Error::other(
                    "A folder or link changed while saving",
                ));
            }
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other("The root is unavailable"))
}
