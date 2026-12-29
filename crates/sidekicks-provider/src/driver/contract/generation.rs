//! Structured, read-only generation outside the project and its conversation.

use std::sync::Mutex;

use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

mod recap;

pub use recap::{AutoRecap, AutoRecapPolicy, RecapFormat, RecapText};

/// The model and window of a generation request and the account for this pass.
#[derive(Clone)]
pub struct GenerationTarget {
    /// The session paying for generation.
    pub session_id: SessionId,
    /// The usage binding for this call.
    pub binding_id: RuntimeBindingId,
    /// The account charged for this pass.
    pub account: ProviderAccountId,
    /// The model as listed on the account.
    pub model: ProviderModel,
}

impl GenerationTarget {
    /// Providers list the supported effort levels from lowest to highest.
    pub fn lowest_effort(&self) -> Option<&ProviderToken> {
        self.model.effort_levels.as_ref()?.first()
    }
}

/// The selected window and any separate per-message ceiling.
pub struct GenerationLimits {
    /// Context tokens reported by the provider.
    pub window: SafeInt<1>,
    /// Maximum characters in one message, if the provider imposes a separate cap.
    pub message_characters: Option<usize>,
}

/// A single generation pass with no conversation to resume.
pub struct GenerationRequest {
    /// Recheck the selected payer after setup, immediately before sending the prompt.
    pub admission: PassAdmission,
    /// Account, model and charge.
    pub target: GenerationTarget,
    /// The task and its input.
    pub prompt: String,
    /// The JSON Schema of the answer.
    pub output_schema: Map<String, Value>,
    /// Stops the pass when the caller goes away.
    pub cancel: CancellationToken,
}

/// One paid start. The caller can withdraw an unstarted pass without replaying an answer.
pub struct PassAdmission(Mutex<Option<oneshot::Sender<oneshot::Sender<()>>>>);

impl PassAdmission {
    /// Run provider setup, then check the payer at dispatch. Await teardown even on a failed
    /// check. Only an unadmitted pass whose payer changed returns `None` for new preparation.
    pub async fn run<T, E, F: Future<Output = T>>(
        check: impl Future<Output = Result<bool, E>>,
        prepare: impl FnOnce(Self) -> F,
    ) -> Result<Option<T>, E> {
        let (ready, request) = oneshot::channel();
        let pass = prepare(Self(Mutex::new(Some(ready))));
        tokio::pin!(pass);
        let permit = tokio::select! {
            Ok(permit) = request => permit,
            // Setup itself may fail on a payer that has already been replaced.
            result = &mut pass => return Ok(check.await?.then_some(result)),
        };
        let current = check.await;
        if matches!(current, Ok(true)) {
            // A timeout can close the receiver before authorization arrives.
            let _accepted = permit.send(());
        } else {
            drop(permit);
        }
        let result = pass.await;
        Ok(current?.then_some(result))
    }

    /// Ask once, after preparing the provider. A withdrawn request sends no prompt.
    pub async fn admit(&self) -> bool {
        let Some(ready) = lock(&self.0).take() else {
            return false;
        };
        let (permit, granted) = oneshot::channel();
        ready.send(permit).is_ok() && granted.await.is_ok()
    }
}

/// A model's answer or explicit refusal. Operational failures travel as driver errors.
pub enum GenerationReply {
    /// The JSON answer.
    Answer(String),
    /// The provider's own explanation.
    Refused(String),
}
