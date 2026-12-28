//! Clone stores are flat on both sides of the mirror. Keep each source and
//! prior copy open until the held destination publishes or refuses its stage.

use std::collections::BTreeSet;
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_platforms::{
    HeldFolder, RegularFileChange, ReplacementMode, StageSelection, file_mode_of,
};
use sidekicks_std::missing_entry::MissingEntry as _;
use tokio_util::sync::CancellationToken;

use super::{
    CloneBranch, LevelStop, Leveling, MirrorDirectory, changed, is_unchanged_copy,
    reserved_clone_name,
};
use crate::backup_mirror::{MirrorCopySource, MirrorError, MirrorReport, MirrorRoot};

impl MirrorRoot {
    /// Keep only the registration's live copies when neither source is available.
    #[must_use]
    pub fn retaining_clones(self, names: Arc<BTreeSet<UuidTextForm>>) -> Self {
        Self {
            copy_source: MirrorCopySource::RetainClones(names),
            ..self
        }
    }
}

impl MirrorDirectory {
    pub(in crate::backup_mirror) fn retain_clones(
        copy: &Path,
        names: &BTreeSet<UuidTextForm>,
        verify: &dyn Fn() -> io::Result<()>,
        stop: &CancellationToken,
        report: &mut MirrorReport,
    ) -> Result<(), MirrorError> {
        let failed = |source| MirrorError::Io {
            path: copy.to_owned(),
            source,
        };
        let parent = copy.parent().expect("a mirror root has a parent");
        let Some(held) = HeldFolder::open_stored(parent, copy)
            .none_if_missing()
            .map_err(failed)?
        else {
            return Ok(());
        };
        let destination = Self::clones(parent, copy, &held).map_err(failed)?;
        destination.prune_clones(stop, report, Some(verify), |name| Ok(!is_live(names, name)))
    }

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
        verify_mirror: Option<&dyn Fn() -> io::Result<()>>,
    ) -> io::Result<Option<u64>> {
        let Some((source, file, facts)) = self.open(name)? else {
            // A live row can outlast both sources. Keep its prior replica.
            return Ok(None);
        };
        let metadata = file.metadata()?;
        let folder = destination.hold_clones()?;
        let prior = folder.open_isolated_file(destination.path(), name)?;
        let confirm = || -> io::Result<RegularFileChange> {
            source.check_file(name, &file, facts)?;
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
        let bits = file_mode_of(&file)? & 0o777;
        let mode = if verify_mirror.is_some() {
            ReplacementMode::CreateSwept(bits)
        } else {
            ReplacementMode::Create(bits)
        };
        let published = folder.write_regular_file_while(
            destination.path(),
            name,
            mode,
            |stage| {
                if io::copy(&mut (&file).take(facts.size), stage)? != facts.size {
                    return Err(changed());
                }
                stage.set_modified(metadata.modified()?)
            },
            || {
                let change = confirm()?;
                if let Some(verify) = verify_mirror {
                    verify()?;
                }
                Ok(change)
            },
        )?;
        if !published {
            return Err(changed());
        }
        Ok(Some(facts.size))
    }

    fn prune_clones(
        &self,
        stop: &CancellationToken,
        report: &mut MirrorReport,
        verify_mirror: Option<&dyn Fn() -> io::Result<()>>,
        mut missing: impl FnMut(&Path) -> io::Result<bool>,
    ) -> Result<(), MirrorError> {
        let failed = |source| MirrorError::Io {
            path: self.path.clone(),
            source,
        };
        if let Some(verify) = verify_mirror {
            verify().map_err(failed)?;
        }
        self.check().map_err(failed)?;
        let held = self.hold_clones().map_err(failed)?;
        let entries = self
            .hold_clones()
            .and_then(HeldFolder::entry_names)
            .map_err(failed)?;
        for name in entries {
            if stop.is_cancelled() {
                return Err(MirrorError::Stopped);
            }
            let name = name.map_err(failed)?;
            // Only an exclusive writer of this mirror can rule out another
            // publication. Reserved names never participate in clone pruning.
            if reserved_clone_name(&name) {
                if let Some(verify) = verify_mirror
                    && held
                        .remove_idle_stage(
                            self.path(),
                            Path::new(&name),
                            StageSelection::Mirror,
                            |_, _| {
                                // Only a missing stage is benign. A missing
                                // ancestor or writer lock must abort this run.
                                self.check()
                                    .and_then(|()| self.check_parent(self.path()))
                                    .and_then(|()| verify())
                                    .map_err(io::Error::other)?;
                                Ok(!stop.is_cancelled())
                            },
                        )
                        .map_err(failed)?
                {
                    report.removed_entries += 1;
                }
                continue;
            }
            let name = Path::new(&name);
            if !missing(name).map_err(failed)? {
                continue;
            }
            let (file, facts) = held
                .open_isolated_file(self.path(), name)
                .map_err(failed)?
                .ok_or_else(|| failed(changed()))?;
            if held
                .remove_regular_file_while(self.path(), name, &file, || {
                    if !missing(name)? {
                        return Ok(false);
                    }
                    self.check_file(name, &file, facts)?;
                    if let Some(verify) = verify_mirror {
                        verify()?;
                    }
                    Ok(!stop.is_cancelled())
                })
                .map_err(failed)?
            {
                report.removed_entries += 1;
            }
        }
        if stop.is_cancelled() {
            return Err(MirrorError::Stopped);
        }
        self.check_mounts().map_err(failed)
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
        let directory = checked().map_err(|error| self.failed(path, error))?;
        Ok((branch, directory))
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
        if let Some(verify) = self.verify_mirror {
            verify().map_err(|source| MirrorError::Io {
                path: copy.to_owned(),
                source,
            })?;
        }
        let destination = MirrorDirectory::destination(storage, copy)
            .map_err(|error| self.failed(copy, error))?;
        for name in entries {
            self.check_stop()?;
            let name = name.map_err(|error| self.failed(source.path(), error))?;
            if let Some(size) = source
                .copy_clone(
                    &destination,
                    Path::new(&name),
                    self.precision,
                    self.verify_mirror,
                )
                .map_err(|error| self.failed(&source.path().join(&name), error))?
            {
                self.report.copied_files += 1;
                self.report.copied_bytes += size;
            }
        }
        source
            .check_mounts()
            .map_err(|error| self.failed(source.path(), error))?;
        let missing = |name: &Path| -> io::Result<bool> {
            source.check()?;
            if let Some(registration) = &source.registration {
                return Ok(!is_live(&registration.names, name));
            }
            Ok(source
                .hold_clones()?
                .open_isolated_file(source.path(), name)?
                .is_none())
        };
        // Only an unavailable source can turn a failure into a skipped
        // folder. A destination failure always stops the backup.
        let mut source_failed = false;
        let pruned = destination.prune_clones(self.stop, self.report, self.verify_mirror, |name| {
            missing(name).inspect_err(|_| source_failed = true)
        });
        if source_failed {
            self.check_away()?;
        }
        pruned?;
        source
            .check_mounts()
            .map_err(|error| self.failed(source.path(), error))
    }
}

fn is_live(names: &BTreeSet<UuidTextForm>, name: &Path) -> bool {
    name.to_str()
        .and_then(|text| UuidTextForm::new(text).ok())
        .is_some_and(|id| names.contains(&id))
}
