//! Copies of the person's instructions, hooks and ordered rules. Codex reads
//! these from its own home. The private receipt can name only these slots, never
//! an arbitrary path, and records the staged identity before publishing a copy.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, Permissions};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_platforms::wsl::process_path;
use sidekicks_platforms::{
    ConditionalWrite, DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, PathRules,
    file_facts_of, open_file_identity, write_file_atomically_while,
};
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::service_log::provider_home_key;
use sidekicks_std::file::atomic_write::write_and_flush_while;
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use sidekicks_std::missing_entry::MissingEntry;
use tokio_util::sync::CancellationToken;

use crate::config_read::CODEX_CONFIG_FILE_NAME;
use crate::rules::{CODEX_RULES_FOLDER, list_rule_files};
use crate::service::supervisor::CodexService;

pub(crate) mod generation;
pub(crate) mod legacy;

const INSTRUCTIONS: [&str; 2] = ["AGENTS.override.md", "AGENTS.md"];
const RECEIPT: &str = ".sidekicks-personal-files.json";
const RECEIPT_LIMIT: usize = 128 * 1024;
// Bound the number of files held through publication and the aggregate input.
// An over-budget read cannot remove or truncate the previous selection.
const RULE_LIMIT: usize = 256;
/// Native user-layer JSON hook declarations.
pub(crate) const HOOKS_FILE: &str = "hooks.json";
// Keep the provider's fixed filenames separate from its ordered rules.
const HOOKS_SLOT: usize = INSTRUCTIONS.len() + RULE_LIMIT;
const RULE_SLOTS: std::ops::Range<usize> = INSTRUCTIONS.len()..HOOKS_SLOT;
/// Total personal file budget, also the maximum single edit.
pub(crate) const CONTENT_LIMIT: usize = 16 * 1024 * 1024;

/// Watch the original entries, including creation of a missing override.
pub(crate) fn watch_paths(home: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    INSTRUCTIONS
        .into_iter()
        .chain([CODEX_RULES_FOLDER, HOOKS_FILE])
        .map(|name| home.join(name))
}

/// Original and managed paths in the provider's own spelling.
pub(crate) struct FileHomes {
    /// The managed directory Codex actually reads.
    pub(crate) account: PathBuf,
    /// The original home of the same launch.
    pub(crate) personal: PathBuf,
    paths: PathRules,
    data: PathBuf,
}

impl FileHomes {
    /// Bind reporting to the same user layer as publication.
    pub(crate) fn selected(service: &CodexService) -> Option<Self> {
        let personal = service.launch_personal_home();
        super::managed(service, &personal).then(|| Self {
            account: PathBuf::from(process_path(&service.home().codex_home)),
            personal: PathBuf::from(process_path(&personal)),
            paths: if service.dependencies().guest.is_some() {
                PathRules::Posix
            } else {
                PathRules::NATIVE
            },
            data: service.dependencies().guest.as_ref().map_or_else(
                || service.dependencies().data_folder.clone(),
                |guest| guest.data.clone(),
            ),
        })
    }

    /// Only replace direct instruction entries. A project's file can have
    /// the same name. Preserve the guest's separators on a Windows host.
    pub(crate) fn instruction_source(&self, path: &str) -> Option<String> {
        INSTRUCTIONS
            .into_iter()
            .find(|entry| self.paths.join(&self.account.to_string_lossy(), entry) == path)
            .map(|entry| self.paths.join(&self.personal.to_string_lossy(), entry))
    }

    /// Identify only one of the two direct user hook sources on the published disk.
    pub(crate) fn hook_file(&self, account_path: &str) -> Option<&'static str> {
        [HOOKS_FILE, CODEX_CONFIG_FILE_NAME]
            .into_iter()
            .find(|name| self.paths.join(&self.account.to_string_lossy(), name) == account_path)
    }

    /// Keep guest paths in the guest's spelling on the Windows host.
    pub(crate) fn hook_path(&self, home: &Path, name: &str) -> String {
        self.paths.join(&home.to_string_lossy(), name)
    }

    /// Only a service's enabled user layer can acquire this source.
    pub(crate) fn original_rules(&self) -> OriginalRules {
        OriginalRules {
            data: self.data.clone(),
            home: self.personal.clone(),
        }
    }
}

/// The original folder identified by the login which selected this user layer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct OriginalRules {
    data: PathBuf,
    /// Home whose rule entries the person can open or revoke.
    pub(crate) home: PathBuf,
}

/// The logical source and the filename under which Codex evaluates this rule.
pub(crate) struct OriginalRule {
    /// The account filename for native sorting.
    pub(crate) name: PathBuf,
    /// Logical source name in the original home.
    pub(crate) path: PathBuf,
    /// Selected rule entry, after resolving the personal home.
    pub(crate) selected: PathBuf,
    /// Exact personal rule text.
    pub(crate) text: String,
    /// This original is still subject to Codex's one-time prefix cleanup.
    pub(crate) legacy: bool,
}

impl OriginalRules {
    /// Keep each original in the position of its account copy, including
    /// beside any rules that Codex itself saved in the account.
    pub(crate) async fn read(&self) -> io::Result<Vec<OriginalRule>> {
        let root = super::Preferences::selected_root(&self.data, &self.home).await?;
        let selected = self.home.clone();
        read_within_ceiling(&self.home, move |_| {
            let source = Source::read(root, false)?;
            source.verify(&selected, false)?;
            let mut entries = Vec::new();
            for (slot, (path, file)) in source.files {
                let original = selected
                    .join(CODEX_RULES_FOLDER)
                    .join(path.file_name().ok_or_else(changed)?);
                let text = String::from_utf8(file.bytes).map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, error.utf8_error())
                })?;
                entries.push(OriginalRule {
                    legacy: source.legacy == Some(slot),
                    selected: path,
                    name: name(slot),
                    path: original,
                    text,
                });
            }
            Ok(entries)
        })
        .await
    }
}

fn changed() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

// The first two slots are fixed by Codex. Numeric rule names retain the
// provider's source order independently of the account's own default.rules.
fn name(slot: usize) -> PathBuf {
    if let Some(entry) = INSTRUCTIONS.get(slot) {
        PathBuf::from(entry)
    } else if slot == HOOKS_SLOT {
        PathBuf::from(HOOKS_FILE)
    } else {
        PathBuf::from(format!("sidekicks-personal-{slot:04}.rules"))
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CopyProof {
    parent: EntryIdentity,
    identity: EntryIdentity,
    digest: [u8; 32],
}

impl CopyProof {
    fn new(parent: EntryIdentity, identity: EntryIdentity, bytes: &[u8]) -> Self {
        Self {
            parent,
            identity,
            digest: *blake3::hash(bytes).as_bytes(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Copies {
    account: DirectoryIdentity,
    files: BTreeMap<usize, CopyProof>,
    instruction_home: Option<String>,
    // A crash on either side of a rename can leave exactly one unconfirmed
    // publication. Only its old entry or this exact staged file can match.
    publishing: Option<(usize, CopyProof)>,
}

struct Receipt<'a> {
    parent: &'a HeldFolder,
    path: PathBuf,
    original: Option<FileSnapshot>,
    copies: Copies,
}

impl<'a> Receipt<'a> {
    fn read(parent: &'a HeldFolder, home: &Path) -> io::Result<Self> {
        let path = home.join(RECEIPT);
        let original = FileSnapshot::read_isolated_checked(parent, &path, RECEIPT_LIMIT, |file| {
            parent.verify_record_target(home, Path::new(RECEIPT), Some(file))
        })?;
        let copies: Copies = match &original {
            Some(file) => serde_json::from_slice(&file.bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            None => Copies {
                account: DirectoryIdentity::read(home)?,
                files: BTreeMap::new(),
                instruction_home: None,
                publishing: None,
            },
        };
        parent.require_identity(home, copies.account)?;
        if copies.slots().iter().any(|slot| *slot > HOOKS_SLOT) {
            return Err(changed());
        }
        Ok(Self {
            parent,
            path,
            original,
            copies,
        })
    }

    fn save(&mut self, check: &impl Fn() -> io::Result<()>) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.copies).map_err(io::Error::other)?;
        if bytes.len() > RECEIPT_LIMIT {
            return Err(changed());
        }
        let original = self.original.as_ref();
        let current = || match original {
            Some(file) => file.matches_isolated(self.parent, &self.path),
            None => Ok(true),
        };
        let saved = write_and_flush_while(
            &self.path,
            &bytes,
            self.parent,
            ConditionalWrite::Private(original.map(FileSnapshot::file)),
            current,
            || check().is_ok(),
        )
        .map_err(io::Error::other)?
        .ok_or_else(changed)?;
        self.original = Some(saved);
        Ok(())
    }
}

impl Copies {
    fn slots(&self) -> BTreeSet<usize> {
        self.files
            .keys()
            .copied()
            .chain(self.publishing.as_ref().map(|(slot, _)| *slot))
            .collect()
    }

    fn verify(
        &self,
        slot: usize,
        parent: &HeldFolder,
        file: &FileSnapshot,
    ) -> io::Result<CopyProof> {
        let actual = CopyProof::new(
            parent.identity()?,
            open_file_identity(file.file())?,
            &file.bytes,
        );
        if self.files.get(&slot) == Some(&actual)
            || self
                .publishing
                .as_ref()
                .is_some_and(|(key, proof)| *key == slot && proof == &actual)
        {
            Ok(actual)
        } else {
            Err(changed())
        }
    }
}

/// The reader needs the same evidence as the writer. An unexpected entry
/// cannot be hidden from the listing or exposed as the person's original.
pub(crate) fn copied_rules(home: &Path) -> io::Result<BTreeSet<PathBuf>> {
    let Some(parent) = HeldFolder::open(home).none_if_missing()? else {
        return Ok(BTreeSet::new());
    };
    let receipt = Receipt::read(&parent, home)?;
    let mut copied = BTreeSet::new();
    let rules = home.join(CODEX_RULES_FOLDER);
    if let Some(dir) = HeldFolder::open_stored(home, &rules).none_if_missing()? {
        for slot in receipt
            .copies
            .slots()
            .into_iter()
            .filter(|slot| RULE_SLOTS.contains(slot))
        {
            let path = rules.join(name(slot));
            // A withdrawn publication may have left several generations'
            // slots on disk. Verify each bounded body and release it here.
            if let Some(file) = FileSnapshot::read_isolated(&dir, &path, CONTENT_LIMIT)? {
                receipt.copies.verify(slot, &dir, &file)?;
                copied.insert(path);
            }
        }
    }
    Ok(copied)
}

// Native precedence stops at the first nonblank readable file. Only a failed
// selection with no fallback can retain a previous result from the same home.
enum Instructions {
    Selected(usize, PathBuf, FileSnapshot),
    Absent,
    Failed,
}

fn instructions(home: &HeldFolder, root: &Path) -> Instructions {
    let mut result = Instructions::Absent;
    for (slot, name) in INSTRUCTIONS.iter().enumerate() {
        let path = root.join(name);
        match std::fs::symlink_metadata(&path).none_if_missing() {
            Ok(None) => continue,
            Ok(Some(entry)) if !entry.is_file() && !entry.is_symlink() => continue,
            _ => {}
        }
        match FileSnapshot::read_isolated(home, &path, CONTENT_LIMIT) {
            Ok(Some(file)) if !String::from_utf8_lossy(&file.bytes).trim().is_empty() => {
                return Instructions::Selected(slot, path, file);
            }
            Ok(_) => {}
            Err(_) => result = Instructions::Failed,
        }
    }
    result
}

struct Source {
    retain_instructions: bool,
    legacy: Option<usize>,
    root: PathBuf,
    home: Option<HeldFolder>,
    rules: Option<HeldFolder>,
    files: BTreeMap<usize, (PathBuf, FileSnapshot)>,
}

impl Source {
    fn read(root: PathBuf, include_home_files: bool) -> io::Result<Self> {
        let home = HeldFolder::open(&root).none_if_missing()?;
        let mut files = BTreeMap::new();
        let mut remaining = CONTENT_LIMIT;
        let mut rules = None;
        let mut retain_instructions = false;

        if let Some(parent) = &home {
            parent.require_named_entry(&root)?;
            if include_home_files {
                match instructions(parent, &root) {
                    Instructions::Selected(slot, path, file) => {
                        remaining -= file.bytes.len();
                        files.insert(slot, (path, file));
                    }
                    Instructions::Failed => retain_instructions = true,
                    Instructions::Absent => {}
                }
                let path = root.join(HOOKS_FILE);
                if let Some(file) = FileSnapshot::read_isolated(parent, &path, remaining)? {
                    remaining -= file.bytes.len();
                    files.insert(HOOKS_SLOT, (path, file));
                }
            }
            let folder = root.join(CODEX_RULES_FOLDER);
            rules = HeldFolder::open_stored(&root, &folder).none_if_missing()?;
            if let Some(dir) = &rules {
                let paths = list_rule_files(&folder, RULE_LIMIT)?;
                for (index, path) in paths.into_iter().enumerate() {
                    let file =
                        FileSnapshot::read_isolated(dir, &path, remaining)?.ok_or_else(changed)?;
                    remaining -= file.bytes.len();
                    files.insert(index + INSTRUCTIONS.len(), (path, file));
                }
            }
        }
        let mut source = Self {
            root,
            retain_instructions,
            legacy: None,
            home,
            rules,
            files,
        };
        source.legacy = source.legacy_slot()?;
        Ok(source)
    }

    // On a case-insensitive volume Codex's literal default.rules can
    // select a differently spelled name. Match the actual entry it opens.
    fn legacy_slot(&self) -> io::Result<Option<usize>> {
        let Some(dir) = &self.rules else {
            return Ok(None);
        };
        if !legacy::pending(&self.root)? {
            return Ok(None);
        }
        let folder = self.root.join(CODEX_RULES_FOLDER);
        let name = Path::new("default.rules");
        if !std::fs::symlink_metadata(folder.join(name))
            .none_if_missing()?
            .is_some_and(|file| file.is_file())
        {
            return Ok(None);
        }
        let (default, _) = dir.open_isolated_file(&folder, name)?.ok_or_else(changed)?;
        let identity = open_file_identity(&default)?;
        for (slot, (_, file)) in self.files.range(RULE_SLOTS) {
            if open_file_identity(file.file())? == identity {
                return Ok(Some(*slot));
            }
        }
        Ok(None)
    }

    fn verify(&self, personal: &Path, include_home_files: bool) -> io::Result<()> {
        self.check_root(personal)?;
        if let Some(home) = &self.home
            && include_home_files
        {
            let matches = match instructions(home, &self.root) {
                Instructions::Selected(slot, _, _) => self.files.contains_key(&slot),
                Instructions::Absent => {
                    !self.retain_instructions
                        && self.files.range(..INSTRUCTIONS.len()).next().is_none()
                }
                Instructions::Failed => self.retain_instructions,
            };
            if !matches
                || (!self.files.contains_key(&HOOKS_SLOT)
                    && home
                        .open_isolated_file(&self.root, HOOKS_FILE.as_ref())?
                        .is_some())
            {
                return Err(changed());
            }
        }
        if self.legacy_slot()? != self.legacy {
            return Err(changed());
        }
        for slot in self.files.keys() {
            self.check_slot(*slot)?;
        }
        Ok(())
    }

    fn check_root(&self, personal: &Path) -> io::Result<()> {
        if UpdateSource::profile_location(personal)? != self.root {
            return Err(changed());
        }
        let Some(home) = &self.home else {
            if self.root.try_exists()? {
                return Err(changed());
            }
            return Ok(());
        };
        home.require_named_entry(&self.root)?;
        let folder = self.root.join(CODEX_RULES_FOLDER);
        if let Some(rules) = &self.rules {
            rules.require_named_entry(&folder)?;
            if list_rule_files(&folder, RULE_LIMIT)?
                .iter()
                .ne(self.files.range(RULE_SLOTS).map(|(_, (path, _))| path))
            {
                return Err(changed());
            }
        } else if folder.try_exists()? {
            return Err(changed());
        }
        Ok(())
    }

    fn check_slot(&self, slot: usize) -> io::Result<()> {
        if let Some((path, file)) = self.files.get(&slot) {
            let folder = if RULE_SLOTS.contains(&slot) {
                &self.rules
            } else {
                &self.home
            };
            if !file.matches_isolated(folder.as_ref().ok_or_else(changed)?, path)? {
                return Err(changed());
            }
        }
        Ok(())
    }
}

// Keep identity and access through preflight, without accumulating the old
// bodies of an interrupted installation. The receipt already holds their digests.
struct Previous {
    file: File,
    facts: FileFacts,
    permissions: Permissions,
}

impl Previous {
    fn hold(snapshot: FileSnapshot) -> io::Result<Self> {
        Ok(Self {
            file: snapshot.file().try_clone()?,
            facts: file_facts_of(snapshot.file())?,
            permissions: snapshot.permissions,
        })
    }

    fn reopen(
        &self,
        folder: &HeldFolder,
        path: &Path,
        copies: &Copies,
        slot: usize,
    ) -> io::Result<FileSnapshot> {
        let current =
            FileSnapshot::read_isolated(folder, path, CONTENT_LIMIT)?.ok_or_else(changed)?;
        copies.verify(slot, folder, &current)?;
        if self.permissions != current.permissions || file_facts_of(&self.file)? != self.facts {
            return Err(changed());
        }
        Ok(current)
    }
}

struct Change<'a> {
    slot: usize,
    path: PathBuf,
    original: Option<Previous>,
    source: Option<&'a [u8]>,
}

impl Change<'_> {
    // Always install the selected instruction before retiring its predecessor.
    // For rules, free obsolete and shrinking slots before any slot grows.
    fn order(&self) -> (bool, bool) {
        if self.slot < INSTRUCTIONS.len() {
            return (false, self.source.is_none());
        }
        let old_size = self.original.as_ref().map_or(0, |file| file.facts.size);
        (
            true,
            self.source
                .is_some_and(|bytes| bytes.len() as u64 > old_size),
        )
    }

    fn apply(
        self,
        folder: &HeldFolder,
        receipt: &mut Receipt<'_>,
        check: impl Fn() -> io::Result<()>,
    ) -> io::Result<()> {
        let Self {
            slot,
            path,
            original,
            source,
        } = self;
        let directory = path.parent().ok_or_else(changed)?;
        let original = original
            .map(|prior| prior.reopen(folder, &path, &receipt.copies, slot))
            .transpose()?;
        let current = || match &original {
            Some(file) => file.matches_isolated(folder, &path),
            None => Ok(true),
        };
        let ready = || {
            folder.require_named_entry(directory)?;
            check()
        };
        ready()?;
        if let Some(bytes) = source {
            let destination = match original.as_ref() {
                Some(file) => ConditionalWrite::Replace(file.file()),
                None => ConditionalWrite::Create(0o600),
            };
            let mut refusal = None;
            let parent = folder.identity()?;
            let published = write_file_atomically_while(
                &path,
                bytes,
                folder,
                destination,
                current,
                |identity| {
                    receipt.copies.publishing =
                        Some((slot, CopyProof::new(parent, identity, bytes)));
                    if let Err(error) = receipt.save(&ready) {
                        refusal = Some(error);
                        return false;
                    }
                    ready().is_ok()
                },
            )
            .map_err(io::Error::other)?;
            if let Some(error) = refusal {
                return Err(error);
            }
            let identity = published.ok_or_else(changed)?;
            receipt.copies.publishing = None;
            receipt
                .copies
                .files
                .insert(slot, CopyProof::new(parent, identity, bytes));
        } else if let Some(file) = &original {
            let name = path.file_name().ok_or_else(changed)?;
            if !folder.remove_regular_file_while(directory, Path::new(name), file.file(), || {
                ready()?;
                current()
            })? {
                return Err(changed());
            }
            receipt.copies.files.remove(&slot);
        }
        folder.flush(directory)
    }
}

fn publish(
    home: &Path,
    parent: &HeldFolder,
    source: &Source,
    personal: &Path,
    check: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    check()?;
    let mut receipt = Receipt::read(parent, home)?;
    let instruction_home = provider_home_key(&source.root);
    let same_home = receipt.copies.instruction_home.as_ref() == Some(&instruction_home);
    let keep = source.retain_instructions && same_home;
    if keep
        && receipt
            .copies
            .publishing
            .as_ref()
            .is_some_and(|(slot, _)| *slot < INSTRUCTIONS.len())
    {
        // An unrelated pending rule cannot invalidate good instructions.
        // An interrupted instruction change needs a fresh source decision.
        return Err(changed());
    }
    let mut slots = receipt.copies.slots();
    slots.extend(0..INSTRUCTIONS.len());
    slots.extend(source.files.keys().copied());
    let rules = home.join(CODEX_RULES_FOLDER);
    let rule_parent = if slots.range(RULE_SLOTS).next().is_some() {
        HeldFolder::open_stored(home, &rules).none_if_missing()?
    } else {
        None
    };
    let masked = source
        .legacy
        .and_then(|slot| source.files.get(&slot))
        .map(|(_, file)| std::str::from_utf8(&file.bytes).map(legacy::masked))
        .transpose()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut changes = Vec::new();
    let mut remaining = CONTENT_LIMIT;
    let mut dirty = receipt.copies.publishing.is_some();
    // Inspect every destination before changing any. Never take over an
    // account file merely because its name or even its bytes happen to match.
    for slot in slots {
        let (folder, directory) = if RULE_SLOTS.contains(&slot) {
            (rule_parent.as_ref(), rules.as_path())
        } else {
            (Some(parent), home)
        };
        let path = directory.join(name(slot));
        let original = if let Some(folder) = folder {
            FileSnapshot::read_isolated(folder, &path, CONTENT_LIMIT)?
        } else {
            None
        };
        if let (Some(folder), Some(file)) = (folder, &original) {
            let proof = receipt.copies.verify(slot, folder, file)?;
            receipt.copies.files.insert(slot, proof);
        } else {
            dirty |= receipt.copies.files.remove(&slot).is_some();
        }
        let previous = original.as_ref().map(|file| file.bytes.as_slice());
        let input = source.files.get(&slot).map(|(_, file)| {
            if Some(slot) == source.legacy
                && let Some(masked) = &masked
            {
                masked.as_bytes()
            } else {
                file.bytes.as_slice()
            }
        });
        // Charge exactly the projected generation, including retained
        // instructions, unchanged files and the filtered default rule.
        let retain = keep && slot < INSTRUCTIONS.len();
        let projected = if retain { previous } else { input };
        remaining = remaining
            .checked_sub(projected.map_or(0, <[u8]>::len))
            .ok_or(io::ErrorKind::FileTooLarge)?;
        if previous != projected {
            changes.push(Change {
                slot,
                path,
                original: original.map(Previous::hold).transpose()?,
                source: input,
            });
        }
    }
    receipt.copies.publishing = None;
    dirty |= !changes.is_empty()
        || (!same_home && source.files.range(..INSTRUCTIONS.len()).next().is_some());
    // Never attribute an interrupted installation to the previous source.
    if !same_home {
        receipt.copies.instruction_home = None;
    }
    let rule_parent = if rule_parent.is_none()
        && changes
            .iter()
            .any(|change| RULE_SLOTS.contains(&change.slot))
    {
        check()?;
        Some(parent.create_held_private_child(home, CODEX_RULES_FOLDER.as_ref())?)
    } else {
        rule_parent
    };
    changes.sort_by_key(Change::order);
    for change in changes {
        let slot = change.slot;
        if slot >= INSTRUCTIONS.len() && receipt.copies.instruction_home.is_none() {
            // The next staged entry also records the completed instruction
            // selection, even if the rule or hook file never lands.
            receipt.copies.instruction_home = Some(instruction_home.clone());
        }
        let folder = if RULE_SLOTS.contains(&slot) {
            rule_parent.as_ref().ok_or_else(changed)?
        } else {
            parent
        };
        change.apply(folder, &mut receipt, || {
            source.check_slot(slot)?;
            check()
        })?;
    }
    let verified = || {
        source.verify(personal, true)?;
        check()
    };
    if dirty {
        receipt.copies.instruction_home = Some(instruction_home);
        receipt.save(&verified)?;
    }
    verified()
}

/// Evidence from the disk that published the copy. The JSON itself stays there.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct HookFiles {
    /// Original home in the provider's canonical spelling.
    pub(crate) root: PathBuf,
    /// Change detection only. A file digest is never a provider approval.
    pub(crate) json: Option<[u8; 32]>,
}

/// Read and publish on the selected disk, never sending the person's file
/// contents to another place. A cancelled call withdraws pending writes.
pub(super) async fn transfer<F>(
    data: &Path,
    personal: &Path,
    home: &Path,
    parent: HeldFolder,
    verify: F,
) -> io::Result<(HeldFolder, F, HookFiles)>
where
    F: Fn(&HeldFolder, &Path) -> io::Result<()> + Send + 'static,
{
    // The disk owner also serializes guest workers which outlive a withdrawn
    // host request. A new transfer cannot finish while an older one can write.
    let disk = generation::disk_access(generation::DISK.write(home.to_owned())).await?;
    let root = super::Preferences::selected_root(data, personal).await?;
    let selected = personal.to_owned();
    let source = read_within_ceiling(personal, move |_| Source::read(root, true)).await?;
    let home = home.to_owned();
    let cancelled = CancellationToken::new();
    let _withdraw = cancelled.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        let _disk = disk;
        publish(&home, &parent, &source, &selected, || {
            source.check_root(&selected)?;
            verify(&parent, &home)?;
            if cancelled.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(())
        })?;
        let json = source
            .files
            .get(&HOOKS_SLOT)
            .map(|(_, file)| *blake3::hash(&file.bytes).as_bytes());
        Ok((
            parent,
            verify,
            HookFiles {
                root: source.root,
                json,
            },
        ))
    })
    .await
    .map_err(io::Error::other)?
}
