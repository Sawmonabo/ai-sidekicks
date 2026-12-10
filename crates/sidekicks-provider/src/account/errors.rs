//! Why a registry act failed, and how each failure answers a caller. No message and no detail
//! names an account's credential home, and no failure underneath carries one, so neither a reply
//! nor the service log line that keeps the failure shows a home's path.

use std::error::Error;
use std::io;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::file::BlockingStepError;
use sidekicks_store::database::connection::read_pool::DatabaseReadError;
use sidekicks_store::database::writer::WriteError;
use tokio::task::JoinError;

/// Why a provider account registry act failed; nothing it would have written was kept.
#[derive(Debug, thiserror::Error)]
pub enum ProviderAccountRegistryError {
    /// No account of that id is registered, or its removal has begun.
    #[error("the provider account is not registered")]
    NotFound,
    /// Another account of the provider holds that typed name, compared by its fold.
    #[error("another account of the provider holds that name")]
    DisplayLabelTaken,
    /// Another write marked another account of the provider current at the same moment, and the
    /// one-current index refused this one.
    #[error("another account of the provider was made current at the same time")]
    CurrentConflict,
    /// A workflow step is waiting on the account, so its removal was not begun.
    #[error("a workflow step is waiting on the provider account")]
    StepWaiting,
    /// The system gave no random bytes for the account's id.
    #[error("the provider account's id could not be minted")]
    Mint(#[source] getrandom::Error),
    /// The account's credential home could not be made or removed.
    #[error("the provider account's credential home could not be made or removed")]
    CredentialHome(#[source] io::Error),
    /// A removed account's mark could not be written beside the homes, or the minted mark beside
    /// it not cleared, so its row was kept.
    #[error("the account's marks beside its home could not be written")]
    RemovedMark(#[source] io::Error),
    /// No connection could read the accounts.
    #[error("the provider accounts could not be read")]
    Read(#[from] DatabaseReadError),
    /// The accounts' query failed, or a stored value did not read as its type.
    #[error("the provider accounts could not be queried")]
    Query(#[from] rusqlite::Error),
    /// The write was not kept.
    #[error("the provider account write was not kept")]
    Write(#[source] WriteError),
    /// The task an act on the accounts ran in ended before it answered, by a panic or the
    /// runtime's stop.
    #[error("the provider account's task ended before it answered")]
    TaskEnded(#[source] JoinError),
}

impl From<ProviderAccountRegistryError> for HandlerError {
    /// An unregistered account refuses `provider.account.notFound`, a name another account holds
    /// `provider.account.displayLabelTaken`, a lost race for the current mark
    /// `provider.account.current.conflict`, a waiting step
    /// `provider.account.inUse`, and a home that could not be made
    /// `provider.account.credentialHome.unavailable`; every other failure is the daemon's own.
    fn from(error: ProviderAccountRegistryError) -> Self {
        match error {
            ProviderAccountRegistryError::NotFound => Self::Refused(DomainError::new(
                "The provider account is not registered",
                RefusalCode::ProviderAccountNotFound,
            )),
            ProviderAccountRegistryError::DisplayLabelTaken => Self::Refused(DomainError::new(
                "Another account of the provider holds that name",
                RefusalCode::ProviderAccountDisplayLabelTaken,
            )),
            ProviderAccountRegistryError::CurrentConflict => Self::Refused(DomainError::new(
                "Another account of the provider was made current at the same time",
                RefusalCode::ProviderAccountCurrentConflict,
            )),
            ProviderAccountRegistryError::StepWaiting => Self::Refused(DomainError::new(
                "A workflow step is waiting on the provider account",
                RefusalCode::ProviderAccountInUse,
            )),
            ProviderAccountRegistryError::CredentialHome(failure) => Self::Refused(
                DomainError::new(
                    "The provider account's credential home is unavailable",
                    RefusalCode::ProviderAccountCredentialHomeUnavailable,
                )
                .with_source(failure),
            ),
            error @ (ProviderAccountRegistryError::Mint(_)
            | ProviderAccountRegistryError::RemovedMark(_)
            | ProviderAccountRegistryError::Read(_)
            | ProviderAccountRegistryError::Query(_)
            | ProviderAccountRegistryError::Write(_)
            | ProviderAccountRegistryError::TaskEnded(_)) => Self::Internal(Box::new(error)),
        }
    }
}

impl From<BlockingStepError> for ProviderAccountRegistryError {
    /// A failed step in an account's home as [`ProviderAccountRegistryError::CredentialHome`], and
    /// a step whose task ended before it answered as [`ProviderAccountRegistryError::TaskEnded`],
    /// the daemon's own failure.
    fn from(failure: BlockingStepError) -> Self {
        match failure {
            BlockingStepError::Step(error) => Self::CredentialHome(error),
            BlockingStepError::Ended(ended) => Self::TaskEnded(ended),
        }
    }
}

/// Whether `error` is a registry's [`ProviderAccountRegistryError::NotFound`]: the account is not
/// registered, or its removal has begun.
pub(crate) fn is_account_not_found(error: &(dyn Error + Send + Sync + 'static)) -> bool {
    matches!(
        error.downcast_ref::<ProviderAccountRegistryError>(),
        Some(ProviderAccountRegistryError::NotFound)
    )
}
