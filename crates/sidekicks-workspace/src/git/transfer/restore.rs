//! Materialize a separate checkout from selected Git blobs and literal working bytes.
//! Only local receipts, never names supplied in the portable inventory, authorize undo.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::{
    ConditionalWrite, DirectoryIdentity, FileFacts, HeldFolder, entry_identity, file_facts_of,
    file_mode_of,
};
use sidekicks_std::file::atomic_write::write_and_flush_while;
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};
use sidekicks_std::file::hashing_copy::copy_with_sha256;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::{
    Content, INDEX, Installation, Inventory, TransferError, WorkingFile, WorkspacePayload,
    destination_head, files, objects,
};
use crate::git::process::{GIT_OUTPUT_MAX_BYTES, GitRunner};
use crate::git::turn_snapshot::command_capture::before_images::{BeforeImage, BeforeImages};
use crate::git::worktree::flush::FolderWrites;
use crate::git::worktree::kept_copy::saved_state::{lfs_object_path, lfs_store};
use crate::git::worktree::reads::read_tree_git_folder;
use crate::git::worktree::tree_records::INDEX_FILE_NAME;
use crate::git::worktree::tree_records::ownership::{RegisteredWorktree, link_facts};

mod chat;
mod copy;
mod journal;
mod stage;
use journal::Journal;
use stage::StagedFolder;

pub(super) const LFS_ROOT: &str = "workspace-lfs-root";
pub(super) const RECEIPT: &str = "workspace-receipt";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    target: PathBuf,
    root: DirectoryIdentity,
    inventory: Sha256Hex,
    files: BTreeMap<FilesystemPath, FileFacts>,
    directories: BTreeMap<PathBuf, DirectoryIdentity>,
    index: Option<(FileFacts, Sha256Hex)>,
    creating: Option<StagedFolder>,
    chat: Option<chat::Repository>,
    installing_index: Option<(copy::FileIdentity, Sha256Hex)>,
}

struct InstallationFiles {
    target: PathBuf,
    payload: WorkspacePayload,
    receipt_path: PathBuf,
    receipt: Receipt,
    journal: Journal,
    root: Arc<CopyRoot>,
}

// Losing the local receipt does not prove that the final rename never landed.
// Preserve the mount and remaining evidence if any entry occupies its name.
fn settle_unpublished_chat(payload: &WorkspacePayload, target: &Path) -> Result<(), TransferError> {
    let parent = target.parent().ok_or(TransferError::Invalid)?;
    let held = HeldFolder::open_stored(parent, parent)?;
    let require_absent = || {
        if entry_identity(target).none_if_missing()?.is_some() {
            return Err(TransferError::Conflict);
        }
        held.require_named_entry(parent)?;
        Ok(())
    };
    require_absent()?;
    stage::settle(payload, parent)?;
    held.flush(parent)?;
    require_absent()
}

fn checked_paths(inventory: &Inventory) -> Result<BTreeSet<FilesystemPath>, TransferError> {
    let mut seen = BTreeSet::new();
    for entry in &inventory.files {
        files::relative(&entry.path)?;
        if !seen.insert(entry.path.clone())
            || (inventory.head.is_none() && matches!(entry.content, Content::Deleted))
        {
            return Err(TransferError::Invalid);
        }
    }
    Ok(seen)
}

pub(super) async fn apply(
    git: &GitRunner,
    payload: &WorkspacePayload,
    target: &Path,
    action: Installation,
    abort: bool,
) -> Result<(), TransferError> {
    payload.check()?;
    let chat = matches!(&action, Installation::Chat);
    if abort && chat {
        // Registration precedes inventory validation. A rejected payload cannot
        // authorize cleanup, or prevent release of an unpublished reservation.
        let owner = payload.clone();
        let target = target.to_owned();
        let unpublished = tokio::task::spawn_blocking(move || {
            owner.check()?;
            let local = owner.path().parent().ok_or(TransferError::Invalid)?;
            if files::open(local, Path::new(RECEIPT))?.is_some() {
                return Ok::<_, TransferError>(false);
            }
            // With no receipt, only the private stage has authority to undo work.
            settle_unpublished_chat(&owner, &target)?;
            Ok(true)
        })
        .await??;
        if unpublished {
            return Ok(());
        }
    }
    let inventory = files::inventory(payload).await?;
    if inventory.head.is_none()
        && (inventory.execution.is_some()
            || inventory.pack.is_some()
            || inventory.excluded.is_some()
            || !inventory.lfs.is_empty())
    {
        return Err(TransferError::Invalid);
    }
    let (inventory, chat_paths) = if abort {
        (inventory, None)
    } else {
        let owner = payload.clone();
        let path = match &action {
            Installation::Objects(folder) => folder.clone(),
            _ => target.to_owned(),
        };
        tokio::task::spawn_blocking(move || {
            journal::preflight(&path, &inventory, &owner, chat)?;
            // A malformed chat cannot provide a valid listing for undo. Reject
            // it before even the unpublished repository is created.
            let paths = chat.then(|| checked_paths(&inventory)).transpose()?;
            Ok::<_, TransferError>((inventory, paths))
        })
        .await??
    };
    if matches!(action, Installation::Objects(_)) {
        if let Some(id) = &inventory.pack {
            objects::import(git, target, payload, id).await?;
        }
        return verify_objects(git, target, payload, &inventory).await;
    }
    let registered = match (&action, &inventory.head) {
        (Installation::Checkout(registered), Some(head)) => Some((registered.as_ref(), head)),
        (Installation::Folder | Installation::Chat, None) => None,
        _ => return Err(TransferError::Invalid),
    };
    let checkout = registered.is_some();
    let own_folder = !checkout;
    if !abort && let Some((owner, _)) = registered {
        let record = read_tree_git_folder(git, None, target).await?;
        owner.require_record(&record).await?;
        owner.registration.require_checkout(target)?;
        HeldFolder::open(&record)?.require_retirement_access(&record)?;
        HeldFolder::open(target)?.require_retirement_access(target)?;
    }
    let initialized = if chat && !abort {
        chat::Repository::prepare(git, payload, target).await?
    } else {
        None
    };
    let payload = payload.to_owned();
    let target = target.to_owned();
    let setup = tokio::task::spawn_blocking(move || {
        let setup = InstallationFiles::open(
            payload.clone(),
            target.clone(),
            own_folder,
            abort,
            chat,
            initialized,
        )?;
        // A stop before the receipt or a torn final journal entry leaves
        // the private reservation responsible for its unpublished folder.
        if chat && abort && setup.is_none() {
            settle_unpublished_chat(&payload, &target)?;
        } else {
            stage::settle(&payload, target.parent().ok_or(TransferError::Invalid)?)?;
        }
        Ok::<_, TransferError>(setup)
    })
    .await??;
    let Some(mut installation) = setup else {
        return Ok(());
    };
    copy::recover(git, &installation, registered.map(|(owner, _)| owner)).await?;
    let listing = if checkout {
        files::read(&installation.payload, INDEX).await?
    } else {
        Vec::new()
    };
    let mut index = objects::parse_index(&listing)?;
    let mut by_object: BTreeMap<GitObjectId, Vec<WorkingFile>> = BTreeMap::new();
    let mut literal = Vec::new();
    let seen = match chat_paths {
        Some(paths) => paths,
        None => checked_paths(&inventory)?,
    };
    for entry in inventory.files {
        if let Some(Some((object, _))) = index.remove(&entry.path) {
            by_object.entry(object).or_default().push(entry);
        } else if checkout && matches!(entry.content, Content::Deleted) {
            return Err(TransferError::Invalid);
        } else {
            literal.push(entry);
        }
    }
    if !index.is_empty()
        || installation
            .receipt
            .files
            .keys()
            .any(|path| !seen.contains(path))
    {
        return Err(TransferError::Invalid);
    }
    if abort {
        let mut entries = literal;
        entries.extend(by_object.into_values().flatten());
        let (mut installation, entries) = tokio::task::spawn_blocking(move || {
            installation.check_undo(&entries)?;
            Ok::<_, TransferError>((installation, entries))
        })
        .await??;
        if let Some((owner, head)) = registered {
            installation.index(git, owner, head, &listing, true).await?;
        }
        return tokio::task::spawn_blocking(move || installation.undo(own_folder, &entries))
            .await?;
    }
    let tree = installation.target.clone();
    let mut images =
        BeforeImages::in_checkout(git, None, &tree, by_object.keys().cloned().collect())
            .await
            .map_err(io::Error::other)?;
    while let Some(batch) = images.next_batch().await.map_err(io::Error::other)? {
        let entries: Vec<_> = batch
            .into_iter()
            .map(|(id, image)| {
                (
                    by_object
                        .remove(&id)
                        .expect("one answer per selected object"),
                    id,
                    image,
                )
            })
            .collect();
        installation = tokio::task::spawn_blocking(move || {
            installation.checkpoint(|files| {
                for (entries, id, image) in entries {
                    let blob = match &image {
                        BeforeImage::Read(bytes) => {
                            Some((files::hex(&Sha256::digest(bytes)), bytes.as_ref(), &id))
                        }
                        BeforeImage::OverBound { .. } => None,
                        BeforeImage::Missing => return Err(TransferError::Invalid),
                    };
                    for entry in entries {
                        files.restore(&entry, blob.as_ref())?;
                    }
                }
                Ok(())
            })
        })
        .await??;
    }
    let mut installation = tokio::task::spawn_blocking(move || {
        installation.checkpoint(|files| {
            for entry in literal {
                files.restore(&entry, None)?;
            }
            if let Some(relative) = inventory.execution {
                let execution = files.target.join(files::relative(&relative)?);
                files.ensure_directory(&execution)?;
            }
            files.verify(checkout || chat)?;
            Ok(())
        })
    })
    .await??;
    if chat {
        let source = super::CheckoutSource::bind_git(git, None, &installation.target).await?;
        source.verify_bound(git, None).await?;
    }
    if let Some((owner, head)) = registered {
        installation
            .index(git, owner, head, &listing, false)
            .await?;
    }
    Ok(())
}

// Persist the original existing ancestor before creating even the first
// LFS directory. This also covers configured stores outside the repository.
fn lfs_root(
    payload: &WorkspacePayload,
    store: &Path,
) -> Result<(PathBuf, Arc<CopyRoot>), TransferError> {
    payload.check()?;
    let local = payload.path().parent().ok_or(TransferError::Invalid)?;
    let held = HeldFolder::open(local)?;
    if let Some((file, facts)) = held.open_isolated_file(local, Path::new(LFS_ROOT))? {
        if facts.size > GIT_OUTPUT_MAX_BYTES as u64 {
            return Err(TransferError::Invalid);
        }
        let (saved, path, identity): (PathBuf, PathBuf, DirectoryIdentity) =
            serde_json::from_reader(io::BufReader::new(file.take(facts.size)))?;
        if saved != store || !store.starts_with(&path) {
            return Err(TransferError::Conflict);
        }
        let root = CopyRoot::open(&path)?;
        root.folder(&path)?.require_identity(&path, identity)?;
        return Ok((path, Arc::new(root)));
    }
    let (path, root) = FolderWrites::existing_ancestor(store)?;
    let identity = DirectoryIdentity::read(path)?;
    root.folder(path)?.require_identity(path, identity)?;
    write_record(
        payload,
        &local.join(LFS_ROOT),
        &held,
        &(store, path, identity),
        ConditionalWrite::Create(0o600),
    )?;
    Ok((path.to_owned(), root))
}

fn write_record(
    payload: &WorkspacePayload,
    path: &Path,
    held: &HeldFolder,
    value: &impl Serialize,
    publication: ConditionalWrite<'_>,
) -> Result<FileFacts, TransferError> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > GIT_OUTPUT_MAX_BYTES {
        return Err(TransferError::Unsupported);
    }
    payload.check()?;
    let snapshot = write_and_flush_while(
        path,
        &bytes,
        held,
        publication,
        || {
            payload.check()?;
            Ok(true)
        },
        || !payload.cancel.is_cancelled(),
    )
    .map_err(io::Error::other)?
    .ok_or(TransferError::Conflict)?;
    Ok(file_facts_of(snapshot.file())?)
}

async fn verify_objects(
    git: &GitRunner,
    target: &Path,
    payload: &WorkspacePayload,
    inventory: &Inventory,
) -> Result<(), TransferError> {
    let head = inventory.head.as_ref().ok_or(TransferError::Invalid)?;
    git.run(
        None,
        objects::command(
            target,
            &["cat-file", "-e", &format!("{}^{{commit}}", head.as_str())],
        ),
    )
    .await?;
    payload.check()?;
    let listing = files::read(payload, INDEX).await?;
    let mut blobs = objects::blobs(git, target, &objects::parse_index(&listing)?).await?;
    blobs.lfs.extend(
        objects::history_lfs(
            git,
            target,
            head,
            inventory.excluded.as_ref(),
            &payload.cancel,
        )
        .await?,
    );
    if !blobs.lfs.iter().eq(inventory.lfs.iter()) {
        return Err(TransferError::Invalid);
    }
    if blobs.lfs.is_empty() {
        return Ok(());
    }
    let store = lfs_store(git, target).await.map_err(io::Error::other)?;
    let owner = payload.clone();
    tokio::task::spawn_blocking(move || {
        let payload = owner.path();
        let from = CopyRoot::open(payload)?;
        let (boundary, root) = lfs_root(&owner, &store)?;
        let mut folders = FolderWrites::default();
        for id in blobs.lfs {
            owner.check()?;
            let destination = lfs_object_path(&store, id.as_str());
            let folder = destination.parent().ok_or(TransferError::Invalid)?;
            folders.ensure_chain(&root, &boundary, folder)?;
            if root.source_if_present(&destination)?.is_none() {
                let (body, facts) =
                    files::open(payload, Path::new(id.as_str()))?.ok_or(TransferError::Invalid)?;
                if files::digest_cancelable(body, facts, &owner.cancel)? != id {
                    return Err(TransferError::Invalid);
                }
                from.source(&payload.join(id.as_str()))?.clone_or_copy(
                    &root,
                    &destination,
                    CopyPolicy::Create,
                    || {
                        owner.check()?;
                        folders.check()
                    },
                )?;
            }
            let (file, facts) =
                files::open(folder, Path::new(id.as_str()))?.ok_or(TransferError::Invalid)?;
            if files::digest_cancelable(file, facts, &owner.cancel)? != id {
                return Err(TransferError::Invalid);
            }
        }
        folders.flush()?;
        Ok(())
    })
    .await?
}

impl InstallationFiles {
    fn open(
        payload: WorkspacePayload,
        target: PathBuf,
        own_folder: bool,
        abort: bool,
        managed: bool,
        initialized: Option<(StagedFolder, chat::Repository)>,
    ) -> Result<Option<Self>, TransferError> {
        payload.check()?;
        let local = payload.path().parent().ok_or(TransferError::Invalid)?;
        let receipt_path = local.join(RECEIPT);
        let (inventory, facts) = files::open(payload.path(), Path::new(super::INVENTORY))?
            .ok_or(TransferError::Invalid)?;
        let digest = files::digest_cancelable(inventory, facts, &payload.cancel)?;
        let staging = target.parent().ok_or(TransferError::Invalid)?;
        let mut receipt = if let Some((file, facts)) = files::open(local, Path::new(RECEIPT))? {
            if facts.size > GIT_OUTPUT_MAX_BYTES as u64 {
                return Err(TransferError::Invalid);
            }
            let receipt: Receipt =
                serde_json::from_reader(io::BufReader::new(file.take(facts.size)))?;
            if receipt.target != target
                || receipt.inventory != digest
                || receipt.chat.is_some() != managed
                || initialized.is_some()
            {
                return Err(TransferError::Conflict);
            }
            receipt
        } else {
            if abort {
                return Ok(None);
            }
            let (creating, chat) = match initialized {
                Some((stage, chat)) => (Some(stage), Some(chat)),
                None if managed => return Err(TransferError::Conflict),
                None if own_folder => (Some(StagedFolder::create(&payload, staging)?), None),
                None => (None, None),
            };
            let root = match &creating {
                Some(stage) => stage.identity,
                None => DirectoryIdentity::read(&target)?,
            };
            let receipt = Receipt {
                target: target.clone(),
                root,
                creating,
                chat,
                installing_index: None,
                inventory: digest,
                files: BTreeMap::new(),
                directories: BTreeMap::new(),
                index: None,
            };
            receipt.write(&receipt_path, &payload)?;
            receipt
        };
        if let Some(stage) = receipt.creating.take() {
            payload.check()?;
            if !stage.finish(staging, &target, abort, receipt.chat.as_ref())? {
                return Ok(None);
            }
            receipt.write(&receipt_path, &payload)?;
        }
        if abort && own_folder && CopyRoot::open_if_present(&target)?.is_none() {
            HeldFolder::open(staging)?.flush(staging)?;
            return Ok(None);
        }
        let root = Arc::new(CopyRoot::open(&target)?);
        root.folder(&target)?
            .require_identity(&target, receipt.root)?;
        let mut installation = Self {
            target,
            payload,
            receipt_path,
            receipt,
            journal: Journal::default(),
            root,
        };
        if !abort && let Some(chat) = &installation.receipt.chat {
            chat.verify(&installation.target)?;
        }
        installation.recover(abort)?;
        Ok(Some(installation))
    }

    async fn index(
        &mut self,
        git: &GitRunner,
        owner: &RegisteredWorktree,
        head: &GitObjectId,
        listing: &[u8],
        abort: bool,
    ) -> Result<(), TransferError> {
        if destination_head(git, None, &self.target).await? != *head {
            return Err(TransferError::Conflict);
        }
        let record = read_tree_git_folder(git, None, &self.target).await?;
        owner.require_record(&record).await?;
        owner.registration.require_checkout(&self.target)?;
        let path = record.join(INDEX_FILE_NAME);
        self.payload.check()?;
        let current = link_facts(&record, INDEX_FILE_NAME)?;
        if let Some((identity, digest)) = self.receipt.installing_index.take() {
            if let Some(facts) = current {
                let (file, opened) = files::open(&record, Path::new(INDEX_FILE_NAME))?
                    .ok_or(TransferError::Conflict)?;
                if facts != opened
                    || !identity.matches(&file, opened)?
                    || files::digest(file, facts)? != digest
                {
                    return Err(TransferError::Conflict);
                }
                self.receipt.index = Some((facts, digest));
            }
            HeldFolder::open(&record)?.flush(&record)?;
            self.receipt.write(&self.receipt_path, &self.payload)?;
        }
        // A retry can find either name of a retiring index, or neither after
        // unlink. Keep the prepared receipt identical to the durable checkpoint.
        if abort && let Some((facts, digest)) = &self.receipt.index {
            if current.is_some() && objects::index(git, &self.target).await? != listing {
                return Err(TransferError::Conflict);
            }
            owner.require_record(&record).await?;
            owner.registration.require_checkout(&self.target)?;
            self.payload.check()?;
            journal::remove_file(&CopyRoot::open(&record)?, &path, *facts, digest)?;
            return Ok(());
        }
        if current != self.receipt.index.as_ref().map(|(facts, _)| *facts) {
            return Err(TransferError::Conflict);
        }
        if current.is_none() {
            if abort {
                return Ok(());
            }
            // Build in private operation storage. Nothing inside the Git record can
            // be mistaken for a completed index until the atomic publication.
            let scratch =
                tempfile::tempdir_in(self.payload.path().parent().ok_or(TransferError::Invalid)?)?;
            let index = scratch.path().join(INDEX_FILE_NAME);
            objects::write_index(git, &self.target, &index, listing).await?;
            owner.require_record(&record).await?;
            owner.registration.require_checkout(&self.target)?;
            if let Err(error) = self.publish_index(&owner.common, &record, &index) {
                // A partial copy needs the original index for prefix verification.
                // The operation owns this scratch folder until cleanup.
                let _ = scratch.keep();
                return Err(error);
            }
            scratch.close()?;
        }
        if objects::index(git, &self.target).await? != listing {
            return Err(TransferError::Conflict);
        }
        Ok(())
    }

    fn publish_index(
        &mut self,
        staging: &Path,
        record: &Path,
        index: &Path,
    ) -> Result<(), TransferError> {
        let held = HeldFolder::open(record)?;
        let scratch = index.parent().ok_or(TransferError::Invalid)?;
        let (mut source, facts) =
            files::open(scratch, Path::new(INDEX_FILE_NAME))?.ok_or(TransferError::Conflict)?;
        let scratch_folder = HeldFolder::open(scratch)?;
        scratch_folder.flush_regular_file(scratch, Path::new(INDEX_FILE_NAME), facts.identity)?;
        scratch_folder.flush(scratch)?;
        let name = scratch.file_name().ok_or(TransferError::Invalid)?;
        let path = record.join(INDEX_FILE_NAME);
        let mode = held
            .creation_mode(0o600)?
            .ok_or(TransferError::Unsupported)?;
        let (saved, identity) = copy::Destination {
            staging,
            folder: &held,
            path: &path,
            mode,
        }
        .publish(
            &self.payload,
            copy::Source::Index(name.into(), facts),
            |output, identity| {
                let digest = copy_with_sha256(
                    &mut files::CheckedReader(&mut source, &self.payload.cancel),
                    output,
                    |_| {},
                )?;
                self.payload.check()?;
                if file_facts_of(&source)? != facts {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                self.receipt.installing_index = Some((identity, files::hex(&digest)));
                self.receipt
                    .write(&self.receipt_path, &self.payload)
                    .map_err(io::Error::other)
            },
            || self.payload.check(),
        )?;
        let (file, facts) =
            files::open(record, Path::new(INDEX_FILE_NAME))?.ok_or(TransferError::Conflict)?;
        if facts != saved || !identity.matches(&file, facts)? {
            return Err(TransferError::Conflict);
        }
        let (_, digest) = self
            .receipt
            .installing_index
            .take()
            .ok_or(TransferError::Conflict)?;
        self.receipt.index = Some((saved, digest));
        self.receipt.write(&self.receipt_path, &self.payload)
    }

    fn checkpoint(
        mut self,
        apply: impl FnOnce(&mut Self) -> Result<(), TransferError>,
    ) -> Result<Self, TransferError> {
        self.payload.check()?;
        apply(&mut self)?;
        self.commit()?;
        Ok(self)
    }

    fn restore(
        &mut self,
        entry: &WorkingFile,
        blob: Option<&(Sha256Hex, &[u8], &GitObjectId)>,
    ) -> Result<(), TransferError> {
        self.payload.check()?;
        let relative = files::relative(&entry.path)?;
        let existing = files::open(&self.target, relative)?;
        let Content::File {
            digest,
            permissions,
        } = &entry.content
        else {
            if existing.is_some() {
                return Err(TransferError::Conflict);
            }
            return Ok(());
        };
        let path = self.target.join(relative);
        let folder = path.parent().ok_or(TransferError::Invalid)?;
        let held = self.ensure_directory(folder)?;
        if *permissions > 0o777 || *permissions & 0o400 == 0 {
            return Err(TransferError::Invalid);
        }
        let mut mode = held
            .creation_mode(*permissions)?
            .ok_or(TransferError::Unsupported)?;
        if *permissions & 0o222 == 0 {
            mode &= !0o222;
        }
        if let Some((file, facts)) = existing {
            let owned = self.receipt.files.get(&entry.path);
            if owned != Some(&facts)
                || file_mode_of(&file)? != mode
                || files::digest_cancelable(file, facts, &self.payload.cancel)? != *digest
            {
                return Err(TransferError::Conflict);
            }
            return Ok(());
        }
        if self.receipt.files.contains_key(&entry.path) {
            return Err(TransferError::Conflict);
        }
        let staging = self.target.parent().ok_or(TransferError::Invalid)?;
        let blob = blob.filter(|(expected, _, _)| expected == digest);
        let source = match blob {
            Some((_, _, object)) => copy::Source::Blob((**object).clone()),
            None => copy::Source::Body(digest.clone()),
        };
        let (saved, identity) = copy::Destination {
            staging,
            folder: &held,
            path: &path,
            mode,
        }
        .publish(
            &self.payload,
            source,
            |output, identity| {
                let actual = if let Some((_, bytes, _)) = blob {
                    let mut input = files::CheckedReader(*bytes, &self.payload.cancel);
                    copy_with_sha256(&mut input, output, |_| {})?
                } else {
                    let (file, facts) =
                        files::open(self.payload.path(), Path::new(digest.as_str()))?
                            .ok_or(io::ErrorKind::NotFound)?;
                    copy_with_sha256(
                        &mut files::CheckedReader(file.take(facts.size), &self.payload.cancel),
                        output,
                        |_| {},
                    )?
                };
                if files::hex(&actual) != *digest {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                self.payload.check()?;
                let local = self
                    .receipt_path
                    .parent()
                    .ok_or(io::ErrorKind::InvalidInput)?;
                self.journal.file(local, &entry.path, identity, mode)
            },
            || {
                self.payload.check()?;
                self.root
                    .folder(&self.target)?
                    .require_identity(&self.target, self.receipt.root)
            },
        )?;
        let (file, facts) = files::open(&self.target, relative)?.ok_or(TransferError::Conflict)?;
        if saved != facts
            || !identity.matches(&file, facts)?
            || files::digest_cancelable(file, facts, &self.payload.cancel)? != *digest
        {
            return Err(TransferError::Conflict);
        }
        self.receipt.files.insert(entry.path.clone(), saved);
        Ok(())
    }

    fn verify(&self, checkout: bool) -> Result<(), TransferError> {
        self.root
            .folder(&self.target)?
            .require_identity(&self.target, self.receipt.root)?;
        for (name, facts) in &self.receipt.files {
            super::payload::canceled(&self.payload.cancel)?;
            let relative = files::relative(name)?;
            if files::open(&self.target, relative)?.is_none_or(|(_, current)| current != *facts) {
                return Err(TransferError::Conflict);
            }
        }
        for (name, identity) in &self.receipt.directories {
            self.root.folder(name)?.require_identity(name, *identity)?;
        }
        let mut pending = vec![self.target.clone()];
        while let Some(folder) = pending.pop() {
            super::payload::canceled(&self.payload.cancel)?;
            for item in self.root.folder(&folder)?.entry_names()? {
                let path = folder.join(item?);
                if checkout && path == self.target.join(crate::git::GIT_ENTRY_NAME) {
                    continue;
                }
                if let Some(identity) = self.receipt.directories.get(&path) {
                    self.root
                        .folder(&path)?
                        .require_identity(&path, *identity)?;
                    pending.push(path);
                } else {
                    let relative = path.strip_prefix(&self.target).map_err(io::Error::other)?;
                    let name = sidekicks_platforms::PathRules::NATIVE.posix_form(relative);
                    let key = FilesystemPath::new(name).map_err(io::Error::other)?;
                    if !self.receipt.files.contains_key(&key) {
                        return Err(TransferError::Conflict);
                    }
                }
            }
        }
        Ok(())
    }

    fn check_undo(&self, entries: &[WorkingFile]) -> Result<(), TransferError> {
        for entry in entries {
            let Some(facts) = self.receipt.files.get(&entry.path) else {
                continue;
            };
            let relative = files::relative(&entry.path)?;
            let Some((file, current)) = files::open(&self.target, relative)? else {
                continue;
            };
            let Content::File { digest, .. } = &entry.content else {
                return Err(TransferError::Invalid);
            };
            if current != *facts || files::digest(file, current)? != *digest {
                return Err(TransferError::Conflict);
            }
        }
        for (path, identity) in &self.receipt.directories {
            if let Some(held) = self.root.folder_if_present(path)? {
                held.require_identity(path, *identity)?;
            }
        }
        Ok(())
    }

    fn undo(self, own_folder: bool, entries: &[WorkingFile]) -> Result<(), TransferError> {
        self.root
            .folder(&self.target)?
            .require_identity(&self.target, self.receipt.root)?;
        for entry in entries {
            self.payload.check()?;
            if let Some(facts) = self.receipt.files.get(&entry.path) {
                let Content::File { digest, .. } = &entry.content else {
                    return Err(TransferError::Invalid);
                };
                let relative = files::relative(&entry.path)?;
                journal::remove_file(&self.root, &self.target.join(relative), *facts, digest)?;
            }
        }
        for (path, identity) in self.receipt.directories.iter().rev() {
            self.payload.check()?;
            if let Some(held) = self.root.folder_if_present(path)? {
                held.require_identity(path, *identity)?;
                let parent = path.parent().ok_or(TransferError::Invalid)?;
                let selected = self.root.folder(parent)?;
                held.remove_empty_in(&selected, path)?;
                selected.flush(parent)?;
            }
        }
        if let Some(chat) = &self.receipt.chat {
            chat.undo(&self.target)?;
        }
        let held = self.root.folder(&self.target)?;
        held.require_identity(&self.target, self.receipt.root)?;
        held.flush(&self.target)?;
        if own_folder {
            let parent = self.target.parent().ok_or(TransferError::Invalid)?;
            let selected = HeldFolder::open(parent)?;
            held.remove_empty(&self.target)?;
            selected.flush(parent)?;
        }
        Ok(())
    }
}

impl Receipt {
    fn write(&self, path: &Path, payload: &WorkspacePayload) -> Result<(), TransferError> {
        let local = path.parent().ok_or(TransferError::Invalid)?;
        let held = HeldFolder::open(local)?;
        let previous = held.open_isolated_file(local, Path::new(RECEIPT))?;
        let publication = match &previous {
            Some((file, _)) => ConditionalWrite::Replace(file),
            None => ConditionalWrite::Create(0o600),
        };
        write_record(payload, path, &held, self, publication)?;
        Ok(())
    }
}
