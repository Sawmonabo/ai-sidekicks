//! One-shot opening authority at the provider's first irreversible write.

use std::sync::{Arc, Mutex};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

/// A revocation competes with one synchronous writer poll. Backpressure leaves
/// the opening revocable. An accepted prefix spends it even if the reply is lost.
#[derive(Clone)]
pub struct OpeningPermit(Arc<Permit>);

struct Permit {
    payer: ProviderAccountId,
    valid: Box<dyn Fn() -> bool + Send + Sync>,
    settled: CancellationToken,
    status: Mutex<Status>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Pending,
    Withdrawn,
    Sent,
}

impl OpeningPermit {
    /// Keep the approved payer, live consent and the queue's settlement signal together.
    pub fn new(
        payer: ProviderAccountId,
        valid: impl Fn() -> bool + Send + Sync + 'static,
        settled: CancellationToken,
    ) -> Self {
        Self(Arc::new(Permit {
            payer,
            valid: Box::new(valid),
            settled,
            status: Mutex::new(Status::Pending),
        }))
    }

    /// Withdraw a pending write. Once bytes left, cancellation cannot promise non-delivery.
    pub fn withdraw(&self) -> bool {
        let mut status = lock(&self.0.status);
        if *status == Status::Sent {
            return false;
        }
        *status = Status::Withdrawn;
        drop(status);
        self.0.settled.cancel();
        true
    }

    /// Whether delivery was refused before any bytes were accepted.
    pub fn withdrawn(&self) -> bool {
        match *lock(&self.0.status) {
            Status::Sent => false,
            Status::Withdrawn => true,
            Status::Pending => !(self.0.valid)(),
        }
    }

    /// Compare the selected account with the one held by the native writer.
    pub(super) fn on(&self, payer: &ProviderAccountId) -> OpeningWrite {
        OpeningWrite {
            permit: self.clone(),
            authorized_payer: self.0.payer == *payer,
        }
    }
}

/// A native turn holds its payer through the first socket or pipe write.
#[derive(Clone)]
pub struct OpeningWrite {
    permit: OpeningPermit,
    authorized_payer: bool,
}

impl OpeningWrite {
    /// A full pipe or socket must wake when the caller revokes an unsent opening.
    /// A submitted opening still owns its flush and response.
    pub async fn withdrawn(&self) {
        self.permit.0.settled.cancelled().await;
        if !self.permit.withdrawn() {
            std::future::pending::<()>().await;
        }
    }

    /// Poll exactly once while cancellation is excluded. The writer reports whether it
    /// accepted any input. A pending poll without acceptance must check again on wake.
    pub fn submit<T>(&self, poll: impl FnOnce() -> (T, bool)) -> Option<T> {
        let permit = &self.permit.0;
        let mut status = lock(&permit.status);
        if *status != Status::Pending {
            return None;
        }
        if !self.authorized_payer || !(permit.valid)() {
            *status = Status::Withdrawn;
            drop(status);
            permit.settled.cancel();
            return None;
        }
        let (result, sent) = poll();
        if sent {
            *status = Status::Sent;
            drop(status);
            permit.settled.cancel();
        }
        Some(result)
    }
}
