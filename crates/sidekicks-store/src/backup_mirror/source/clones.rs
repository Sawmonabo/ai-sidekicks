//! Clone stores are flat on both sides of the mirror. Keep each source and
//! prior copy open until the held destination publishes or refuses its stage.

use std::io::{self, Read as _};
use std::path::Path;
use std::time::Duration;

use sidekicks_platforms::{HeldFolder, RegularFileChange, ReplacementMode, file_mode_of};
use sidekicks_std::missing_entry::MissingEntry as _;

use super::{CloneBranch, LevelStop, Leveling, MirrorDirectory, changed, is_unchanged_copy};

impl MirrorDirectory {
    fn destination(storage: &Path, path: &Path) -> io::Result<Self> {
        let held = match HeldFolder::open_stored(storage, path).none_if_missing()? {
            Some(held) => held,
            None => {
                let parent = path.parent().ok_or_else(changed)?;
                let name = path.file_name().ok_or_else(changed)?;
                HeldFolder::open_stored(storage, parent)?.create_held_private_child(parent, name)?
            }
        };
        Self::clones(storage, path, &held)
    }

    fn copy_clone(
        &self,
        destination: &Self,
        name: &Path,
        precision: Duration,
    ) -> io::Result<Option<u64>> {
        let (file, facts) = self.open(name)?;
        let metadata = file.metadata()?;
        let folder = destination.hold_clones()?;
        let prior = folder.open_isolated_file(destination.path(), name)?;
        let confirm = || {
            self.check_file(name, &file, facts)?;
            if let Some((original, prior)) = &prior {
                destination.check_file(name, original, *prior)?;
                Ok(RegularFileChange::Replace)
            } else {
                destination.check_mounts()?;
                Ok(RegularFileChange::Create)
            }
        };
        if let Some((original, _)) = &prior
            && is_unchanged_copy(&original.metadata()?, &metadata, precision)
        {
            confirm()?;
            return Ok(None);
        }
        let published = folder.write_regular_file_while(
            destination.path(),
            name,
            ReplacementMode::Create(file_mode_of(&file)? & 0o777),
            |stage| {
                if io::copy(&mut (&file).take(facts.size), stage)? != facts.size {
                    return Err(changed());
                }
                stage.set_modified(metadata.modified()?)
            },
            confirm,
        )?;
        if !published {
            return Err(changed());
        }
        Ok(Some(facts.size))
    }

    fn remove_missing_clone(&self, destination: &Self, name: &Path) -> io::Result<bool> {
        let missing = || {
            self.check()?;
            Ok(self
                .hold_clones()?
                .open_isolated_file(self.path(), name)?
                .is_none())
        };
        if !missing()? {
            return Ok(false);
        }
        let held = destination.hold_clones()?;
        let (file, facts) = held
            .open_isolated_file(destination.path(), name)?
            .ok_or_else(changed)?;
        held.remove_regular_file_while(destination.path(), name, &file, || {
            destination.check_file(name, &file, facts)?;
            missing()
        })
    }
}

impl Leveling<'_> {
    // A missing subtree may be pruned only after the same no-link, no-mount
    // walk used to open a present clone store, beginning at the data root.
    pub(in crate::backup_mirror) fn checked_branch(
        &self,
        sessions: &Path,
        path: &Path,
        relative: &Path,
        observed: Option<std::fs::FileType>,
    ) -> Result<(CloneBranch, Option<MirrorDirectory>), LevelStop> {
        let branch = self.clone_branch(relative);
        if branch == CloneBranch::Other {
            return Ok((branch, None));
        }
        let checked = || {
            let storage = sessions.parent().ok_or_else(changed)?;
            let held = HeldFolder::open_stored(storage, path).none_if_missing()?;
            if held.is_some() != observed.is_some() || observed.is_some_and(|kind| !kind.is_dir()) {
                return Err(changed());
            }
            if let Some(held) = held {
                if branch == CloneBranch::Folder {
                    return MirrorDirectory::clones(storage, path, &held).map(Some);
                }
                held.require_named_entry(path)?;
            } else {
                // Do not treat loss of the storage root itself as a deletion.
                HeldFolder::open_stored(storage, storage)?.require_named_entry(storage)?;
            }
            Ok(None)
        };
        Ok((branch, checked().map_err(|error| self.failed(path, error))?))
    }

    pub(in crate::backup_mirror) fn copy_clone_files(
        &mut self,
        source: &MirrorDirectory,
        copy_root: &Path,
        copy: &Path,
    ) -> Result<(), LevelStop> {
        let storage = copy_root
            .parent()
            .ok_or_else(|| self.failed(copy, changed()))?;
        let entries = source
            .clone_names()
            .map_err(|error| self.failed(source.path(), error))?;
        let destination = MirrorDirectory::destination(storage, copy)
            .map_err(|error| self.failed(copy, error))?;
        for name in entries {
            self.check_stop()?;
            let name = name.map_err(|error| self.failed(source.path(), error))?;
            if let Some(size) = source
                .copy_clone(&destination, Path::new(&name), self.precision)
                .map_err(|error| self.failed(&source.path().join(&name), error))?
            {
                self.report.copied_files += 1;
                self.report.copied_bytes += size;
            }
        }
        source
            .check_mounts()
            .map_err(|error| self.failed(source.path(), error))?;
        for name in destination
            .clone_names()
            .map_err(|error| self.failed(copy, error))?
        {
            self.check_stop()?;
            let name = name.map_err(|error| self.failed(copy, error))?;
            if source
                .remove_missing_clone(&destination, Path::new(&name))
                .map_err(|error| self.failed(&copy.join(name), error))?
            {
                self.report.removed_entries += 1;
            }
        }
        destination
            .check_mounts()
            .map_err(|error| self.failed(copy, error))?;
        source
            .check_mounts()
            .map_err(|error| self.failed(source.path(), error))
    }
}
