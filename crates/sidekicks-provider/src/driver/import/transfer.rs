//! A driver exchanges only checked conversation records. Destination names, identities,
//! account bindings and installation readings stay on the receiving computer.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::place::{Place, PlacedPath};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{
    DirectoryIdentity, FileFacts, HeldFolder, HeldTemporary, file_facts_of, file_mode_of,
};
use sidekicks_std::file::checked_file_digest;
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};
use sidekicks_workspace::wsl::{distribution_place, placed_path};
use uuid::Uuid;

use crate::account::read_folder::ReadFolder;
use crate::driver::contract::error::DriverError;
use crate::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use crate::output_validation::{CLI_VERSION_SEMVER_MAX_LEN, is_canonical_semver};

/// Bound both the received inventory and one local traversal.
pub const MAX_NATIVE_FILES: usize = 16_384;
/// Limit applies to the expanded contents of a single provider record file.
pub const MAX_NATIVE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// A source binding from the local runtime store. No launch data crosses the link.
pub struct NativeSource {
    /// The account recorded on the selected leg.
    pub account: ProviderAccountId,
    /// The original execution environment.
    pub place: Option<Place>,
    /// Local driver data identifying the conversation store.
    pub runtime_metadata: Map<String, Value>,
    /// The precise resume handle of the selected branch.
    pub native: String,
}

/// Locally approved inputs for a fresh destination binding.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NativeTarget {
    /// Account selected on the receiving machine.
    pub account: ProviderAccountId,
    /// Execution environment for the new owner.
    pub place: Option<Place>,
    /// Working folder in daemon spelling.
    pub directory: PathBuf,
    /// The new owner, independent of the provider's native identity.
    pub session_id: SessionId,
}

/// Driver-local record names are identifiers only. The transfer uses numbered files.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeHistory {
    provider: ProviderId,
    version: String,
    /// The source's primary conversation.
    pub original: Uuid,
    /// Driver-specific keys in order, primary record first.
    pub records: Vec<String>,
}

/// A local receipt saved before cutover. Never accept this structure from a peer.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PreparedHistory {
    /// The handle the new binding resumes.
    pub native: String,
    /// The selected account's home in provider spelling.
    pub home: PlacedPath,
    /// The destination used to recheck placement on activation.
    pub target: NativeTarget,
    directory: DirectoryIdentity,
    files: Vec<Publication>,
    /// The local version reading to persist with the new leg.
    pub spawned_version: SpawnedVersionBindingCarriers,
    /// Recovery metadata rebuilt by the destination driver.
    pub runtime_metadata: Map<String, Value>,
    /// Original to local conversation references, including the provider's helper threads.
    pub references: BTreeMap<String, String>,
    /// Driver-owned evidence to compare against the published provider projection.
    pub replay: BTreeMap<String, String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Publication {
    relative: PathBuf,
    digest: String,
}

/// Each root belongs to one operation and provider leg. Aborting before activation
/// requires only the operation owner's ordinary removal of its private staging.
pub trait ConversationTransfer: Send + Sync {
    /// Freeze native records after the caller has closed admission. Refuse unstable history.
    fn capture(
        &self,
        source: NativeSource,
        root: PathBuf,
    ) -> BoxFuture<'_, Result<NativeHistory, DriverError>>;

    /// Verify and rebind received records in private staging. Refuse incompatible histories.
    fn prepare(
        &self,
        history: NativeHistory,
        target: NativeTarget,
        root: PathBuf,
    ) -> BoxFuture<'_, Result<PreparedHistory, DriverError>>;

    /// Publish only after durable cutover. On retry, accept only the exact prepared bytes.
    fn activate(
        &self,
        prepared: PreparedHistory,
        root: PathBuf,
    ) -> BoxFuture<'_, Result<PlacedPath, DriverError>>;
}

/// Isolated input, held through the transformation and checked again before publication.
pub struct NativeFile {
    parent: HeldFolder,
    directory: PathBuf,
    name: PathBuf,
    input: File,
    facts: FileFacts,
}

impl NativeHistory {
    /// Bind a complete ordered inventory to the provider build that read it.
    pub fn new(
        provider: ProviderId,
        build: &SpawnedVersionBindingCarriers,
        original: Uuid,
        records: Vec<String>,
    ) -> io::Result<Self> {
        let history = Self {
            provider,
            version: build
                .cli_version
                .parsed_version
                .clone()
                .ok_or(io::ErrorKind::InvalidData)?,
            original,
            records,
        };
        history.check(&history.provider, build)?;
        Ok(history)
    }

    /// Check both format provenance and the bounded inventory before interpreting keys.
    pub fn check(
        &self,
        provider: &ProviderId,
        build: &SpawnedVersionBindingCarriers,
    ) -> io::Result<()> {
        // Each driver checks the native format and required capabilities.
        // Both bindings must still name real builds.
        if &self.provider != provider
            || build.cli_version.parsed_version.is_none()
            || self.version.len() > CLI_VERSION_SEMVER_MAX_LEN
            || !is_canonical_semver(&self.version)
            || self.records.is_empty()
            || self.records.len() > MAX_NATIVE_FILES
            || self
                .records
                .iter()
                .any(|name| name.is_empty() || name.len() > 512)
            || self.records.iter().collect::<HashSet<_>>().len() != self.records.len()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Files consumed by the operation's ordinary checked file inventory.
    pub fn files(&self, root: &Path) -> Vec<PathBuf> {
        (0..self.records.len())
            .map(|index| root.join(record_name(index)))
            .collect()
    }

    /// Capture one provider file. Repeating a capture must yield the exact same bytes.
    pub fn capture_file(
        root: &Path,
        index: usize,
        write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        write_once(root, &record_name(index), write)
    }

    /// Reopen one file from the operation's isolated inventory.
    pub fn read_file(root: &Path, index: usize) -> io::Result<NativeFile> {
        NativeFile::open(root, &root.join(record_name(index)))
    }
}

impl NativeTarget {
    /// Refuse a working folder outside the requested execution environment.
    pub fn working_folder(&self) -> io::Result<String> {
        let path = placed_path(&self.directory).map_err(io::Error::other)?;
        if path.place.as_ref() != distribution_place(self.place.as_ref())
            || !self.directory.is_absolute()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(path.path.as_str().to_owned())
    }

    /// Mint identities on the destination. Keep them stable across interrupted preparations.
    pub fn identities(root: &Path, count: usize) -> io::Result<Vec<Uuid>> {
        if !(1..=MAX_NATIVE_FILES).contains(&count) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let name = Path::new("native-identities");
        let folder = HeldFolder::open_stored(root, root)?;
        if folder.open_isolated_file(root, name)?.is_none() {
            write_once(root, name, |writer| {
                for _ in 0..count {
                    writer.write_all(mint_uuid_v7().as_bytes())?;
                }
                Ok(())
            })?;
        }
        let input = NativeFile::open(root, &root.join(name))?;
        if input.facts.size != (count * 16) as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut ids = Vec::with_capacity(count);
        let mut seen = HashSet::new();
        let mut file = input.reader();
        for _ in 0..count {
            let mut bytes = [0; 16];
            file.read_exact(&mut bytes)?;
            let id = Uuid::from_bytes(bytes);
            if id.get_version_num() != 7 || !seen.insert(id) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            ids.push(id);
        }
        input.verify()?;
        Ok(ids)
    }
}

impl PreparedHistory {
    /// Capture the destination's own build and store. An absent or replaced home fails.
    pub fn new(
        target: NativeTarget,
        home: &Path,
        native: Uuid,
        build: SpawnedVersionBindingCarriers,
        metadata: Map<String, Value>,
    ) -> io::Result<Self> {
        let directory = DirectoryIdentity::read(home)?;
        HeldFolder::open_stored(home, home)?.require_identity(home, directory)?;
        let home = placed_path(home).map_err(io::Error::other)?;
        if home.place.as_ref() != distribution_place(target.place.as_ref()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            spawned_version: build,
            target,
            home,
            native: native.to_string(),
            runtime_metadata: metadata,
            directory,
            files: Vec::new(),
            references: BTreeMap::new(),
            replay: BTreeMap::new(),
        })
    }

    /// Map only the references whose provider scope changed during preparation.
    pub fn native_reference(&self, source: &str) -> Option<&str> {
        self.references.get(source).map(String::as_str)
    }

    /// Write a local transformation and remember its complete digest. Return the path
    /// for the driver's ordinary history reader. The first entry is published last.
    pub fn stage(
        &mut self,
        root: &Path,
        relative: PathBuf,
        write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<PathBuf> {
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
            || self.files.len() >= MAX_NATIVE_FILES
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let home = sidekicks_platforms::wsl::host_path(
            self.home.place.as_ref(),
            Path::new(self.home.path.as_str()),
        );
        let target = CopyRoot::open(&home)?;
        target
            .folder(&home)?
            .require_identity(&home, self.directory)?;
        if target.source_if_present(&home.join(&relative))?.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let name = prepared_name(self.files.len());
        write_once(root, &name, write)?;
        let path = root.join(name);
        let digest = NativeFile::open(root, &path)?.digest()?;
        self.files.push(Publication { relative, digest });
        Ok(path)
    }

    /// Check a local staged record again before activating it.
    pub fn staged_file(&self, root: &Path, index: usize) -> io::Result<NativeFile> {
        if index >= self.files.len() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        NativeFile::open(root, &root.join(prepared_name(index)))
    }

    /// Let an isolated local provider reader check the exact staged records before
    /// handover. This transient folder belongs to the caller and is never a binding.
    pub fn preview(&self, root: &Path, folder: &ReadFolder) -> io::Result<()> {
        let selection = folder.selection();
        selection.verify_entry()?;
        let home = selection.host_path();
        let directory = DirectoryIdentity::read(home)?;
        selection.held()?.require_identity(home, directory)?;
        self.copy_files(root, home, directory)?;
        selection.verify_entry()
    }

    /// Publish only the prepared files to the reselected account. Preserve any conflicting
    /// entry. Every retry rechecks already published files, including the primary transcript.
    pub fn publish(
        &self,
        root: &Path,
        home: &Path,
        build: &SpawnedVersionBindingCarriers,
    ) -> io::Result<()> {
        if self.spawned_version != *build
            || self.home != placed_path(home).map_err(io::Error::other)?
            || self.files.is_empty()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.copy_files(root, home, self.directory)
    }

    fn copy_files(&self, root: &Path, home: &Path, owner: DirectoryIdentity) -> io::Result<()> {
        let selected = HeldFolder::open_stored(home, home)?;
        selected.require_identity(home, owner)?;
        let source = CopyRoot::open(root)?;
        let target = CopyRoot::open(home)?;
        for (index, file) in self.files.iter().enumerate().rev() {
            let input = root.join(prepared_name(index));
            let output = home.join(&file.relative);
            let directory = output.parent().ok_or(io::ErrorKind::InvalidData)?;
            let mut path = home.to_owned();
            for part in directory
                .strip_prefix(home)
                .map_err(io::Error::other)?
                .components()
            {
                let Component::Normal(name) = part else {
                    return Err(io::ErrorKind::InvalidInput.into());
                };
                let child = path.join(name);
                if target.folder_if_present(&child)?.is_none() {
                    let parent = target.folder(&path)?;
                    parent.create_held_private_child(&path, name)?;
                    parent.flush(&path)?;
                }
                path = child;
            }
            if target.source_if_present(&output)?.is_none() {
                let held = source.source(&input)?;
                let staged = NativeFile::open(root, &input)?;
                if staged.facts != held.facts() || staged.digest()? != file.digest {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                held.clone_or_copy(&target, &output, CopyPolicy::Private, || {
                    selected.require_identity(home, owner)?;
                    staged.verify()
                })?;
            }
            if NativeFile::open(home, &output)?.digest()? != file.digest {
                return Err(io::ErrorKind::InvalidData.into());
            }
            target.folder(directory)?.flush(directory)?;
        }
        selected.require_identity(home, owner)
    }
}

/// Source files observed during one capture. Multiple branches may read the same
/// ancestor, but every read must see the same underlying file.
pub struct NativeCapture<'a> {
    home: &'a Path,
    inputs: BTreeMap<PathBuf, FileFacts>,
}

impl<'a> NativeCapture<'a> {
    /// Begin tracking reads under the selected provider's home.
    pub fn new(home: &'a Path) -> Self {
        Self {
            home,
            inputs: BTreeMap::new(),
        }
    }

    /// Require a single-link regular file under the selected home, with no linked parent.
    pub fn open(&mut self, path: &Path) -> io::Result<NativeFile> {
        let file = NativeFile::open(self.home, path)?;
        if self
            .inputs
            .insert(path.to_owned(), file.facts)
            .is_some_and(|old| old != file.facts)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(file)
    }

    /// Recheck every input after the last record, without keeping all handles open.
    pub fn verify(self) -> io::Result<()> {
        for (path, facts) in self.inputs {
            if NativeFile::open(self.home, &path)?.facts != facts {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(())
    }
}

impl NativeFile {
    fn open(home: &Path, path: &Path) -> io::Result<Self> {
        let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?.to_owned();
        let name = PathBuf::from(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        let parent = HeldFolder::open_stored(home, &directory)?;
        let (input, facts) = parent
            .open_isolated_file(&directory, &name)?
            .ok_or(io::ErrorKind::NotFound)?;
        if facts.size > MAX_NATIVE_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            parent,
            directory,
            name,
            input,
            facts,
        })
    }

    /// The exact bytes selected when the record was opened.
    pub fn reader(&self) -> &File {
        &self.input
    }

    /// Refuse changes of name, contents or identity during a read.
    pub fn verify(&self) -> io::Result<()> {
        self.parent.require_named_entry(&self.directory)?;
        let (_, current) = self
            .parent
            .open_isolated_file(&self.directory, &self.name)?
            .ok_or(io::ErrorKind::NotFound)?;
        if current != self.facts || file_facts_of(&self.input)? != current {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn digest(&self) -> io::Result<String> {
        let digest = checked_file_digest(&self.input, self.facts, file_mode_of(&self.input)?)?
            .ok_or(io::ErrorKind::InvalidData)?;
        self.verify()?;
        Ok(digest)
    }
}

/// Visit complete native JSONL records with their exclusive byte ends. The visitor
/// can stop at a retained prefix without reading later conversation records.
pub fn visit_records(
    input: impl Read,
    max_line: usize,
    mut visit: impl FnMut(&[u8], u64) -> io::Result<bool>,
) -> io::Result<()> {
    let mut reader = BufReader::new(input);
    let mut bytes = Vec::new();
    let mut offset = 0;
    loop {
        bytes.clear();
        let read = reader
            .by_ref()
            .take(max_line as u64 + 1)
            .read_until(b'\n', &mut bytes)?;
        if read == 0 {
            return Ok(());
        }
        offset += read as u64;
        if bytes.pop() != Some(b'\n') || bytes.is_empty() || offset > MAX_NATIVE_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if !visit(&bytes, offset)? {
            return Ok(());
        }
    }
}

fn record_name(index: usize) -> PathBuf {
    PathBuf::from(format!("native-{index}"))
}

fn prepared_name(index: usize) -> PathBuf {
    PathBuf::from(format!("native-ready-{index}"))
}

fn write_once(
    root: &Path,
    name: &Path,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let parent = HeldFolder::open_stored(root, root)?;
    // A private temporary is write-only. On retry produce a digest directly and
    // compare it with the checked original without republishing or replacing it.
    if parent.open_isolated_file(root, name)?.is_some() {
        let current = NativeFile::open(root, &root.join(name))?;
        let mut existing = blake3::Hasher::new();
        let mut regenerated = blake3::Hasher::new();
        write(&mut regenerated)?;
        let count = io::copy(
            &mut current.reader().take(current.facts.size + 1),
            &mut existing,
        )?;
        if count != current.facts.size || existing.finalize() != regenerated.finalize() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        return current.verify();
    }
    let mut stage = HeldTemporary::create_private(&parent, root, || {
        PathBuf::from(format!(".native-{}", mint_uuid_v7()))
    })
    .map_err(io::Error::other)?;
    let mut output = BufWriter::new(stage.file());
    write(&mut output)?;
    output.flush()?;
    drop(output);
    stage.file().sync_all()?;
    stage.verify()?;
    if file_facts_of(stage.file())?.size > MAX_NATIVE_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    stage.publish_new_while(name, || parent.require_named_entry(root))?;
    parent.flush(root)?;
    stage.keep();
    Ok(())
}
