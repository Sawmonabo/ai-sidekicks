//! The two Git forms share a model selection, a working folder comparison and a generation
//! pass. The answer is editable text only. No Git action or session turn follows from it.

use std::sync::Arc;

use futures::FutureExt as _;
use serde_json::{Value, json};
use sidekicks_contracts::git::hosting::GitHostKind;
use sidekicks_contracts::git::local::{
    GitChangeRequestTextGenerateResponse, GitCommitMessageGenerateResponse,
    GitGenerateFailedDetails, GitGenerateRefusedDetails,
};
use sidekicks_contracts::git::methods::{GitChangeRequestTextGenerate, GitCommitMessageGenerate};
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::draft::ProviderRefusedReason;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::driver::contract::error::{DriverError, read_provider_words};
use sidekicks_provider::driver::error_causes::read_provider_failure_words;
use sidekicks_queue::provider_session::account_starts::SessionAccountStarts;
use tokio_util::sync::CancellationToken;

use super::diff::Review;
use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::ipc::handlers::driver::DriverMethodSources;

mod comparison;
mod model;
mod passes;

struct Generate {
    review: Arc<Review>,
    sources: Arc<DriverMethodSources>,
    settings: Arc<MachineSettingsFile>,
    accounts: Arc<dyn SessionAccountStarts>,
}

#[derive(Clone, Copy)]
enum Form {
    Commit,
    ChangeRequest(GitHostKind),
}

/// Registers the read-only text generation requests, using the same session and account
/// services as the model list in Settings.
pub(crate) fn register(
    builder: &mut MethodRegistryBuilder,
    review: Arc<Review>,
    sources: Arc<DriverMethodSources>,
    settings: Arc<MachineSettingsFile>,
    accounts: Arc<dyn SessionAccountStarts>,
) -> Result<(), RegistrationError> {
    let generate = Arc::new(Generate {
        review,
        sources,
        settings,
        accounts,
    });
    let commit = Arc::clone(&generate);
    builder.register::<GitCommitMessageGenerate, _>(move |request, context: HandlerContext| {
        let service = Arc::clone(&commit);
        async move {
            let result = service
                .write(request.session_id, None, context.cancellation)
                .await?;
            Ok(GitCommitMessageGenerateResponse {
                subject: result.answer.title,
                body: result.answer.description,
                unread_paths: result.unread_paths,
            })
        }
        .boxed()
    })?;
    builder.register::<GitChangeRequestTextGenerate, _>(move |request, context: HandlerContext| {
        let service = Arc::clone(&generate);
        async move {
            let result = service
                .write(request.session_id, Some(request.base), context.cancellation)
                .await?;
            Ok(GitChangeRequestTextGenerateResponse {
                title: result.answer.title,
                description: result.answer.description,
                unread_paths: result.unread_paths,
            })
        }
        .boxed()
    })
}

impl Generate {
    async fn write(
        &self,
        session_id: SessionId,
        base: Option<GitRefName>,
        cancel: CancellationToken,
    ) -> Result<passes::Generated, HandlerError> {
        let stop = cancel.child_token();
        let _cancel_on_drop = stop.clone().drop_guard();
        let prepare = async {
            let choice = self.settings.read().await?.settings.commit_text_model;
            let (folder, lead, account) = self.snapshot(session_id, choice.as_ref()).await?;
            let (changes, owner) = self.comparison(session_id, folder, base.as_ref()).await?;
            let held = self
                .accounts
                .hold_account_free(account.clone())
                .await?
                .ok_or(HandlerError::Canceled)?;
            let model = self
                .model(session_id, &lead, choice.as_ref(), account, owner)
                .await?;
            Ok::<_, HandlerError>((changes, held, model))
        };
        let (changes, _held, model) = tokio::select! {
            () = cancel.cancelled() => return Err(HandlerError::Canceled),
            prepared = prepare => prepared?,
        };
        let result = model.write(changes, &stop).await;
        if stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        result
    }
}

fn generation_error(error: DriverError) -> HandlerError {
    let error = HandlerError::from(error);
    if let HandlerError::Refused(refusal) = &error {
        if matches!(
            refusal.code,
            RefusalCode::ProviderAccountNotAuthenticated
                | RefusalCode::ProviderAccountAllowanceExhausted
                | RefusalCode::ProviderTimeout
                | RefusalCode::ProviderNotInstalled
                | RefusalCode::SystemInternalError
        ) {
            return error;
        }
        if matches!(
            refusal.code,
            RefusalCode::ProviderAccountNotFound | RefusalCode::ProviderAccountNotRegistered
        ) {
            return DomainError::new(
                &refusal.message,
                RefusalCode::ProviderAccountNotAuthenticated,
            )
            .into();
        }
        if let Some(words) = refusal
            .detail
            .as_ref()
            .and_then(|fields| fields.get("providerFailureDetail"))
            .and_then(Value::as_str)
        {
            return failed(words).into();
        }
    }
    // Provider words belong in the response. Logging the driver error can echo private input.
    match read_provider_failure_words(&error) {
        Some(words) => failed(words.as_str()),
        None => failed(&error.to_string()),
    }
    .into()
}

fn failed(words: &str) -> DomainError {
    let detail = GitGenerateFailedDetails {
        provider_failure_detail: read_provider_words(words).unwrap_or_else(|| {
            read_provider_words("The provider did not return any text.").expect("nonempty")
        }),
    };
    DomainError::new("Couldn’t generate text", RefusalCode::GitGenerateFailed)
        .with_detail(json!(detail))
}

fn refused(words: &str) -> HandlerError {
    let detail = GitGenerateRefusedDetails {
        reason: ProviderRefusedReason::Value,
        provider_failure_detail: read_provider_words(words).unwrap_or_else(|| {
            read_provider_words("The provider declined the request.").expect("nonempty")
        }),
    };
    DomainError::new(
        "The provider declined the request",
        RefusalCode::GitGenerateRefused,
    )
    .with_detail(json!(detail))
    .into()
}
