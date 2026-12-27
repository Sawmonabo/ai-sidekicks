//! Only an exclusively created sibling may be published or retired. Across a stop its
//! random name is a locator. The recorded folder, file and lock establish ownership.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::session::convert::SessionConvertSkipReason as Skip;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, HeldTemporary, RegularFileOpen,
    entry_identity, file_facts_of, file_mode_of, flush_open_file, is_regular_write_stage,
    open_file_identity, open_regular_file, retain_file_attributes,
};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_workspace::git::is_checkout_path;

use super::copy::SelectedFolders;

/// A single file's ownership, recorded before the temporary starts filling.
#[derive(Serialize, Deserialize)]
pub(super) struct Stage {
    // Serde keeps the owning system's native units, including non-Unicode names.
    relative: OsString,
    parent: DirectoryIdentity,
    temporary: String,
    directory: Option<DirectoryIdentity>,
    identity: EntryIdentity,
    created: Option<SystemTime>,
    original: FileFacts,
    source_created: Option<SystemTime>,
    mode: u32,
}

/// Hold the original and the locked destination through the writer's acknowledgement.
pub(super) struct PreparedCopy {
    /// The claim persisted before publication.
    pub(super) stage: Stage,
    copy: HeldTemporary,
    empty: FileFacts,
    source: File,
}

/// An entry can disappear after the walk or be ineligible for publication.
pub(super) enum Preparation {
    Copy(Box<PreparedCopy>),
    Skip(Skip),
    Gone,
}

impl PreparedCopy {
    /// Select a regular source and reserve a sibling. Fail if either folder changes.
    pub(super) fn prepare(folders: &SelectedFolders, relative: &Path) -> io::Result<Preparation> {
        folders.verify()?;
        let workspace = &folders.paths.workspace_root;
        let source = match open_regular_file(workspace, relative)? {
            RegularFileOpen::Opened(source) => source,
            RegularFileOpen::Gone => return Ok(Preparation::Gone),
            RegularFileOpen::Link => return Ok(Preparation::Skip(Skip::Link)),
            RegularFileOpen::SpecialFile => return Ok(Preparation::Skip(Skip::SpecialFile)),
        };
        let original = file_facts_of(&source)?;
        if original.link_count != 1 {
            return Ok(Preparation::Skip(Skip::Link));
        }
        verify_source(folders, relative, original)?;
        let directory = relative.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let project = &folders.paths.working_tree;
        let Some(parent) = destination_folder(folders, directory)? else {
            return Ok(Preparation::Skip(Skip::RepositoryPathNotAFolder));
        };
        let folder = project.join(directory);
        if entry_identity(&project.join(relative))
            .none_if_missing()?
            .is_some()
        {
            return Ok(Preparation::Skip(Skip::RepositoryHasFile));
        }
        let copy = HeldTemporary::create_copy(&parent, &folder)?;
        let empty = file_facts_of(copy.file())?;
        if empty.size != 0 || empty.link_count != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let stage = Stage::new(relative, &copy, &source)?;
        if stage.original != original {
            return Err(io::ErrorKind::InvalidData.into());
        }
        parent.require_identity(&folder, stage.parent)?;
        folders.verify()?;
        Ok(Preparation::Copy(Box::new(Self {
            stage,
            copy,
            empty,
            source,
        })))
    }

    /// Publish a complete copy, skipping a racing creation. Fail on any displaced entry.
    pub(super) fn publish(self, folders: &SelectedFolders) -> io::Result<Option<Skip>> {
        let relative = self.stage.relative();
        let name = relative.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let (parent, _) = self.stage.parent_of(folders)?;
        let original = self.stage.original;
        verify_source(folders, &relative, original)?;
        // A writer may have touched the same inode while the database or
        // the guest was acknowledging the reservation. Do not overwrite it.
        self.copy.verify()?;
        if file_facts_of(self.copy.file())? != self.empty {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut source = (&self.source).take(original.size);
        let mut output = self.copy.file();
        let copied = io::copy(&mut source, &mut output)?;
        self.copy.verify()?;
        if original.size != copied || file_facts_of(&self.source)? != original {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Permission changes always address the locked temporary, before its real
        // name becomes visible. A restart never chmods any project entry.
        self.copy
            .file()
            .set_permissions(self.source.metadata()?.permissions())?;
        flush_open_file(self.copy.file())?;
        let held = retain_file_attributes(self.copy.file())?;
        let ready = file_facts_of(&held)?;
        if ready.size != copied || file_mode_of(&held)? != self.stage.mode {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let result = self.copy.publish_copy_while(&parent, Path::new(name), || {
            verify_source(folders, &relative, original)?;
            self.stage.parent_of(folders)?;
            if file_facts_of(&held)? != ready {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        });
        match result {
            Ok(()) if self.stage.published(folders)? => Ok(None),
            Ok(()) => Err(io::ErrorKind::InvalidData.into()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                drop(held);
                if self.stage.settle(folders)? {
                    Ok(None)
                } else {
                    Ok(Some(Skip::RepositoryHasFile))
                }
            }
            Err(error) => Err(error),
        }
    }
}

impl Stage {
    /// Capture the original parent and temporary identities. Refuse a name collision.
    pub(super) fn new(relative: &Path, copy: &HeldTemporary, source: &File) -> io::Result<Self> {
        let (entry, directory) = copy.copy_entry()?;
        let folder = entry.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let temporary = entry
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(io::ErrorKind::InvalidData)?;
        if relative.file_name() == entry.file_name() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(Self {
            relative: relative.as_os_str().to_owned(),
            parent: DirectoryIdentity::read(folder)?,
            temporary: temporary.to_owned(),
            directory,
            identity: open_file_identity(copy.file())?,
            created: creation_time(copy.file())?,
            original: file_facts_of(source)?,
            source_created: creation_time(source)?,
            mode: file_mode_of(source)?,
        })
    }

    /// The final path beneath the working tree, in its original spelling.
    pub(super) fn relative(&self) -> PathBuf {
        PathBuf::from(&self.relative)
    }

    fn parent_of(&self, folders: &SelectedFolders) -> io::Result<(HeldFolder, PathBuf)> {
        folders.verify()?;
        let relative = Path::new(&self.relative);
        if !is_checkout_path(relative)
            || !is_regular_write_stage(&self.temporary)
            || relative.file_name() == Some(self.temporary.as_ref())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let project = &folders.paths.working_tree;
        let folder = project.join(relative.parent().ok_or(io::ErrorKind::InvalidInput)?);
        let parent = HeldFolder::open_stored(project, &folder)?;
        parent.require_identity(&folder, self.parent)?;
        Ok((parent, folder))
    }

    /// Return true only for positive evidence of publication. A different file under
    /// either name is never ours. Fail if a live copy still holds its reservation.
    pub(super) fn settle(&self, folders: &SelectedFolders) -> io::Result<bool> {
        let (parent, folder) = self.parent_of(folders)?;
        let name = Path::new(&self.temporary);
        if let Some(temporary) = entry_identity(&folder.join(name)).none_if_missing()?
            && temporary.identity == self.directory.map_or(self.identity, |stage| stage.identity)
        {
            // A file number can be reused, even for another empty file. No
            // continuous hold survives a restart, so require generation evidence.
            if folders.identities.workspace.is_ambiguous()
                || folders.identities.project.is_ambiguous()
                || self.parent.is_ambiguous()
                || self.created.is_none()
                || self.source_created.is_none()
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            parent.retire_copy_while(&folder, name, self.directory, |file, facts| {
                if facts.identity != self.identity || creation_time(file)? != self.created {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                self.verify_contents(folders, file, facts)?;
                self.parent_of(folders)?;
                Ok(())
            })?;
        }
        self.published(folders)
    }

    // Both a successful rename and a recovered publication need proof of
    // the file that is actually visible in the project.
    fn published(&self, folders: &SelectedFolders) -> io::Result<bool> {
        let (parent, folder) = self.parent_of(folders)?;
        let target = self.relative();
        let name = Path::new(target.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        let Some(entry) = entry_identity(&folder.join(name)).none_if_missing()? else {
            return Ok(false);
        };
        if entry.identity != self.identity {
            return Ok(false);
        }
        let (file, facts) = parent
            .open_isolated_file(&folder, name)?
            .ok_or(io::ErrorKind::NotFound)?;
        if facts.identity != self.identity
            || creation_time(&file)? != self.created
            || facts.size != self.original.size
            || file_mode_of(&file)? != self.mode
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.verify_contents(folders, &file, facts)?;
        self.parent_of(folders)?;
        if entry_identity(&folder.join(name))?.identity != facts.identity {
            return Err(io::ErrorKind::InvalidData.into());
        }
        parent.flush(&folder)?;
        Ok(true)
    }

    // An edit in place keeps both file number and birth time. Require the
    // recorded source and every byte up to the point the copy reached.
    fn verify_contents(
        &self,
        folders: &SelectedFolders,
        mut copy: &File,
        facts: FileFacts,
    ) -> io::Result<()> {
        if facts.size > self.original.size {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let relative = self.relative();
        let mut source = verify_source(folders, &relative, self.original)?;
        if creation_time(&source)? != self.source_created {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut from = [0; 8192];
        let mut to = [0; 8192];
        let mut remaining = facts.size;
        while remaining > 0 {
            let size = remaining.min(from.len() as u64);
            let count = usize::try_from(size).expect("a slice of the buffer");
            source.read_exact(&mut from[..count])?;
            copy.read_exact(&mut to[..count])?;
            if from[..count] != to[..count] {
                return Err(io::ErrorKind::InvalidData.into());
            }
            remaining -= size;
        }
        verify_source(folders, &relative, self.original)?;
        if file_facts_of(copy)? != facts {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

fn creation_time(file: &File) -> io::Result<Option<SystemTime>> {
    match file.metadata()?.created() {
        Ok(time) => Ok(Some(time)),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(None),
        Err(error) => Err(error),
    }
}

fn verify_source(
    folders: &SelectedFolders,
    relative: &Path,
    expected: FileFacts,
) -> io::Result<File> {
    let root = &folders.paths.workspace_root;
    let path = root.join(relative.parent().ok_or(io::ErrorKind::InvalidInput)?);
    let name = Path::new(relative.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let parent = HeldFolder::open_stored(root, &path)?;
    let (file, facts) = parent
        .open_isolated_file(&path, name)?
        .ok_or(io::ErrorKind::NotFound)?;
    if facts != expected {
        return Err(io::ErrorKind::InvalidData.into());
    }
    folders.verify()?;
    Ok(file)
}

fn destination_folder(
    folders: &SelectedFolders,
    relative: &Path,
) -> io::Result<Option<HeldFolder>> {
    let root = &folders.paths.working_tree;
    let mut parent = HeldFolder::open_stored(root, root)?;
    parent.require_identity(root, folders.identities.project)?;
    let mut folder = root.to_owned();
    for name in relative.iter() {
        let child = folder.join(name);
        if entry_identity(&child).none_if_missing()?.is_none() {
            match parent.create_held_child(&folder, name) {
                Ok(created) => {
                    parent.flush(&folder)?;
                    parent = created;
                    folder = child;
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        if !entry_identity(&child)?.is_folder {
            return Ok(None);
        }
        parent = HeldFolder::open_stored(root, &child)?;
        folder = child;
    }
    parent.require_named_entry(&folder)?;
    Ok(Some(parent))
}
