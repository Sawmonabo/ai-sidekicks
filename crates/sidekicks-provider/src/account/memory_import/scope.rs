//! Match personal notes to an app folder in the same installation. A file can identify
//! a project in the registered set, but cannot introduce a path to read or grant.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead as _, BufReader, Read as _, Seek as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_platforms::{real_path, wsl};
use sidekicks_std::file::tree_copy::EntryCopy;
use sidekicks_store::data_folder::{agent_memory_folder, project_memory_folder};
use sidekicks_workspace::project::records::AttachedProjectRoot;
use sidekicks_workspace::wsl::distribution_place;

use super::{FolderChain, Note, copy_store, folder_name, is_note};
use crate::driver::ProviderDescriptor;
use crate::driver::agent_run::memory::agent_memory_key;
use crate::driver::contract::account::{
    MemoryImportStore, MemoryImportTarget, ProjectSessionHeader,
};
use crate::wsl::GuestHome;

/// The provider's app notes for this attached project in its installation. Only the
/// registration can name the project. The account and the provider's file names cannot.
pub fn project_notes(
    data: &Path,
    descriptor: &ProviderDescriptor,
    place: Option<&WslPlace>,
    project: ProjectId,
) -> PathBuf {
    let installation = place.map_or_else(
        || "native".to_owned(),
        |place| {
            blake3::hash(place.distro.as_str().as_bytes())
                .to_hex()
                .to_string()
        },
    );
    project_memory_folder(data)
        .join(descriptor.id)
        .join(installation)
        .join(project.text().as_str())
}

/// Each installation receives only its own project roots. A key with more than one
/// registered owner cannot identify a unique destination.
#[derive(Serialize, Deserialize)]
pub struct ImportSelection {
    pub(super) stores: Vec<MemoryImportStore>,
    place: Option<WslPlace>,
    projects: BTreeMap<String, Option<ProjectId>>,
    completed: BTreeSet<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct ImportReport {
    pub(super) copied: u64,
    pub(super) completed: BTreeSet<String>,
    pub(super) unassigned: bool,
    pub(super) repeated: bool,
}

pub(super) struct StoreCopy<'a> {
    pub(super) descriptor: &'static ProviderDescriptor,
    pub(super) source: &'a Path,
    pub(super) shared: &'a Path,
    pub(super) selection: &'a ImportSelection,
    pub(super) verify: &'a dyn Fn() -> io::Result<()>,
    pub(super) publish: &'a mut dyn FnMut() -> io::Result<()>,
    pub(super) report: &'a mut ImportReport,
}

impl ImportSelection {
    pub(super) fn new(
        guest: Option<&GuestHome>,
        roots: &[AttachedProjectRoot],
        completed: &BTreeSet<String>,
        stores: Vec<MemoryImportStore>,
    ) -> io::Result<Self> {
        let place = guest.map(|guest| guest.place.clone());
        let mut projects = BTreeMap::new();
        if stores
            .iter()
            .any(|store| !matches!(store.target, MemoryImportTarget::AgentNotes))
        {
            for root in roots {
                if distribution_place(root.place.as_ref()) != place.as_ref() {
                    continue;
                }
                let path = root
                    .canonical_root
                    .to_str()
                    .ok_or(io::ErrorKind::InvalidData)?;
                let key = if let Some(location) = wsl::distribution_of(&root.canonical_root) {
                    if !place.as_ref().is_some_and(|place| {
                        place.distro.as_str().eq_ignore_ascii_case(&location.distro)
                    }) {
                        continue;
                    }
                    location.linux_path
                } else {
                    path.to_owned()
                };
                projects
                    .entry(key)
                    .and_modify(|owner| *owner = None)
                    .or_insert(Some(root.project_id));
            }
        }
        Ok(Self {
            stores,
            place,
            projects,
            completed: completed.clone(),
        })
    }
}

impl ImportReport {
    pub(super) fn include(&mut self, other: Self) -> io::Result<()> {
        self.copied = self
            .copied
            .checked_add(other.copied)
            .ok_or(io::ErrorKind::InvalidData)?;
        self.completed.extend(other.completed);
        self.unassigned |= other.unassigned;
        self.repeated |= other.repeated;
        Ok(())
    }
}

impl StoreCopy<'_> {
    pub(super) fn copy(&mut self, target: &MemoryImportTarget) -> io::Result<()> {
        let memory = match target {
            MemoryImportTarget::ProjectSummaries {
                summaries,
                header,
                optional_field,
                ..
            } => {
                return self.summaries(folder_name(summaries)?, header, optional_field);
            }
            MemoryImportTarget::Projects { memory, sessions } => {
                Some((folder_name(memory)?, sessions))
            }
            MemoryImportTarget::AgentNotes => None,
        };
        for entry in fs::read_dir(self.source)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                if memory.is_none() || entry.file_type()?.is_symlink() {
                    self.report.unassigned = true;
                }
                continue;
            }
            (self.verify)()?;
            let key = entry.file_name();
            let key = key.to_str().ok_or(io::ErrorKind::InvalidData)?;
            let source = match memory {
                Some((memory, _)) => entry.path().join(memory),
                None => entry.path(),
            };
            let Some(held) = FolderChain::open(self.source, &source, false)? else {
                continue;
            };
            let destination = if let Some((_, sessions)) = memory {
                let Some(project) = self.project_of_sessions(&held, sessions)? else {
                    self.report.unassigned = true;
                    continue;
                };
                self.project(project)
            } else {
                if agent_memory_key(key) != key {
                    self.report.unassigned = true;
                    continue;
                }
                agent_memory_folder(self.shared).join(key)
            };
            if let Some(scope) = self.pending(&source, &destination)? {
                let report = copy_store(
                    &source,
                    self.shared,
                    &destination,
                    &|| {
                        (self.verify)()?;
                        held.verify()
                    },
                    self.publish,
                )?;
                if !report.unassigned {
                    self.report.completed.insert(scope);
                }
                self.report.include(report)?;
            }
        }
        Ok(())
    }

    fn project(&self, project: ProjectId) -> PathBuf {
        project_notes(
            self.shared,
            self.descriptor,
            self.selection.place.as_ref(),
            project,
        )
    }

    // Match only an already registered path, never a path supplied by the file.
    fn registered_project(&self, cwd: &str) -> Option<ProjectId> {
        let (registered, owner) = self.selection.projects.get_key_value(cwd)?;
        let root = Path::new(registered);
        if !root.is_absolute()
            || !real_path(root)
                .is_ok_and(|path| path.as_os_str() == root.as_os_str() && path.is_dir())
        {
            return None;
        }
        *owner
    }

    // A provider directory key can represent multiple unrelated paths. Each surviving
    // session beside the notes must corroborate the same attached project. An absent,
    // malformed or ambiguous origin leaves that folder available for a later import.
    fn project_of_sessions(
        &self,
        held: &FolderChain,
        extension: &str,
    ) -> io::Result<Option<ProjectId>> {
        let [_, (folder, parent), _] = held.folders.as_slice() else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let mut owner = None;
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            if entry.path().extension().is_none_or(|ext| ext != extension) {
                continue;
            }
            (self.verify)()?;
            held.verify()?;
            let name = entry.file_name();
            let (file, facts) = parent
                .open_isolated_file(folder, Path::new(&name))?
                .ok_or(io::ErrorKind::NotFound)?;
            // The initial metadata can follow a small preamble. Stop at the first cwd,
            // never seek through history or materialize messages, titles or prompts.
            let mut prefix = BufReader::new(&file).take(128 * 1024);
            let mut row = Vec::new();
            let project = loop {
                row.clear();
                if prefix.read_until(b'\n', &mut row)? == 0 || row.last() != Some(&b'\n') {
                    return Ok(None);
                }
                let Ok(header) = serde_json::from_slice::<ProjectSessionHeader>(&row) else {
                    return Ok(None);
                };
                if let Some(directory) = header.cwd {
                    break directory
                        .to_str()
                        .and_then(|cwd| self.registered_project(cwd));
                }
            };
            if project.is_none() || owner.is_some() && owner != project {
                return Ok(None);
            }
            if sidekicks_platforms::file_facts_of(&file)? != facts
                || sidekicks_platforms::entry_identity(&entry.path())?.identity != facts.identity
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            owner = project;
        }
        held.verify()?;
        Ok(owner)
    }

    // Only a successful whole attempt commits these keys. A failed attempt is safe to
    // retry, since every publication is create-only.
    fn pending(&mut self, source: &Path, destination: &Path) -> io::Result<Option<String>> {
        let mut digest = blake3::Hasher::new();
        for part in [
            self.descriptor.id,
            self.selection
                .place
                .as_ref()
                .map_or("", |place| place.distro.as_str()),
            source.to_str().ok_or(io::ErrorKind::InvalidData)?,
            destination
                .strip_prefix(self.shared)
                .map_err(io::Error::other)?
                .to_str()
                .ok_or(io::ErrorKind::InvalidData)?,
        ] {
            digest.update(part.as_bytes());
            digest.update(&[0]);
        }
        let key = digest.finalize().to_hex().to_string();
        if self.selection.completed.contains(&key) {
            self.report.repeated = true;
            return Ok(None);
        }
        Ok(Some(key))
    }

    fn summaries(
        &mut self,
        folder: &str,
        header: &[String],
        optional_field: &str,
    ) -> io::Result<()> {
        let source = self.source.join(folder);
        // A store-wide summary can combine unrelated projects. Never copy it into any
        // project or describe that source as wholly imported.
        for entry in fs::read_dir(self.source)? {
            let entry = entry?;
            if entry.path() != source {
                self.report.unassigned = true;
            }
        }
        let Some(held) = FolderChain::open(self.source, &source, false)? else {
            return Ok(());
        };
        let (_, parent) = held.folders.last().expect("the source folder is held");
        let store = self.source.file_name().ok_or(io::ErrorKind::InvalidData)?;
        for entry in fs::read_dir(&source)? {
            let entry = entry?;
            let path = entry.path();
            if !is_note(&path) {
                self.report.unassigned = true;
                continue;
            }
            (self.verify)()?;
            held.verify()?;
            let name = entry.file_name();
            let (mut file, facts) = parent
                .open_isolated_file(&source, Path::new(&name))?
                .ok_or(io::ErrorKind::NotFound)?;
            let Some(cwd) = read_summary_origin(&mut file, header, optional_field)? else {
                self.report.unassigned = true;
                continue;
            };
            let Some(project) = self.registered_project(&cwd) else {
                self.report.unassigned = true;
                continue;
            };
            let destination = self.project(project).join(store).join(folder);
            let Some(scope) = self.pending(&source, &destination)? else {
                continue;
            };
            let note = Note {
                path: &path,
                file,
                facts,
            };
            let verify = || {
                (self.verify)()?;
                held.verify()
            };
            if matches!(
                note.copy(self.shared, &destination.join(name), &verify, self.publish)?,
                EntryCopy::Copied
            ) {
                self.report.copied += 1;
            }
            self.report.completed.insert(scope);
        }
        Ok(())
    }
}

// Consume the provider's ordered header through its blank line. Leave the selected file
// at the body. A path in a heading is metadata only and is never opened.
fn read_summary_origin(
    file: &mut fs::File,
    header: &[String],
    optional_field: &str,
) -> io::Result<Option<String>> {
    let mut input = BufReader::new(&mut *file).take(128 * 1024);
    let mut line = String::new();
    for key in header {
        line.clear();
        input.read_line(&mut line)?;
        if !line.ends_with('\n') || !line.starts_with(&format!("{key}: ")) {
            return Ok(None);
        }
    }
    let Some((_, cwd)) = line.trim_end_matches(['\r', '\n']).split_once(": ") else {
        return Ok(None);
    };
    let cwd = cwd.to_owned();
    line.clear();
    input.read_line(&mut line)?;
    if line.starts_with(&format!("{optional_field}: ")) {
        line.clear();
        input.read_line(&mut line)?;
    }
    if !matches!(line.as_str(), "\n" | "\r\n") {
        return Ok(None);
    }
    let offset = input.into_inner().stream_position()?;
    file.seek(io::SeekFrom::Start(offset))?;
    Ok(Some(cwd))
}
