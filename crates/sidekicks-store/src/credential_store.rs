//! Where the daemon keeps its secrets: on macOS and Windows each one an item in the operating
//! system's credential store, on Linux each one an item in the daemon's one items file, sealed to
//! this computer by systemd's credential service, or plain where that service cannot seal for it,
//! and on a Mac whose service runs while the person is logged out the same file, plain.
//!
//! A feature keeps its values through a [`SecretKeychain`], one keychain service's items addressed
//! by account, and holds no store code, so its rules run in tests without a real store. A refused
//! call is a [`KeychainRefusal`], which names no feature; each caller turns it into its own refusal
//! with the cause.

use std::borrow::Cow;
use std::collections::HashSet;
use std::error::Error;
use std::io;
use std::sync::Arc;

use futures::future::BoxFuture;
use secrecy::{ExposeSecret, SecretString};
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_std::keyed_lock::HeldWorkEnd;
use subtle::ConstantTimeEq as _;
use tokio::sync::oneshot;

pub(crate) mod file;
pub use file::ITEMS_FILE_NAME;
pub mod items;
pub mod os;
mod place;
pub(crate) mod seal;
pub mod seed_item;
pub mod service;
#[cfg(any(test, feature = "test-support"))]
pub mod test_keychain;

/// One keychain service's items, each addressed by an account name. Every call fails with
/// [`KeychainRefusal`] when the keychain is locked, missing or silent; the operating system's
/// keychain answers in bounded time, and the items file when its file system answers.
pub trait SecretKeychain: Send + Sync {
    /// Writes `value` under `account`, replacing any value held there.
    fn write<'call>(
        &'call self,
        account: &'call str,
        value: &'call SecretString,
    ) -> BoxFuture<'call, Result<(), KeychainRefusal>>;

    /// The value held under `account`, or `None` when none is.
    fn read<'call>(
        &'call self,
        account: &'call str,
    ) -> BoxFuture<'call, Result<Option<SecretString>, KeychainRefusal>>;

    /// Removes the value under `account`; `false` when none was held.
    fn remove<'call>(
        &'call self,
        account: &'call str,
    ) -> BoxFuture<'call, Result<bool, KeychainRefusal>>;

    /// Every account this service files an item under.
    fn accounts(&self) -> BoxFuture<'_, Result<Vec<String>, KeychainRefusal>>;

    /// Remove entries authorized for cleanup. Registered accounts retain
    /// their current credential. A store that splits large items can also
    /// retire their unpublished pieces. Reports the first listing or removal
    /// failure after attempting the independent items. A successful list
    /// reports registered names without a listed value to `unlisted` before
    /// cleanup. Confirm absence with a separate read before changing state.
    fn cleanup_accounts(
        &self,
        registered: HashSet<String>,
        can_remove: Box<dyn Fn(&str) -> bool + Send>,
        unlisted: Box<dyn FnOnce(HashSet<String>) + Send>,
    ) -> BoxFuture<'_, Result<(), KeychainRefusal>> {
        Box::pin(async move {
            let listed = self.accounts().await?;
            let mut missing = registered.clone();
            for account in &listed {
                missing.remove(account);
            }
            unlisted(missing);
            let mut result = Ok(());
            for account in listed {
                if !registered.contains(&account) && can_remove(&account) {
                    result = result.and(self.remove(&account).await.map(drop));
                }
            }
            result
        })
    }

    /// Writes `value` under `account` and reads it back, since a keychain that accepts a write may
    /// not have kept it (a locked login keychain or a policy on the Windows credential store can
    /// drop it without an error). Fails with an `unavailable` refusal when it kept another value or
    /// none, naming neither.
    fn write_verified<'call>(
        &'call self,
        account: &'call str,
        value: &'call SecretString,
    ) -> BoxFuture<'call, Result<(), KeychainRefusal>> {
        Box::pin(async move {
            self.write(account, value).await?;
            if holds_value(self.read(account).await?.as_ref(), value) {
                Ok(())
            } else {
                Err(KeychainRefusal::new(
                    KeychainRefusalCause::Unavailable,
                    "it accepted the value but did not keep it",
                ))
            }
        })
    }
}

// Only a new copy confirmed by the writing store belongs to a move's rollback.
enum CopyResult {
    Occupied,
    Created,
    UnconfirmedPieces,
}

/// Recheck the original folder and selected record under the worker's hold,
/// immediately before a change. This can block. Refuse a displaced selection.
pub type RecordCheck = Arc<dyn Fn() -> Result<(), KeychainRefusal> + Send + Sync>;

enum ItemWrite {
    Replace(Option<RecordCheck>),
    // A restore checks for the same value but needs no receipt of its own.
    Copy(RecordCheck, Option<oneshot::Sender<CopyResult>>),
}

impl ItemWrite {
    fn check_record(&self) -> Result<(), KeychainRefusal> {
        match self {
            Self::Replace(Some(check)) | Self::Copy(check, _) => check(),
            Self::Replace(None) => Ok(()),
        }
    }
}

// The store confirms a change from inside the mutation that owns it, even
// if a timeout has already answered the caller.
trait StoredItems: SecretKeychain {
    // A copy accepts an equal occupant without overwriting or claiming it.
    fn write_held<'call>(
        &'call self,
        account: &'call str,
        value: &'call SecretString,
        change: ItemWrite,
    ) -> BoxFuture<'call, Result<(), KeychainRefusal>>;

    // A move can delete only the value read back at the opposite place.
    fn remove_confirming<'call>(
        &'call self,
        account: &'call str,
        expected: Option<(&'call SecretString, RecordCheck)>,
        absent: oneshot::Sender<()>,
    ) -> BoxFuture<'call, Result<bool, KeychainRefusal>>;
}

// The receipt must surround the outermost timeout, including the items
// file's bound while it serves a call in a selected place.
fn tracked_removal<'call>(
    remove: impl FnOnce(oneshot::Sender<()>) -> BoxFuture<'call, Result<bool, KeychainRefusal>>
    + Send
    + 'call,
) -> BoxFuture<'call, Result<bool, KeychainRefusal>> {
    Box::pin(async move {
        let (absent, receipt) = oneshot::channel();
        remove(absent).await.map_err(|failure| KeychainRefusal {
            removal: Some(receipt),
            ..failure
        })
    })
}

/// The keychain could not be used: it is locked, or the machine has none the daemon can use. It
/// carries the keychain's own failure and never a secret value, and names no feature: each caller
/// refuses with its own code and this cause.
#[derive(Debug, thiserror::Error)]
#[error("The keychain could not be used: {reason}")]
pub struct KeychainRefusal {
    /// Why the keychain could not be used.
    cause: KeychainRefusalCause,
    /// What went wrong, in words a person reads.
    reason: Cow<'static, str>,
    /// The keychain's failure underneath, kept for the service log.
    #[source]
    failure: Option<Box<dyn Error + Send + Sync>>,
    /// Whether the refusal came from the sealed secrets file not opening, which the status read
    /// names on its own.
    is_secrets_file_unopened: bool,
    // Sent once the credential is gone, before any remaining pieces are cleaned up.
    removal: Option<oneshot::Receiver<()>>,
}

impl From<HeldWorkEnd> for KeychainRefusal {
    /// A keychain call run under its item's key that ended without answering is `unavailable`,
    /// keeping only the task's failure category where it had one.
    fn from(end: HeldWorkEnd) -> Self {
        let refusal = Self::new(
            KeychainRefusalCause::Unavailable,
            "the keychain call ended without an answer",
        );
        match end {
            HeldWorkEnd::Unanswered => refusal,
            HeldWorkEnd::Interrupted(error) => refusal.with_failure(io::Error::from(error)),
        }
    }
}

impl KeychainRefusal {
    /// A refusal for `cause`, with `reason` in words a person reads, which must hold no secret
    /// value.
    pub fn new(cause: KeychainRefusalCause, reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            cause,
            reason: reason.into(),
            failure: None,
            is_secrets_file_unopened: false,
            removal: None,
        }
    }

    /// The refusal for `cause` a test's keychain answers, as a locked or missing keychain would.
    #[cfg(any(test, feature = "test-support"))]
    pub fn of_test_keychain(cause: KeychainRefusalCause) -> Self {
        Self::new(cause, "the test's keychain refuses the call")
    }

    /// An `unavailable` refusal because the sealed secrets file cannot be opened, with `reason` in
    /// words a person reads, which must hold no secret value.
    pub(crate) fn of_unopened_secrets_file(reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            is_secrets_file_unopened: true,
            ..Self::new(KeychainRefusalCause::Unavailable, reason)
        }
    }

    /// The same refusal keeping the keychain's `failure` underneath, which must hold no secret
    /// value.
    #[must_use]
    pub fn with_failure(self, failure: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self {
            failure: Some(failure.into()),
            ..self
        }
    }

    /// Whether the refused removal nevertheless made the credential unavailable.
    /// Report the failure promptly with whether deletion is already confirmed.
    /// The owner retains its reservation until the outstanding work settles.
    pub async fn removal_confirmed(&mut self, report: impl FnOnce(Self, bool)) -> bool {
        let Some(mut receipt) = self.removal.take() else {
            return false;
        };
        match receipt.try_recv() {
            Ok(()) => {
                report(Self::new(self.cause, self.reason.clone()), true);
                true
            }
            Err(oneshot::error::TryRecvError::Closed) => false,
            Err(oneshot::error::TryRecvError::Empty) => {
                report(Self::new(self.cause, self.reason.clone()), false);
                receipt.await.is_ok()
            }
        }
    }

    /// Why the keychain could not be used.
    pub fn cause(&self) -> KeychainRefusalCause {
        self.cause
    }

    /// Whether the call was refused because the sealed secrets file cannot be opened, whose cause
    /// the secrets file's status names.
    pub(crate) fn is_secrets_file_unopened(&self) -> bool {
        self.is_secrets_file_unopened
    }

    /// What went wrong, in words a person reads.
    pub(crate) fn reason(&self) -> &str {
        &self.reason
    }

    /// Why the keychain could not be used and the keychain's failure underneath, which a caller
    /// turns into its own refusal beside this refusal's text.
    pub fn into_cause_and_failure(
        self,
    ) -> (KeychainRefusalCause, Option<Box<dyn Error + Send + Sync>>) {
        (self.cause, self.failure)
    }
}

/// Whether `kept`, a value read back, is `value`, compared in constant time so the check leaks
/// nothing about either through timing.
pub fn holds_value(kept: Option<&SecretString>, value: &SecretString) -> bool {
    kept.is_some_and(|kept| {
        bool::from(
            kept.expose_secret()
                .as_bytes()
                .ct_eq(value.expose_secret().as_bytes()),
        )
    })
}
