//! Authority comes from a staged entry and the original debugger origin. A page may
//! name children of a picked folder, never an ancestor, another pick or a host path.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_platforms::{HeldFolder, rename_without_replacing};
use tokio_util::sync::CancellationToken;

use super::Context;
use crate::cdp::Result;
use crate::input_owner::Owner;
use crate::pages::Refusal;
use crate::saves::clean_name;
use crate::screencast::DeviceInput;

mod writer;

#[derive(Default)]
pub(super) struct Staging {
    roots: HashMap<u32, Root>,
    next: u32,
    writers: HashMap<(String, u32), writer::Writer>,
}

struct Root {
    origin: String,
    device: DeviceInput,
    folder: HeldFolder,
    path: PathBuf,
    directory: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Location {
    root: u32,
    path: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum Change {
    Create {
        directory: bool,
    },
    Remove {
        recursive: bool,
    },
    Move {
        destination: Option<Vec<String>>,
        name: String,
    },
    Begin {
        writer: u32,
        keep: bool,
    },
    Write {
        writer: u32,
        position: u64,
        data: String,
    },
    Truncate {
        writer: u32,
        size: u64,
    },
    Abort {
        writer: u32,
    },
    Close {
        writer: Option<u32>,
    },
}

struct Entry {
    parent: HeldFolder,
    path: PathBuf,
}

struct Finished {
    device: DeviceInput,
    path: PathBuf,
    relative: Option<PathBuf>,
}

impl Context {
    pub(super) async fn register(
        &self,
        owner: &Arc<Owner>,
        device: &DeviceInput,
        paths: Vec<PathBuf>,
        directory: bool,
    ) -> Result<Vec<u32>> {
        let device = device.clone();
        let origin = self.origin.clone();
        let roots = tokio::task::spawn_blocking(move || {
            paths
                .into_iter()
                .map(|path| {
                    let folder = HeldFolder::open(path.parent().ok_or(Refusal::FilePath)?)?;
                    let root = Root {
                        folder,
                        path,
                        directory,
                        device: device.clone(),
                        origin: origin.clone(),
                    };
                    root.entry(&[])?.check(directory)?;
                    Ok(root)
                })
                .collect::<Result<Vec<_>>>()
        })
        .await??;
        let mut staging = owner.pickers.disk.lock().await;
        if self.cancel.is_cancelled() {
            return Err(Refusal::NoPage.into());
        }
        let mut ids = Vec::with_capacity(roots.len());
        for root in roots {
            staging.next = staging.next.checked_add(1).ok_or(Refusal::FilePath)?;
            let id = staging.next;
            staging.roots.insert(id, root);
            ids.push(id);
        }
        Ok(ids)
    }

    pub(super) async fn edit(
        &self,
        owner: &Arc<Owner>,
        location: Location,
        change: Change,
    ) -> Result<Value> {
        let mut staging = Arc::clone(&owner.pickers.disk).lock_owned().await;
        let origin = self.origin.clone();
        let headless = owner.pickers.headless();
        let unique = self.unique.clone();
        let cancel = self.cancel.clone();
        let page = Arc::clone(owner);
        let (_hold, finished) = tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(Refusal::NoPage.into());
            }
            let root = staging
                .roots
                .get(&location.root)
                .filter(|root| root.origin == origin)
                .ok_or(Refusal::FilePath)?;
            let entry = root.entry(&location.path)?;
            let result = staging.apply(&entry, headless, &unique, cancel, &location, change);
            if let Err(error) = &result
                && error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::StorageFull)
                && let Some(root) = staging.roots.get(&location.root)
            {
                page.files.canceled(
                    &root.device,
                    entry.name()?.to_str().ok_or(Refusal::FilePath)?,
                );
            }
            Ok::<_, sidekicks_workflow::engine::ports::PortError>((staging, result?))
        })
        .await??;
        // Snapshot the just-finished file before any later close can replace its contents.
        if let Some(file) = finished {
            owner
                .files
                .saved(&file.device, &file.path, file.relative.as_deref())
                .await?;
        }
        Ok(Value::Bool(true))
    }
}

impl Staging {
    pub(super) fn handles(&self, origin: &str) -> Value {
        json!(
            self.roots
                .iter()
                .filter_map(|(id, root)| (root.origin == origin).then_some(id))
                .collect::<Vec<_>>()
        )
    }

    pub(super) fn withdraw(&mut self, ids: &[u32]) {
        for id in ids {
            self.roots.remove(id);
        }
    }

    pub(super) fn discard_closed(&mut self) {
        self.writers
            .retain(|_, writer| !writer.cancel.is_cancelled());
    }

    pub(super) fn clear(&mut self) -> HashSet<String> {
        self.writers.clear();
        self.roots.drain().map(|(_, root)| root.origin).collect()
    }

    fn apply(
        &mut self,
        entry: &Entry,
        headless: bool,
        context: &str,
        cancel: CancellationToken,
        location: &Location,
        change: Change,
    ) -> Result<Option<Finished>> {
        let root = self
            .roots
            .get_mut(&location.root)
            .ok_or(Refusal::FilePath)?;
        if !headless && !matches!(change, Change::Close { writer: None }) {
            return Err(Refusal::FilePath.into());
        }
        let key = |writer| (context.to_owned(), writer);
        let take = |writers: &mut HashMap<_, writer::Writer>, writer| {
            writers
                .remove(&key(writer))
                .filter(|w| w.path == entry.path)
                .ok_or(Refusal::FilePath)
        };
        match change {
            Change::Create { directory } => {
                if location.path.is_empty() {
                    return Err(Refusal::FilePath.into());
                }
                entry.create(directory)?;
            }
            Change::Remove { recursive } => entry.remove(recursive)?,
            Change::Move { destination, name } => {
                entry.move_to(root, destination, name)?;
            }
            Change::Begin { writer, keep } => {
                self.discard_closed();
                if self.writers.len() >= super::MAX_CALLS || self.writers.contains_key(&key(writer))
                {
                    return Err(Refusal::FilePath.into());
                }
                self.writers
                    .insert(key(writer), writer::Writer::begin(entry, keep, cancel)?);
            }
            Change::Write {
                writer,
                position,
                data,
            } => {
                let mut active = take(&mut self.writers, writer)?;
                active.write(position, &data)?;
                self.writers.insert(key(writer), active);
            }
            Change::Truncate { writer, size } => {
                let active = take(&mut self.writers, writer)?;
                active.truncate(size)?;
                self.writers.insert(key(writer), active);
            }
            Change::Abort { writer } => {
                take(&mut self.writers, writer)?;
            }
            Change::Close { writer } => {
                if headless {
                    take(&mut self.writers, writer.ok_or(Refusal::FilePath)?)?.publish(entry)?;
                }
                entry.check(false)?;
                let relative = root
                    .directory
                    .then(|| entry.path.strip_prefix(&root.path).map(Path::to_owned))
                    .transpose()?;
                return Ok(Some(Finished {
                    path: entry.path.clone(),
                    device: root.device.clone(),
                    relative,
                }));
            }
        }
        Ok(None)
    }
}

impl Root {
    fn entry(&self, parts: &[String]) -> Result<Entry> {
        let parent = self.path.parent().ok_or(Refusal::FilePath)?;
        self.folder.require_named_entry(parent)?;
        let mut path = self.path.clone();
        for part in parts {
            if !self.directory {
                return Err(Refusal::FilePath.into());
            }
            path.push(component(part)?);
        }
        let folder = HeldFolder::open_stored(parent, path.parent().ok_or(Refusal::FilePath)?)?;
        self.folder.require_named_entry(parent)?;
        Ok(Entry {
            parent: folder,
            path,
        })
    }
}

impl Entry {
    fn name(&self) -> Result<&Path> {
        Ok(Path::new(self.path.file_name().ok_or(Refusal::FilePath)?))
    }

    fn parent(&self) -> Result<&Path> {
        self.path.parent().ok_or_else(|| Refusal::FilePath.into())
    }

    fn file(&self) -> Result<File> {
        let (file, _) = self
            .parent
            .open_isolated_file(self.parent()?, self.name()?)?
            .ok_or(Refusal::FilePath)?;
        Ok(file)
    }

    fn directory(&self) -> Result<HeldFolder> {
        Ok(HeldFolder::open_stored(self.parent()?, &self.path)?)
    }

    fn check(&self, directory: bool) -> Result<()> {
        if directory {
            self.directory()?;
        } else {
            self.file()?;
        }
        Ok(())
    }

    fn create(&self, directory: bool) -> Result<()> {
        if directory {
            if self.directory().is_err() {
                self.parent
                    .create_private_child(self.parent()?, self.name()?.as_os_str())?;
            }
        } else if self
            .parent
            .open_isolated_file(self.parent()?, self.name()?)?
            .is_none()
        {
            self.parent
                .create_empty_child(self.parent()?, self.name()?)?;
        }
        self.check(directory)
    }

    fn remove(&self, recursive: bool) -> Result<()> {
        if let Ok(directory) = self.directory() {
            if recursive {
                directory.remove_tree(&self.path, None)?;
            } else {
                directory.remove_empty(&self.path)?;
            }
        } else if !self.parent.remove_regular_file_while(
            self.parent()?,
            self.name()?,
            &self.file()?,
            || Ok(true),
        )? {
            return Err(Refusal::FilePath.into());
        }
        Ok(())
    }

    fn move_to(
        &self,
        root: &mut Root,
        destination: Option<Vec<String>>,
        name: String,
    ) -> Result<()> {
        let target = match destination {
            Some(mut parts) => {
                parts.push(name);
                root.entry(&parts)?
            }
            None => Entry {
                parent: HeldFolder::open(self.parent()?)?,
                path: self.parent()?.join(component(&name)?),
            },
        };
        self.parent.require_named_entry(self.parent()?)?;
        target.parent.require_named_entry(target.parent()?)?;
        if let Ok(directory) = self.directory() {
            rename_without_replacing(&self.path, &target.path)?;
            directory.require_named_entry(&target.path)?;
        } else {
            let original = self.file()?;
            if self.parent()? == target.parent()? {
                self.parent.rename_regular_file_while(
                    self.parent()?,
                    self.name()?,
                    &original,
                    target.name()?,
                    || Ok(()),
                )?;
            } else {
                rename_without_replacing(&self.path, &target.path)?;
                if sidekicks_platforms::file_facts_of(&original)?.identity
                    != sidekicks_platforms::file_facts_of(&target.file()?)?.identity
                {
                    return Err(Refusal::FilePath.into());
                }
            }
        }
        if root.path == self.path {
            root.path = target.path;
        }
        Ok(())
    }
}

fn component(name: &str) -> Result<&Path> {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name.contains(['/', '\\', ':', '\0'])
        || clean_name(name) != name
    {
        return Err(Refusal::FilePath.into());
    }
    Ok(Path::new(name))
}
