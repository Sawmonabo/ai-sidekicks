//! Main's link: the report methods, the staging folder, local input and download reports, the save
//! read, and the daemon's calls to main. The browser reaches main's page host only through
//! [`PageLink`], which the daemon implements over the connection main dialed.

use sidekicks_contracts::method::Method;
use tokio_util::sync::CancellationToken;

/// Sends one daemon-to-main request to the page host and awaits its typed answer.
pub trait PageLink: Send + Sync {
    /// The current page-host connection. A replacement must never receive the previous host's calls.
    fn transport_id(&self) -> Option<u64>;

    /// Canceled when the selected desktop or the unclaimed headless interval ends.
    fn page_lifetime(&self, owner: Option<u64>) -> Result<CancellationToken, PageLinkError>;

    /// Sends `M` with `params` to the connection holding the page-host role and reads its answer
    /// to `M`'s contract. Fails when no connection holds the role, the connection closes before
    /// main answers, main answers with an error, or the answer breaks its contract.
    fn call<M>(
        &self,
        params: &M::Params,
    ) -> impl Future<Output = Result<M::Result, PageLinkError>> + Send
    where
        M: Method + 'static,
    {
        self.call_checked::<M>(params, || Ok(()))
    }

    /// Recheck the original owner and caller after waiting for a connection slot.
    fn call_checked<M>(
        &self,
        params: &M::Params,
        check: impl FnOnce() -> crate::cdp::Result<()> + Send,
    ) -> impl Future<Output = Result<M::Result, PageLinkError>> + Send
    where
        M: Method + 'static;
}

/// Why a call to main's page host got no result.
#[derive(Debug, thiserror::Error)]
pub enum PageLinkError {
    /// No connection holds the page-host role.
    #[error("no connection holds the page host")]
    NoPageHost,
    /// The page host's connection closed before main answered.
    #[error("the page host's connection closed before main answered")]
    ConnectionClosed,
    /// Main answered with an error, kept in main's words.
    #[error("main answered with an error: {message}")]
    Answered {
        /// The refusal's wire code, when main named one.
        code: Option<String>,
        /// Main's sentence for a person.
        message: String,
    },
    /// The request could not be written, or main's answer broke its contract.
    #[error("the call to the page host could not be read or written")]
    Message(#[source] Box<dyn std::error::Error + Send + Sync>),
}
