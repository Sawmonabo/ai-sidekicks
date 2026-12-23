//! A fresh JavaScript context for each local assertion check, without network or file access.

use rquickjs::{AsyncContext, AsyncRuntime, Function, Module, Promise};
use sidekicks_contracts::trust::passkey::{AuthenticationCheck, read_verdict};

const ENGINE: &str = include_str!("../js/dist/passkey.mjs");
const HEAP_LIMIT: usize = 16 * 1024 * 1024;

/// An engine fault carries no JavaScript exception text, which can contain the assertion.
#[derive(Debug, thiserror::Error)]
#[error("the local passkey verifier could not run")]
pub(crate) struct PasskeyCheckError;

/// Checks the assertion on a blocking thread and drops its runtime before returning.
pub(crate) async fn verify_passkey(
    check: &AuthenticationCheck<'_>,
) -> Result<bool, PasskeyCheckError> {
    let options = serde_json::to_string(check).map_err(|_error| PasskeyCheckError)?;
    let verdict = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current()
            .block_on(run_check(options))
            .map_err(|_error| PasskeyCheckError)
    })
    .await
    .map_err(|_error| PasskeyCheckError)??;
    read_verdict::<serde_json::Value>(&verdict)
        .map(|verified| verified.is_some())
        .map_err(|_error| PasskeyCheckError)
}

async fn run_check(options: String) -> rquickjs::Result<String> {
    let runtime = AsyncRuntime::new()?;
    runtime.set_memory_limit(HEAP_LIMIT).await;
    let context = AsyncContext::full(&runtime).await?;
    context
        .async_with(async |context| {
            llrt_buffer::init(&context)?;
            llrt_util::init(&context)?;
            llrt_crypto::init(&context)?;
            let (module, ready) = Module::declare(context.clone(), "passkey", ENGINE)?.eval()?;
            ready.into_future::<()>().await?;
            let verify: Function = module.get("verifyAuthentication")?;
            let verdict: Promise = verify.call((options,))?;
            verdict.into_future::<String>().await
        })
        .await
}
