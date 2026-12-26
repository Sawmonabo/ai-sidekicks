//! The memory import: the person's own provider memory copied into one account's home once, on
//! their press, under the home's lock. The provider's legs name each store and where it lands;
//! here each is copied, never over a file already there and never back, the files copied counted
//! once each however many folders took them, and the outcome kept on the account's row. Nothing
//! is written in the person's own home, and the two homes are never joined.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::{
    ProviderAccountId, ProviderAccountMemoryImportOutcome,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, PathRules, RegularFileChange, RegularFileOpen, ReplacementMode,
    Spawner, check_mount_path, contains_location, entry_identity, file_facts_of, open_regular_file,
    real_path, wsl,
};
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::file::tree_copy::{EntryCopy, TreeCopyError, copy_entries};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::agent_memory_folder;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::account::credential_home::{has_folder, is_managed_profile};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::home_lock::AccountHomeLock;
use crate::account::registry::{ProviderAccountRegistry, RegisteredAccount};
use crate::driver::ProviderDescriptor;
use crate::driver::contract::account::{
    MemoryImportStore, MemoryImportTarget, ProviderMemoryImportLegs,
};
use crate::wsl::{GuestHome, GuestTarget, Request};

#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture;

/// Why a memory import did not run or did not finish. A copy that failed partway keeps what it
/// copied and records no outcome, so the import can run again and copies only what is missing.
#[derive(Debug, thiserror::Error)]
pub enum MemoryImportError {
    /// The requester left before the first file or empty outcome was authorized.
    #[error("the memory import was canceled")]
    Canceled,
    /// The earlier sign-in still owns the home after an unconfirmed stop.
    #[error(transparent)]
    SignInInFlight(#[from] DomainError),
    /// The account's one memory import has already run; nothing was copied.
    #[error("the account's memory has already been imported")]
    AlreadyImported,
    /// A memory folder could not be read, a file not copied, or the person's provider settings not
    /// read; a folder's or a file's failure names no path.
    #[error("the memory could not be copied")]
    Copy(#[from] io::Error),
    /// A distribution accepted the change but did not confirm its final count.
    #[error("the distribution did not confirm the memory import")]
    Unconfirmed(#[source] io::Error),
    /// The account could not be read, its home is not there, or the outcome was not stored.
    #[error(transparent)]
    Registry(#[from] ProviderAccountRegistryError),
}

// Each distribution needs the host's approval before its first publication.
#[derive(Serialize, Deserialize)]
enum ImportProgress {
    Ready,
    Complete(u64),
}

struct ImportPermit<'call> {
    cancellation: &'call CancellationToken,
    started: bool,
}

// Keep each component open during a copy. A link or a replacement in the path
// must not redirect the next file into an unrelated tree.
struct FolderChain {
    folders: Vec<(PathBuf, HeldFolder)>,
}

/// Copies the person's own memory into `account_id`'s home as `legs` name it, holding the home's
/// lock from the once check through the published account change. Honor cancellation
/// through staging the first file, or the last read of a scan that would copy nothing.
/// A started publication finishes under the same hold. Returns
/// `imported` with how many memory files were copied, else `nothingToImport`. Fails with
/// [`MemoryImportError::AlreadyImported`] for an account whose import has run, copying nothing,
/// and as [`MemoryImportError`] says otherwise.
pub async fn import_memory(
    registry: &ProviderAccountRegistry,
    spawner: &Spawner,
    home_lock: &AccountHomeLock,
    legs: Arc<dyn ProviderMemoryImportLegs>,
    account_id: ProviderAccountId,
    cancellation: &CancellationToken,
    publish: impl FnOnce(&RegisteredAccount),
) -> Result<ProviderAccountMemoryImportOutcome, MemoryImportError> {
    let _hold = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(MemoryImportError::Canceled),
        held = home_lock.hold_after_sign_in(&account_id) => held?,
    };
    let account = registry.read(account_id.clone()).await?;
    if account.memory_import.is_some() {
        return Err(MemoryImportError::AlreadyImported);
    }
    let descriptor = registry
        .provider_descriptor(&account.provider)
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let data = registry.data_folder().to_owned();
    let home = account.credential_home.clone();
    let id = account_id.clone();
    let verify = move || {
        if !home.verify(&data, &id, Some(descriptor))? {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(())
    };
    let check = async || {
        run_on_blocking_thread(verify.clone())
            .await
            .map_err(ProviderAccountRegistryError::from)
    };
    check().await?;
    if cancellation.is_cancelled() {
        return Err(MemoryImportError::Canceled);
    }
    let homes = registry
        .memory_import_homes(spawner, &account, descriptor)
        .await;
    check().await?;
    let mut permit = ImportPermit {
        cancellation,
        started: false,
    };
    let mut copied = 0;
    for guest in homes? {
        let check_owner = async || {
            check().await?;
            if let Some(guest) = &guest {
                guest
                    .check_account_home(spawner, descriptor, &account_id)
                    .await
                    .map_err(io::Error::other)
                    .map_err(ProviderAccountRegistryError::CredentialHome)?;
            }
            Ok::<_, ProviderAccountRegistryError>(())
        };
        permit.check()?;
        check_owner().await?;
        let legs = Arc::clone(&legs);
        let selection = guest.clone();
        let stores =
            tokio::task::spawn_blocking(move || legs.memory_import_stores(selection.as_ref()))
                .await;
        check_owner().await?;
        permit.check()?;
        let stores = stores.map_err(io::Error::other)??;
        let result = if let Some(guest) = &guest {
            let request = Request::ImportMemory {
                roots: guest.roots(),
                provider: account.provider.clone(),
                stores,
            };
            permit.request(spawner, guest, &request, &check).await
        } else {
            let data = registry.data_folder().to_owned();
            copy_stores(
                data.clone(),
                data,
                account.credential_home.path().to_owned(),
                descriptor,
                stores,
                verify.clone(),
                async || permit.begin().map_err(io::Error::other),
            )
            .await
            .map_err(MemoryImportError::Copy)
        };
        check_owner().await?;
        permit.check()?;
        copied += result?;
    }
    permit.begin()?;
    let outcome = SafeInt::new(copied).map_or(
        ProviderAccountMemoryImportOutcome::NothingToImport {},
        |count| ProviderAccountMemoryImportOutcome::Imported {
            count,
            imported_at: WireInstant::now(),
        },
    );
    registry.record_memory_import(&account_id, &outcome).await?;
    let publication = registry.publication().await;
    let updated = publication.read(account_id).await?;
    publish(&updated);
    Ok(outcome)
}

impl From<MemoryImportError> for HandlerError {
    /// A repeat refuses `provider.account.memory.alreadyImported`. A retained sign-in or
    /// registry failure keeps its own refusal. A failed copy is the daemon's own.
    fn from(error: MemoryImportError) -> Self {
        match error {
            MemoryImportError::Canceled => Self::Canceled,
            MemoryImportError::SignInInFlight(refusal) => Self::Refused(refusal),
            MemoryImportError::AlreadyImported => Self::Refused(DomainError::new(
                "The account's memory has already been imported",
                RefusalCode::ProviderAccountMemoryAlreadyImported,
            )),
            MemoryImportError::Registry(failure) => failure.into(),
            error @ (MemoryImportError::Copy(_) | MemoryImportError::Unconfirmed(_)) => {
                Self::Internal(Box::new(error))
            }
        }
    }
}

impl ImportPermit<'_> {
    fn check(&self) -> Result<(), MemoryImportError> {
        if !self.started && self.cancellation.is_cancelled() {
            return Err(MemoryImportError::Canceled);
        }
        Ok(())
    }

    fn begin(&mut self) -> Result<(), MemoryImportError> {
        self.check()?;
        self.started = true;
        Ok(())
    }

    async fn request(
        &mut self,
        spawner: &Spawner,
        guest: &GuestHome,
        request: &Request,
        check_home: impl AsyncFnOnce() -> Result<(), ProviderAccountRegistryError>,
    ) -> Result<u64, MemoryImportError> {
        let deadline = tokio::time::Instant::now() + wsl::CALL_DEADLINE;
        let mut stream = tokio::time::timeout_at(
            deadline,
            GuestTarget::Selected(guest).open(spawner, request),
        )
        .await
        .map_err(io::Error::from)??;
        match tokio::time::timeout_at(deadline, stream.read_reply::<ImportProgress>())
            .await
            .map_err(io::Error::from)??
        {
            ImportProgress::Complete(0) => return Ok(0),
            ImportProgress::Complete(_) => {
                return Err(io::Error::from(io::ErrorKind::InvalidData).into());
            }
            ImportProgress::Ready => {}
        }
        // The guest may have spent most of the deadline staging a file.
        // Recheck the native registration before granting this distribution.
        let authorization = tokio::time::timeout_at(deadline, check_home())
            .await
            .map_err(|elapsed| MemoryImportError::Copy(elapsed.into()))
            .and_then(|checked| checked.map_err(MemoryImportError::Registry))
            .and_then(|()| self.begin());
        let allowed = authorization.is_ok();
        // Keep the home until the guest acknowledges even a denied change.
        let completion = tokio::time::timeout_at(deadline, async {
            stream.reply(&allowed).await?;
            stream.read_reply::<ImportProgress>().await
        })
        .await
        .map_err(io::Error::from)
        .and_then(std::convert::identity);
        authorization?;
        match completion.map_err(MemoryImportError::Unconfirmed)? {
            ImportProgress::Complete(count) => Ok(count),
            ImportProgress::Ready => Err(MemoryImportError::Unconfirmed(
                io::ErrorKind::InvalidData.into(),
            )),
        }
    }
}

/// Stage a distribution's changes and obtain the host's decision before
/// publishing any memory. Fail on an abandoned request or a disk error.
pub(crate) async fn copy_guest(
    mut stream: wsl::WslStream,
    data: PathBuf,
    shared: PathBuf,
    home: PathBuf,
    descriptor: &'static ProviderDescriptor,
    stores: Vec<MemoryImportStore>,
    verify: impl Fn() -> io::Result<()> + Send + 'static,
) -> io::Result<()> {
    timeout(wsl::CALL_DEADLINE, async {
        let count = copy_stores(data, shared, home, descriptor, stores, verify, async || {
            stream.reply(&ImportProgress::Ready).await?;
            if stream.read_reply::<bool>().await? {
                Ok(())
            } else {
                Err(io::ErrorKind::Interrupted.into())
            }
        })
        .await?;
        stream.reply(&ImportProgress::Complete(count)).await
    })
    .await?
}

// Resolve each personal source on the machine that will read it. Refuse
// changes in ownership, linked entries and copies overlapping private data.
async fn copy_stores(
    data: PathBuf,
    shared: PathBuf,
    home: PathBuf,
    descriptor: &'static ProviderDescriptor,
    stores: Vec<MemoryImportStore>,
    verify: impl Fn() -> io::Result<()> + Send + 'static,
    authorize: impl AsyncFnOnce() -> io::Result<()>,
) -> io::Result<u64> {
    let mut private_folders = Vec::new();
    let other = wsl::other_data_folder(&data);
    for folder in [Some(&data), Some(&shared), other.as_ref()]
        .into_iter()
        .flatten()
    {
        let path = resolve_real_location(folder).await?;
        if !private_folders.contains(&path) {
            private_folders.push(path);
        }
    }
    let mut sources = Vec::with_capacity(stores.len());
    for store in stores {
        if !store.profile.is_absolute()
            || PathRules::NATIVE == PathRules::Windows
                && wsl::distribution_of(&store.profile).is_some()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let profile = resolve_real_location(&store.profile).await?;
        if is_managed_profile(&data, &profile).await?
            || data != shared && is_managed_profile(&shared, &profile).await?
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        sources.push((profile, store));
    }
    let stop = CancellationToken::new();
    let _on_drop = stop.clone().drop_guard();
    let (request, requested) = oneshot::channel::<oneshot::Sender<io::Result<()>>>();
    let mut copying = tokio::task::spawn_blocking(move || {
        let mut request = Some(request);
        let mut publish = || {
            if let Some(request) = request.take() {
                let (answer, answered) = oneshot::channel();
                request
                    .send(answer)
                    .map_err(|_unheard| io::ErrorKind::Interrupted)?;
                answered.blocking_recv().map_err(io::Error::other)??;
            }
            Ok(())
        };
        let check = || {
            if stop.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            verify()
        };
        check()?;
        let mut copied = 0;
        for (profile, store) in sources {
            let Some(profile_hold) = FolderChain::open(&profile, &profile, false)? else {
                if matches!(store.target, MemoryImportTarget::AccountAndSwitching { .. }) {
                    return Err(io::ErrorKind::NotFound.into());
                }
                continue;
            };
            let check_source = || {
                check()?;
                profile_hold.verify()?;
                if let MemoryImportTarget::AccountAndSwitching {
                    profile_identity, ..
                } = &store.target
                    && (profile_identity.is_ambiguous()
                        || DirectoryIdentity::read(&profile)? != *profile_identity)
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if real_path(&store.profile)? != profile {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(())
            };
            check_source()?;
            let mut source = profile.join(folder_name(&store.folder)?);
            if let MemoryImportTarget::AccountAndSwitching {
                if_missing: Some(other),
                ..
            } = &store.target
                && entry_identity(&source).none_if_missing()?.is_none()
            {
                source = profile.join(folder_name(other)?);
            }
            let Some(source_hold) = FolderChain::open(&profile, &source, false)? else {
                continue;
            };
            let check_store = || {
                check_source()?;
                source_hold.verify()
            };
            for private in &private_folders {
                if contains_location(private, &source)? || contains_location(&source, private)? {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
            }
            match &store.target {
                MemoryImportTarget::AccountAndSwitching { .. } => {
                    let switching = descriptor
                        .switching_home_folder
                        .ok_or(io::ErrorKind::InvalidData)?;
                    let folder = source.file_name().ok_or(io::ErrorKind::InvalidData)?;
                    let destinations = [
                        (home.as_path(), home.join(folder)),
                        (
                            data.as_path(),
                            data.join(folder_name(switching)?).join(folder),
                        ),
                    ];
                    copied += copy_store(&source, &destinations, &check_store, &mut publish)?;
                }
                MemoryImportTarget::Projects { memory } => {
                    let memory = folder_name(memory)?;
                    for entry in fs::read_dir(&source)? {
                        let entry = entry?;
                        if !entry.file_type()?.is_dir() {
                            continue;
                        }
                        check_store()?;
                        let project = entry.path().join(memory);
                        let Some(project_hold) = FolderChain::open(&source, &project, false)?
                        else {
                            continue;
                        };
                        let target = home
                            .join(&store.folder)
                            .join(entry.file_name())
                            .join(memory);
                        copied += copy_store(
                            &project,
                            &[(&home, target)],
                            &|| {
                                check_store()?;
                                project_hold.verify()
                            },
                            &mut publish,
                        )?;
                    }
                }
                MemoryImportTarget::AgentNotes => {
                    let destination = agent_memory_folder(&shared);
                    for entry in fs::read_dir(&source)? {
                        let entry = entry?;
                        if !entry.file_type()?.is_dir() {
                            continue;
                        }
                        let notes = entry.path();
                        let held = FolderChain::open(&source, &notes, false)?
                            .ok_or(io::ErrorKind::NotFound)?;
                        copied += copy_store(
                            &notes,
                            &[(&shared, destination.join(entry.file_name()))],
                            &|| {
                                check_store()?;
                                held.verify()
                            },
                            &mut publish,
                        )?;
                    }
                }
            }
        }
        check()?;
        Ok(copied)
    });
    let answer = tokio::select! {
        result = &mut copying => return result?,
        Ok(answer) = requested => answer,
    };
    answer
        .send(authorize().await)
        .map_err(|_unheard| io::ErrorKind::Interrupted)?;
    copying.await?
}

fn folder_name(name: &str) -> io::Result<&str> {
    if name.contains(['/', '\\', ':']) || Path::new(name).file_name().is_none() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(name)
}

impl FolderChain {
    // Sources must exist. Create destination descendants one at a time, never the
    // registered root or a private drive mount. Refuse a linked or special parent.
    fn open(root: &Path, folder: &Path, create: bool) -> io::Result<Option<Self>> {
        let relative = folder.strip_prefix(root).map_err(io::Error::other)?;
        let mut selected = Self {
            folders: Vec::new(),
        };
        let mut path = root.to_owned();
        for component in std::iter::once(None).chain(relative.components().map(Some)) {
            if let Some(component) = component {
                let std::path::Component::Normal(name) = component else {
                    return Err(io::ErrorKind::InvalidInput.into());
                };
                path.push(name);
            }
            if !has_folder(&path)? {
                if !create {
                    return Ok(None);
                }
                if component.is_none() {
                    return Err(io::ErrorKind::NotFound.into());
                }
                selected.verify()?;
                let (parent, held) = selected.folders.last().expect("a held parent");
                let child = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
                if let Err(error) = held.create_private_child(parent, child)
                    && error.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(error);
                }
            }
            selected
                .folders
                .push((path.clone(), HeldFolder::open(&path)?));
            selected.verify()?;
        }
        Ok(Some(selected))
    }

    fn verify(&self) -> io::Result<()> {
        for (path, held) in &self.folders {
            held.require_named_entry(path)?;
        }
        if let [_, (first, _), ..] = self.folders.as_slice() {
            let (last, _) = self.folders.last().expect("a held descendant");
            check_mount_path(&real_path(first)?, &real_path(last)?)?;
        }
        Ok(())
    }
}

// Count each file once across the destinations that took it. An existing
// entry stays untouched. Root and child checks precede every file copy.
fn copy_store(
    source: &Path,
    destinations: &[(&Path, PathBuf)],
    verify: &dyn Fn() -> io::Result<()>,
    publish: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<u64> {
    let mut copied = HashSet::new();
    for (root, destination) in destinations {
        verify()?;
        let mut selection = FolderChain::open(root, destination, false)?;
        copy_entries(source, destination, |path, target, entry| {
            let metadata = &entry.metadata;
            verify()?;
            if let Some(selection) = &selection {
                selection.verify()?;
            }
            if metadata.is_dir() {
                FolderChain::open(source, path, false)?.ok_or(io::ErrorKind::NotFound)?;
                return Ok(EntryCopy::Copied);
            }
            if !metadata.is_file() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let relative = path.strip_prefix(source).map_err(io::Error::other)?;
            let RegularFileOpen::Opened(file) = open_regular_file(source, relative)? else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            let facts = file_facts_of(&file)?;
            if facts.identity != entry.identity || facts.link_count != 1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let parent = target.parent().ok_or(io::ErrorKind::InvalidData)?;
            let name = Path::new(target.file_name().ok_or(io::ErrorKind::InvalidData)?);
            let confirm_source = || {
                verify()?;
                if file_facts_of(&file)? != facts
                    || entry_identity(path)?.identity != facts.identity
                {
                    return Err(io::Error::from(io::ErrorKind::InvalidData));
                }
                Ok(())
            };
            let mut staged = None;
            let parents = match FolderChain::open(root, parent, false)? {
                Some(parents) => parents,
                None => {
                    // Creating even an empty store can change which notes the provider
                    // selects. Stage the first file without creating a visible directory.
                    let mut temporary = tempfile::tempfile()?;
                    copy_bytes(&file, &mut temporary, facts.size)?;
                    temporary.rewind()?;
                    confirm_source()?;
                    publish()?;
                    confirm_source()?;
                    if let Some(selection) = &selection {
                        selection.verify()?;
                    }
                    staged = Some(temporary);
                    FolderChain::open(root, parent, true)?.ok_or(io::ErrorKind::NotFound)?
                }
            };
            if selection.is_none() {
                selection = FolderChain::open(root, destination, false)?;
            }
            let selected = selection.as_ref().ok_or(io::ErrorKind::NotFound)?;
            parents.verify()?;
            if present(parent, name)? {
                return Ok(EntryCopy::Kept);
            }
            let confirm = || {
                confirm_source()?;
                selected.verify()?;
                parents.verify()
            };
            let (_, held) = parents.folders.last().expect("a held parent");
            let published = held.write_regular_file_while(
                parent,
                name,
                ReplacementMode::Create(0o600),
                |out| {
                    confirm()?;
                    copy_bytes(staged.as_ref().unwrap_or(&file), out, facts.size)
                },
                || {
                    confirm()?;
                    publish()?;
                    confirm()?;
                    Ok(RegularFileChange::Create)
                },
            )?;
            if !published {
                if !present(parent, name)? {
                    return Err(io::ErrorKind::NotFound.into());
                }
                return Ok(EntryCopy::Kept);
            }
            copied.insert(relative.to_owned());
            Ok(EntryCopy::Copied)
        })
        .map_err(copy_failure)?;
        if let Some(selection) = &selection {
            selection.verify()?;
        }
        verify()?;
    }
    Ok(u64::try_from(copied.len()).expect("a count of files fits a u64"))
}

fn copy_bytes(file: &fs::File, out: &mut fs::File, size: u64) -> io::Result<()> {
    if io::copy(&mut file.take(size), out)? != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn present(parent: &Path, name: &Path) -> io::Result<bool> {
    match open_regular_file(parent, name)? {
        RegularFileOpen::Gone => Ok(false),
        RegularFileOpen::Opened(file) if file_facts_of(&file)?.link_count == 1 => Ok(true),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

// The copy's failure as the system gave it, without the path the copy's own error names.
fn copy_failure(error: TreeCopyError) -> io::Error {
    match error {
        TreeCopyError::Entry { source, .. } => source,
        TreeCopyError::Walk(walk) => walk
            .into_io_error()
            .unwrap_or_else(|| io::Error::other("a memory folder could not be walked")),
    }
}

#[cfg(test)]
mod tests;
