//! The page-host role: the one connection whose main the daemon's calls to a page reach. A
//! connection takes it with its staging-folder read or its first page-target report and holds it
//! until it closes; while it holds it, another connection asking is refused.

use std::sync::{Arc, Mutex};

use serde_json::value::RawValue;
use sidekicks_browser::page_link::{PageLink, PageLinkError};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::preview::page_host::{
    PreviewPageStagingFolderRead, PreviewPageTargetReport,
};
use sidekicks_contracts::wire::attachment::{self, parse_received};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::TransportId;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use super::outbound::{OutboundCallError, OutboundCalls};

/// Which connection holds the page-host role, if any, and the calls the daemon sends it.
///
/// On a signed build only a connection admitted by the desktop client's signature takes it; on an
/// unsigned build any process of the same user that can dial the socket can ask for it first.
#[derive(Default)]
pub(crate) struct PageHostRole {
    holder: Mutex<Option<PageHostHolder>>,
}

/// The connection holding the role and its outbound calls.
struct PageHostHolder {
    transport: TransportId,
    closed: CancellationToken,
    calls: Arc<OutboundCalls>,
    /// The connection's claiming calls still running.
    claims_running: usize,
    /// Whether one of the connection's claiming calls succeeded, which keeps the role.
    has_claim_succeeded: bool,
}

impl Drop for PageHostHolder {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

impl PageHostRole {
    /// Gives the role to `transport` unless another connection holds it; the holder asking again
    /// keeps it. Each claim is settled with [`Self::settle_claim`] once its call answers. Fails
    /// with `auth.callerRefused` when `is_page_host_caller` is false, and with
    /// `preview.pageHost.alreadyHeld` while another connection holds it.
    pub(crate) fn claim(
        &self,
        transport: TransportId,
        calls: &Arc<OutboundCalls>,
        is_page_host_caller: bool,
    ) -> Result<(), DomainError> {
        if !is_page_host_caller {
            return Err(DomainError::new(
                "Only the desktop's signed client holds the page host",
                RefusalCode::AuthCallerRefused,
            ));
        }
        let mut holder = lock(&self.holder);
        match holder.as_mut() {
            Some(held) if held.transport != transport => Err(DomainError::new(
                "Another connection holds the page host",
                RefusalCode::PreviewPageHostAlreadyHeld,
            )),
            Some(held) => {
                held.claims_running += 1;
                Ok(())
            }
            None => {
                *holder = Some(PageHostHolder {
                    transport,
                    closed: CancellationToken::new(),
                    calls: Arc::clone(calls),
                    claims_running: 1,
                    has_claim_succeeded: false,
                });
                Ok(())
            }
        }
    }

    /// Settles one of `transport`'s claims as its call answers: the role is given back only when
    /// the last running claim failed and none of the connection's claims succeeded.
    pub(crate) fn settle_claim(&self, transport: TransportId, is_success: bool) {
        let mut holder = lock(&self.holder);
        let Some(held) = holder.as_mut().filter(|held| held.transport == transport) else {
            return;
        };
        held.claims_running = held.claims_running.saturating_sub(1);
        held.has_claim_succeeded |= is_success;
        if held.claims_running == 0 && !held.has_claim_succeeded {
            *holder = None;
        }
    }

    /// Ends the role if `transport` holds it; its connection's close runs it.
    pub(crate) fn release(&self, transport: TransportId) {
        let mut holder = lock(&self.holder);
        if holder
            .as_ref()
            .is_some_and(|held| held.transport == transport)
        {
            *holder = None;
        }
    }
}

impl PageLink for PageHostRole {
    fn transport_id(&self) -> Option<u64> {
        lock(&self.holder).as_ref().map(|held| held.transport.0)
    }

    fn page_lifetime(&self, owner: u64) -> Result<CancellationToken, PageLinkError> {
        lock(&self.holder)
            .as_ref()
            .filter(|held| held.transport.0 == owner)
            .map(|held| held.closed.child_token())
            .ok_or(PageLinkError::ConnectionClosed)
    }

    fn call<M>(
        &self,
        params: &M::Params,
    ) -> impl Future<Output = Result<M::Result, PageLinkError>> + Send
    where
        M: Method + 'static,
    {
        let calls = lock(&self.holder)
            .as_ref()
            .map(|held| Arc::clone(&held.calls));
        let written = attachment::write(params).and_then(|(json, attachments)| {
            let json = String::from_utf8(json).expect("serde_json writes UTF-8");
            Ok((RawValue::from_string(json)?, attachments))
        });
        async move {
            let calls = calls.ok_or(PageLinkError::NoPageHost)?;
            let (params, attachments) =
                written.map_err(|error| PageLinkError::Message(Box::new(error)))?;
            let answer = calls
                .call(M::DESCRIPTOR.method, params, attachments)
                .await
                .map_err(|error| match error {
                    OutboundCallError::ConnectionClosed => PageLinkError::ConnectionClosed,
                    OutboundCallError::Answered(answered) => PageLinkError::Answered {
                        code: answered.data.map(|data| data.refusal),
                        message: answered.message,
                    },
                    OutboundCallError::Encode(encode) => PageLinkError::Message(Box::new(encode)),
                })?;
            // Main is another process: its answer is held to the method's contract here.
            parse_received::<M::Result>(answer.result.get().as_bytes(), answer.attachments)
                .map_err(|error| PageLinkError::Message(Box::new(error)))
        }
    }
}

/// Whether `method` makes its connection the page host.
pub(crate) fn is_page_host_claim(method: &str) -> bool {
    method == <PreviewPageStagingFolderRead as Method>::DESCRIPTOR.method
        || method == <PreviewPageTargetReport as Method>::DESCRIPTOR.method
}
