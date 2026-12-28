//! One provider sign-in moves under one keychain turn. The blocking worker owns the folder
//! admission until it finishes, even when the caller times out. A transfer retains the exact
//! selection for rollback, including whether the destination already held a matching copy.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use secrecy::zeroize::Zeroizing;
use subtle::ConstantTimeEq as _;

use self::file::SignInFile;
use self::keychain_item::KeychainItem;
use crate::macos::keychain_tool::SECURITY_PROGRAM;
use crate::{
    CopyLeftCause, HeldFolder, KeychainItemRefusal, KeychainSignIn, SignInMoveError, Spawner,
};

mod file;
mod keychain_item;

#[derive(Clone, Copy)]
enum Destination {
    File,
    Keychain,
}

/// Proof of one completed transfer. Only the move that produced it can supply its original
/// locations and bytes. Drop it once the entire move commits.
pub struct SignInTransfer {
    sign_in: KeychainSignIn,
    parent: HeldFolder,
    file: SignInFile,
    destination: Destination,
    copy: VerifiedCopy,
}

struct VerifiedCopy {
    original: Zeroizing<Vec<u8>>,
    created: bool,
}

struct MoveAccess<'a> {
    parent: HeldFolder,
    deadline: Instant,
    folder: &'a Path,
    verify: &'a dyn Fn(&Path) -> io::Result<()>,
}

trait SignInPlace {
    fn read(
        &mut self,
        access: &MoveAccess<'_>,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, SignInMoveError>;
    fn create(&mut self, sign_in: &[u8], access: &MoveAccess<'_>) -> Result<(), SignInMoveError>;
    fn delete(&mut self, access: &MoveAccess<'_>) -> Result<(), SignInMoveError>;
    fn describe(&self) -> String;

    fn read_source(
        &mut self,
        access: &MoveAccess<'_>,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, SignInMoveError> {
        self.read(access)
    }

    fn contains(
        &mut self,
        expected: &[u8],
        access: &MoveAccess<'_>,
    ) -> Result<bool, SignInMoveError> {
        match self.read(access)? {
            None => Ok(false),
            Some(held) if bool::from(held.ct_eq(expected)) => Ok(true),
            Some(_) => Err(SignInMoveError::CopyDiffers {
                destination: self.describe(),
            }),
        }
    }

    fn require_same(
        &mut self,
        expected: &[u8],
        access: &MoveAccess<'_>,
    ) -> Result<(), SignInMoveError> {
        if self.contains(expected, access)? {
            return Ok(());
        }
        Err(SignInMoveError::CopyDiffers {
            destination: self.describe(),
        })
    }

    fn remove(&mut self, access: &MoveAccess<'_>) -> Result<(), SignInMoveError> {
        self.delete(access)?;
        if self.read(access)?.is_some() {
            return Err(SignInMoveError::CopyDiffers {
                destination: self.describe(),
            });
        }
        Ok(())
    }
}

/// The sign-in move, which this system supplies.
#[derive(Clone, Debug)]
pub struct SignInMove {
    security_program: PathBuf,
}

/// The sign-in move this system supplies, which macOS always does.
pub fn sign_in_move() -> Option<SignInMove> {
    Some(SignInMove {
        security_program: PathBuf::from(SECURITY_PROGRAM),
    })
}

impl SignInMove {
    /// The move through `security_program` in place of Apple's tool, which a test's stand-in is.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn over_program(security_program: PathBuf) -> Self {
        Self { security_program }
    }

    /// The value of the keychain item filed under `service` and `account`, read through the
    /// keychain tool started on `spawner`; `None` where there is no such item. Fails with the
    /// keychain's [`KeychainItemRefusal`], and with [`KeychainItemRefusal::Unanswered`] once the
    /// tool runs past `bound`, the tool then ended.
    pub async fn read_item(
        &self,
        spawner: &Spawner,
        service: &str,
        account: &str,
        bound: Duration,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, KeychainItemRefusal> {
        let item = KeychainItem::new(
            service,
            account,
            spawner,
            &self.security_program,
            Instant::now() + bound,
        );
        tokio::task::spawn_blocking(move || item.read_value())
            .await
            .map_err(|error| KeychainItemRefusal::Unreachable(error.into()))?
    }

    /// Deletes the keychain item filed under `service` and `account` through the keychain tool
    /// started on `spawner`, answering whether there was one. Fails as [`Self::read_item`] does.
    pub async fn delete_item(
        &self,
        spawner: &Spawner,
        service: &str,
        account: &str,
        bound: Duration,
    ) -> Result<bool, KeychainItemRefusal> {
        let item = KeychainItem::new(
            service,
            account,
            spawner,
            &self.security_program,
            Instant::now() + bound,
        );
        tokio::task::spawn_blocking(move || item.delete_value())
            .await
            .map_err(|error| KeychainItemRefusal::Unreachable(error.into()))?
    }

    /// Move one item to a private file, returning no transfer for an absent source.
    /// Fail on conflicts, unreadable or irreversible moves, or a refused folder check under
    /// the caller's original lock, which `verify` keeps until the worker ends.
    pub async fn move_into_file(
        &self,
        spawner: &Spawner,
        sign_in: &KeychainSignIn,
        bound: Duration,
        verify: impl Fn(&Path) -> io::Result<()> + Send + Sync + 'static,
    ) -> Result<Option<SignInTransfer>, SignInMoveError> {
        self.transfer(spawner, sign_in, Destination::File, bound, verify)
            .await
    }

    /// Move one file to the keychain under the same conditions as [Self::move_into_file].
    pub async fn move_into_keychain(
        &self,
        spawner: &Spawner,
        sign_in: &KeychainSignIn,
        bound: Duration,
        verify: impl Fn(&Path) -> io::Result<()> + Send + Sync + 'static,
    ) -> Result<Option<SignInTransfer>, SignInMoveError> {
        self.transfer(spawner, sign_in, Destination::Keychain, bound, verify)
            .await
    }

    /// Undo only this transfer, keeping any preexisting matching copy. A changed or
    /// unreadable sign-in, displaced folder or unconfirmed operation fails recovery.
    pub async fn put_back(
        &self,
        spawner: &Spawner,
        transfer: SignInTransfer,
        bound: Duration,
        verify: impl Fn(&Path) -> io::Result<()> + Send + Sync + 'static,
    ) -> Result<(), SignInMoveError> {
        let deadline = Instant::now() + bound;
        let mut item = KeychainItem::new(
            &transfer.sign_in.service,
            &transfer.sign_in.account,
            spawner,
            &self.security_program,
            deadline,
        );
        tokio::task::spawn_blocking(move || {
            let SignInTransfer {
                sign_in,
                parent,
                mut file,
                destination,
                copy,
            } = transfer;
            let folder = sign_in.file.parent().expect("a sign-in file has a folder");
            let access = MoveAccess {
                parent,
                deadline,
                folder,
                verify: &verify,
            };
            match destination {
                Destination::File => copy.restore(&mut file, &mut item, &access),
                Destination::Keychain => copy.restore(&mut item, &mut file, &access),
            }
        })
        .await
        .map_err(|error| SignInMoveError::Stopped(error.into()))?
    }

    async fn transfer(
        &self,
        spawner: &Spawner,
        sign_in: &KeychainSignIn,
        destination: Destination,
        bound: Duration,
        verify: impl Fn(&Path) -> io::Result<()> + Send + Sync + 'static,
    ) -> Result<Option<SignInTransfer>, SignInMoveError> {
        let deadline = Instant::now() + bound;
        let mut item = KeychainItem::new(
            &sign_in.service,
            &sign_in.account,
            spawner,
            &self.security_program,
            deadline,
        );
        let sign_in = sign_in.clone();
        tokio::task::spawn_blocking(move || {
            let folder = sign_in.file.parent().expect("a sign-in file has a folder");
            verify(folder).map_err(file_refusal)?;
            let parent = HeldFolder::open_stored(folder, folder).map_err(file_refusal)?;
            let access = MoveAccess {
                parent,
                deadline,
                folder,
                verify: &verify,
            };
            let mut file = SignInFile::new(&sign_in.file);
            let moved = match destination {
                Destination::File => move_sign_in(&mut item, &mut file, &access),
                Destination::Keychain => move_sign_in(&mut file, &mut item, &access),
            }?;
            let parent = access.parent;
            Ok(moved.map(|copy| SignInTransfer {
                sign_in,
                parent,
                file,
                destination,
                copy,
            }))
        })
        .await
        .map_err(|error| SignInMoveError::Stopped(error.into()))?
    }

    /// Remove idle leftovers for this file during the exclusive startup sweep.
    /// Check the registered account before listing and again at deletion. Return
    /// failures without including account paths or file contents.
    pub fn remove_leftovers(
        &self,
        file: &Path,
        verify: impl Fn() -> io::Result<()>,
    ) -> Vec<io::Error> {
        let (Some(folder), Some(name)) = (file.parent(), file.file_name()) else {
            return vec![io::ErrorKind::InvalidInput.into()];
        };
        let parent = match verify().and_then(|()| HeldFolder::open_stored(folder, folder)) {
            Ok(parent) => parent,
            Err(error) => return vec![error.kind().into()],
        };
        let mut failures = crate::atomic_write::sweep_leftovers(
            &parent,
            folder,
            |target| name == target,
            Some(&|| verify().map(|()| true)),
            |_| Ok(()),
        );
        if let Err(error) = verify() {
            failures.push(error);
        }
        failures
            .into_iter()
            .map(|error| error.kind().into())
            .collect()
    }
}

impl SignInTransfer {
    /// Recheck the original private file after waiting for installation.
    /// Fail on a different destination or any change to the selection or contents.
    pub fn verify(&self) -> io::Result<()> {
        match self.destination {
            Destination::File => self
                .file
                .verify_copy(&self.parent, &self.copy.original)
                .map_err(|error| error.kind().into()),
            Destination::Keychain => Err(io::ErrorKind::InvalidInput.into()),
        }
    }
}

impl fmt::Debug for SignInTransfer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SignInTransfer")
            .finish_non_exhaustive()
    }
}

impl MoveAccess<'_> {
    fn check(&self) -> Result<(), SignInMoveError> {
        if Instant::now() >= self.deadline {
            return Err(SignInMoveError::Overran);
        }
        (self.verify)(self.folder).map_err(file_refusal)?;
        self.parent
            .require_named_entry(self.folder)
            .map_err(file_refusal)?;
        if Instant::now() >= self.deadline {
            return Err(SignInMoveError::Overran);
        }
        Ok(())
    }
}

impl VerifiedCopy {
    fn restore(
        &self,
        copy: &mut impl SignInPlace,
        original: &mut impl SignInPlace,
        access: &MoveAccess<'_>,
    ) -> Result<(), SignInMoveError> {
        copy.require_same(&self.original, access)?;
        if !original.contains(&self.original, access)? {
            copy.require_same(&self.original, access)?;
            original.create(&self.original, access)?;
        }
        original.require_same(&self.original, access)?;
        copy.require_same(&self.original, access)?;
        if self.created {
            copy.remove(access)?;
            original.require_same(&self.original, access)?;
        }
        Ok(())
    }
}

fn move_sign_in(
    source: &mut impl SignInPlace,
    destination: &mut impl SignInPlace,
    access: &MoveAccess<'_>,
) -> Result<Option<VerifiedCopy>, SignInMoveError> {
    let Some(original) = source.read_source(access)? else {
        return Ok(None);
    };
    let created = !destination.contains(&original, access)?;
    if created {
        source.require_same(&original, access)?;
        if let Err(refusal) = destination.create(&original, access) {
            // A failed add may have reached the keychain. An occupied name could also belong
            // to another writer. Without proof of creation neither is ours to delete.
            if matches!(
                refusal,
                SignInMoveError::TooLongForTheKeychainTool { .. }
                    | SignInMoveError::CopyLeft { .. }
                    | SignInMoveError::Overran
            ) || matches!(destination.read(access), Ok(None))
            {
                return Err(refusal);
            }
            return Err(unconfirmed(
                destination,
                refusal,
                CopyLeftCause::WriteUnconfirmed,
            ));
        }
    }

    let result = destination
        .require_same(&original, access)
        .and_then(|()| source.require_same(&original, access))
        .and_then(|()| source.remove(access))
        .and_then(|()| destination.require_same(&original, access));
    if let Err(refusal) = result {
        if matches!(refusal, SignInMoveError::Overran) {
            return Err(unconfirmed(destination, refusal, CopyLeftCause::Overran));
        }
        // A lost delete reply can leave the destination as the only copy.
        if let Err(cause) = restore_after_refusal(source, destination, &original, created, access) {
            return Err(unconfirmed(destination, refusal, cause));
        }
        return Err(refusal);
    }
    Ok(Some(VerifiedCopy { original, created }))
}

fn restore_after_refusal(
    source: &mut impl SignInPlace,
    destination: &mut impl SignInPlace,
    original: &[u8],
    created: bool,
    access: &MoveAccess<'_>,
) -> Result<(), CopyLeftCause> {
    match source.require_same(original, access) {
        Ok(()) => {}
        Err(SignInMoveError::CopyDiffers { .. }) => return Err(CopyLeftCause::SourceNotSame),
        Err(failure) => return Err(CopyLeftCause::SourceUnreadable(Box::new(failure))),
    }
    match destination.require_same(original, access) {
        Ok(()) => {}
        Err(SignInMoveError::CopyDiffers { .. }) => return Err(CopyLeftCause::CopyNotSame),
        Err(failure) => return Err(CopyLeftCause::CopyUndeletable(Box::new(failure))),
    }
    if created {
        destination
            .remove(access)
            .map_err(|failure| CopyLeftCause::CopyUndeletable(Box::new(failure)))?;
        source
            .require_same(original, access)
            .map_err(|failure| CopyLeftCause::SourceUnreadable(Box::new(failure)))?;
    }
    Ok(())
}

fn unconfirmed(
    destination: &impl SignInPlace,
    refusal: SignInMoveError,
    cause: CopyLeftCause,
) -> SignInMoveError {
    SignInMoveError::CopyLeft {
        destination: destination.describe(),
        refusal: Box::new(refusal),
        cause,
    }
}

// Folder verification errors can contain the account home.
fn file_refusal(error: io::Error) -> SignInMoveError {
    SignInMoveError::File(error.kind().into())
}

#[cfg(test)]
mod tests;
