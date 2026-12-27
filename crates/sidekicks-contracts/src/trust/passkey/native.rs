//! Run a bundled passkey check in an isolated, short-lived native JavaScript context.
//! The context has `WebCrypto` and text encoders but no files, networking or host callbacks.

use rquickjs::{AsyncContext, AsyncRuntime, Function, Module, Promise};

const HEAP_LIMIT: usize = 16 * 1024 * 1024;

/// Which operation to call in the caller's bundled verifier.
#[derive(Clone, Copy)]
pub enum PasskeyCheck {
    /// Check a signed statement, distinguishing a thrown exception from a false verdict.
    Assertion,
    /// The relying party's assertion check, reporting malformed input as a refusal.
    Authentication,
    /// Verify an attestation and extract the supported public credential.
    Registration,
}

/// Never expose JavaScript exception text, which can contain the assertion.
#[derive(Debug, thiserror::Error)]
#[error("the local passkey verifier could not run")]
pub struct PasskeyCheckError;

impl PasskeyCheck {
    /// Evaluate one check on a blocking thread. The runtime is dropped before returning.
    pub async fn run(
        self,
        engine: &'static str,
        options: String,
    ) -> Result<String, PasskeyCheckError> {
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current()
                .block_on(self.evaluate(engine, options))
                .map_err(|_error| PasskeyCheckError)
        })
        .await
        .map_err(|_error| PasskeyCheckError)?
    }

    async fn evaluate(self, engine: &'static str, options: String) -> rquickjs::Result<String> {
        let operation = match self {
            Self::Assertion => "verifyAssertion",
            Self::Authentication => "verifyAuthentication",
            Self::Registration => "verifyRegistration",
        };
        let runtime = AsyncRuntime::new()?;
        runtime.set_memory_limit(HEAP_LIMIT).await;
        let context = AsyncContext::full(&runtime).await?;
        context
            .async_with(async |context| {
                llrt_buffer::init(&context)?;
                llrt_util::init(&context)?;
                llrt_crypto::init(&context)?;
                let (module, ready) =
                    Module::declare(context.clone(), "passkey", engine)?.eval()?;
                ready.into_future::<()>().await?;
                let verify: Function = module.get(operation)?;
                let verdict: Promise = verify.call((options,))?;
                verdict.into_future::<String>().await
            })
            .await
    }
}
