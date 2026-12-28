//! The move of a provider's sign-ins between the login keychain and files, each sign-in named by
//! its caller: into files at mode `0600` when the service runs while its account is logged out,
//! where the keychain is locked, and back into the keychain when that ends. Each sign-in is
//! written at its destination, read back, and only then deleted from its source, so a move stopped
//! partway finishes on the next call in the same direction. The same keychain tool the move runs
//! reads and deletes one sign-in's item for a provider's driver, so the item is reached the way its
//! provider reaches it and never by the daemon's own signature. macOS supplies the move in its own
//! module; on any other system, where a provider keeps its sign-in in a file already,
//! [`SignInMove`] has no value, so [`sign_in_move`] answers `None` there and nothing else is
//! called.

#[cfg(not(target_os = "macos"))]
use std::future::Ready;
use std::io;
#[cfg(not(target_os = "macos"))]
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;

#[cfg(not(target_os = "macos"))]
use secrecy::zeroize::Zeroizing;

/// One sign-in to move: its keychain item, by service and account, and the file it moves to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeychainSignIn {
    /// The service the keychain item is filed under.
    pub service: String,
    /// The account the keychain item is filed under.
    pub account: String,
    /// The file the sign-in moves to, in a folder that exists.
    pub file: PathBuf,
}

/// A refused move. An unconfirmed change requires recovery under the original move record.
/// No error includes a sign-in, the keychain tool's output or the path to the account home.
#[derive(Debug, thiserror::Error)]
pub enum SignInMoveError {
    /// The keychain refused or could not answer a call on the item.
    #[error("the keychain item {service} for {account} could not be used")]
    Keychain {
        /// The item's service.
        service: String,
        /// The item's account.
        account: String,
        /// The keychain's refusal.
        #[source]
        refusal: KeychainItemRefusal,
    },
    /// The sign-in is too long for the one line the keychain tool reads an add from, so it stays
    /// where it is: it is never sent to the tool as arguments, which every process can read.
    #[error("the sign-in for the keychain item {service} for {account} is too long to write")]
    TooLongForTheKeychainTool {
        /// The item's service.
        service: String,
        /// The item's account.
        account: String,
    },
    /// The sign-in's file could not be read, removed or flushed.
    #[error("the sign-in file could not be used")]
    File(#[source] io::Error),
    /// The sign-in's file could not be written, for the reason its kind names; the write's own
    /// error is not kept, since it can name the file's folder.
    #[error("the sign-in file could not be written: {0}")]
    Write(io::ErrorKind),
    /// A place no longer holds the expected sign-in or holds another one.
    #[error("{destination} does not hold the expected sign-in")]
    CopyDiffers {
        /// The destination in words: a keychain item's service and account, or the sign-in file,
        /// never its path.
        destination: String,
    },
    /// A step of the move outlasted the caller's bound, so the move stopped there, the step's
    /// child ended.
    #[error("a step of the sign-in move outlasted its bound, so the move stopped")]
    Overran,
    /// The task ended before the move finished. Tokio's I/O conversion discards panic payloads.
    #[error("the sign-in move's task ended before the move finished")]
    Stopped(#[source] io::Error),
    /// Whether the move left a copy or removed its source could not be confirmed.
    #[error("the sign-in move to {destination} could not be undone because {cause}")]
    CopyLeft {
        /// The destination in words, as [`SignInMoveError::CopyDiffers`] names it.
        destination: String,
        /// Why the copy stays.
        cause: CopyLeftCause,
        /// Why the move was refused.
        #[source]
        refusal: Box<SignInMoveError>,
    },
}

/// Why restoring the original sign-in locations was unsafe or failed.
#[derive(Debug, thiserror::Error)]
pub enum CopyLeftCause {
    /// The source no longer holds the sign-in the copy was made from, so the copy may be the only
    /// one left.
    #[error("its source no longer holds the same sign-in")]
    SourceNotSame,
    /// The source could not be read again, so whether it still holds the sign-in is not known.
    #[error("its source could not be read ({0})")]
    SourceUnreadable(Box<SignInMoveError>),
    /// The destination may have changed independently of this move.
    #[error("the destination no longer holds the same sign-in")]
    CopyNotSame,
    /// A failed write could have landed. Never delete an item without proof of creation.
    #[error("the write could not be confirmed")]
    WriteUnconfirmed,
    /// The copy's delete failed.
    #[error("the copy could not be deleted ({0})")]
    CopyUndeletable(Box<SignInMoveError>),
    /// A step outlasted its bound, which stops the move with no further step.
    #[error("a step outlasted its bound")]
    Overran,
}

/// Why the keychain refused a call on an item, as the keychain tool's exit answers it.
#[derive(Debug, thiserror::Error)]
pub enum KeychainItemRefusal {
    /// The login keychain is locked, as it is while the account is logged out, or the prompt it
    /// raised was dismissed.
    #[error("the login keychain is locked")]
    Locked,
    /// The account has no login keychain to hold the item.
    #[error("this account has no login keychain")]
    NoLoginKeychain,
    /// The keychain tool ended with a code or a signal no other refusal names.
    #[error("the keychain tool ended with {0}")]
    Ended(ExitStatus),
    /// The keychain tool could not be started, or its input or output failed.
    #[error("the keychain tool could not be reached")]
    Unreachable(#[source] io::Error),
    /// The item's service or account holds a line break or a NUL, which the tool's input line
    /// cannot carry.
    #[error("the item's name holds a line break or a NUL")]
    UnwritableName,
    /// The keychain tool gave no answer within the call's bound, as while a prompt stays open,
    /// so it was ended.
    #[error("the keychain tool gave no answer in time")]
    Unanswered,
}

impl SignInMoveError {
    /// Whether a refused forward move left both places unchanged or restored them.
    /// Any refusal of a put-back itself requires recovery.
    pub fn is_rollback_confirmed(&self) -> bool {
        match self {
            Self::CopyLeft { .. } | Self::Overran | Self::Stopped(_) => false,
            Self::Keychain { .. }
            | Self::TooLongForTheKeychainTool { .. }
            | Self::File(_)
            | Self::Write(_)
            | Self::CopyDiffers { .. } => true,
        }
    }
}

/// A transfer cannot be produced on a system without a sign-in move.
#[cfg(not(target_os = "macos"))]
#[derive(Debug)]
pub enum SignInTransfer {}

#[cfg(not(target_os = "macos"))]
impl SignInTransfer {
    /// Check the selected sign-in file. No transfer can exist here.
    pub fn verify(&self) -> io::Result<()> {
        match *self {}
    }
}

/// The sign-in move on a system with none built: the type has no value, so no method is ever
/// called.
#[cfg(not(target_os = "macos"))]
#[derive(Clone, Copy, Debug)]
pub enum SignInMove {}

#[cfg(not(target_os = "macos"))]
impl SignInMove {
    /// Moves sign-ins into files; never called, since no value exists.
    pub fn move_into_file(
        &self,
        _spawner: &crate::Spawner,
        _sign_in: &KeychainSignIn,
        _bound: std::time::Duration,
        _verify: impl Fn(&Path) -> io::Result<()> + Send + Sync + 'static,
    ) -> Ready<Result<Option<SignInTransfer>, SignInMoveError>> {
        match *self {}
    }

    /// Moves sign-ins back into the keychain; never called, since no value exists.
    pub fn move_into_keychain(
        &self,
        _spawner: &crate::Spawner,
        _sign_in: &KeychainSignIn,
        _bound: std::time::Duration,
        _verify: impl Fn(&Path) -> io::Result<()> + Send + Sync + 'static,
    ) -> Ready<Result<Option<SignInTransfer>, SignInMoveError>> {
        match *self {}
    }

    /// Restores a transfer. No transfer exists here.
    pub fn put_back(
        &self,
        _spawner: &crate::Spawner,
        _transfer: SignInTransfer,
        _bound: std::time::Duration,
        _verify: impl Fn(&Path) -> io::Result<()> + Send + Sync + 'static,
    ) -> Ready<Result<(), SignInMoveError>> {
        match *self {}
    }

    /// Removes a stopped move's leftovers; never called, since no value exists.
    pub fn remove_leftovers(
        &self,
        _file: &Path,
        _verify: impl Fn() -> io::Result<()>,
    ) -> Vec<io::Error> {
        match *self {}
    }

    /// Reads a keychain item; never called, since no value exists.
    pub fn read_item(
        &self,
        _spawner: &crate::Spawner,
        _service: &str,
        _account: &str,
        _bound: std::time::Duration,
    ) -> Ready<Result<Option<Zeroizing<Vec<u8>>>, KeychainItemRefusal>> {
        match *self {}
    }

    /// Deletes a keychain item; never called, since no value exists.
    pub fn delete_item(
        &self,
        _spawner: &crate::Spawner,
        _service: &str,
        _account: &str,
        _bound: std::time::Duration,
    ) -> Ready<Result<bool, KeychainItemRefusal>> {
        match *self {}
    }
}

/// The sign-in move on this system: `None` here, where none is built.
#[cfg(not(target_os = "macos"))]
pub fn sign_in_move() -> Option<SignInMove> {
    None
}
