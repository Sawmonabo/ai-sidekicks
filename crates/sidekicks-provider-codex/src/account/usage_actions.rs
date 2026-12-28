//! Earned resets and workspace requests belong to one `ChatGPT` sign-in. A default-account change
//! cannot replace the selected home, including on retry.

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::Deserialize;
use sidekicks_contracts::provider::account::methods::{
    ProviderUsageResetOutcome, ProviderUsageResetRequest, ProviderUsageResets,
    ProviderWorkspaceEmailKind, ProviderWorkspaceEmailOutcome,
};
use sidekicks_contracts::provider::account::record::ProviderAuthMode;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::usage_actions::ProviderUsageActionLegs;
use sidekicks_provider::driver::contract::error::DriverError;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::auth_file::read_codex_auth_file;
use super::{CodexAccountLegs, switch};
use crate::app_server_protocol::{
    ACCOUNT_RATE_LIMIT_RESET_CREDIT_CONSUME_METHOD, ACCOUNT_SEND_ADD_CREDITS_NUDGE_EMAIL_METHOD,
    AddCreditsNudgeCreditType, ConsumeAccountRateLimitResetCreditParams,
    SendAddCreditsNudgeEmailParams,
};
use crate::auth_status::{
    CODEX_ACCOUNT_READ_TIMEOUT, CodexAccountReading, read_codex_account_state, read_codex_auth_mode,
};
use crate::service::command::catalog::CatalogLogin;
use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::service::registry::account_home_read::HeldServiceOnHome;
use crate::session::errors::CodexError;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexRequests, read_codex_object,
};

#[derive(Deserialize)]
struct Redemption {
    outcome: Outcome,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Outcome {
    Reset,
    AlreadyRedeemed,
    NothingToReset,
    NoCredit,
}

#[derive(Deserialize)]
struct Email {
    status: EmailStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum EmailStatus {
    Sent,
    CooldownActive,
}

struct UsageHome {
    held: HeldServiceOnHome,
    connection: Arc<CodexAppServerConnection>,
    login: CatalogLogin,
    workspace: String,
}

impl ProviderUsageActionLegs for CodexAccountLegs {
    fn auth_mode(&self) -> ProviderAuthMode {
        ProviderAuthMode::OauthSubscription
    }

    fn list<'a>(
        &'a self,
        account: &'a RegisteredAccount,
        folders: &'a ProviderAccountFolders,
        cancellation: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProviderUsageResets, DriverError>> {
        async move {
            let selected = UsageHome::select(self, account, folders, cancellation).await?;
            selected
                .read(self, account, folders, Some(cancellation))
                .await?
                .ok_or_else(unavailable)
        }
        .boxed()
    }

    fn notify_workspace<'a>(
        &'a self,
        account: &'a RegisteredAccount,
        folders: &'a ProviderAccountFolders,
        kind: ProviderWorkspaceEmailKind,
        cancellation: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProviderWorkspaceEmailOutcome, DriverError>> {
        async move {
            let selected = UsageHome::select(self, account, folders, cancellation).await?;
            let credit_type = match kind {
                ProviderWorkspaceEmailKind::NotifyOwner => AddCreditsNudgeCreditType::Credits,
                ProviderWorkspaceEmailKind::RequestIncrease => {
                    AddCreditsNudgeCreditType::UsageLimit
                }
            };
            selected
                .call(
                    account,
                    folders,
                    Some(cancellation),
                    CODEX_REQUEST_TIMEOUT,
                    async |requests| {
                        let reply = requests
                            .request(
                                ACCOUNT_SEND_ADD_CREDITS_NUDGE_EMAIL_METHOD,
                                &SendAddCreditsNudgeEmailParams { credit_type },
                            )
                            .await
                            .map_err(|error| request_failed(&error))?;
                        let email =
                            read_codex_object::<Email>(reply.get()).ok_or_else(unavailable)?;
                        Ok(match email.status {
                            EmailStatus::Sent => ProviderWorkspaceEmailOutcome::Sent {},
                            EmailStatus::CooldownActive => {
                                ProviderWorkspaceEmailOutcome::CooldownActive {}
                            }
                        })
                    },
                )
                .await
        }
        .boxed()
    }

    fn redeem<'a>(
        &'a self,
        account: &'a RegisteredAccount,
        folders: &'a ProviderAccountFolders,
        request: &'a ProviderUsageResetRequest,
        cancellation: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ProviderUsageResetOutcome, DriverError>> {
        async move {
            let selected = UsageHome::select(self, account, folders, cancellation).await?;
            let registry = self.accounts()?;
            let answer = selected
                .consume(account, folders, request, cancellation)
                .await;
            // Never infer the balance from the outcome. A lost reply can mean it was
            // spent, and a failed follow-up cannot undo an acknowledged redemption.
            let fresh = if answer.is_ok() {
                selected.read(self, account, folders, None).await
            } else {
                Ok(None)
            };
            if (answer.is_err() || fresh.is_err())
                && registry.record_reset_credits(account, None).await.is_err()
            {
                tracing::warn!("The last reset count could not be cleared after a Codex request.");
            }
            let outcome = answer?;
            Ok(match outcome {
                Outcome::Reset | Outcome::AlreadyRedeemed => ProviderUsageResetOutcome::Reset {
                    available_count: fresh.ok().flatten().map(|summary| summary.available_count),
                },
                Outcome::NothingToReset => ProviderUsageResetOutcome::NothingToReset {},
                Outcome::NoCredit => ProviderUsageResetOutcome::NoCredit {},
            })
        }
        .boxed()
    }
}

impl UsageHome {
    async fn select(
        legs: &CodexAccountLegs,
        account: &RegisteredAccount,
        folders: &ProviderAccountFolders,
        cancellation: &CancellationToken,
    ) -> Result<Self, DriverError> {
        let home = CodexServiceHome {
            codex_home: folders.configuration_folder.clone(),
            kind: CodexHomeKind::Account(account.account_id.clone()),
        };
        let held = legs.registry.hold_credential_service(home, folders).await?;
        held.verify().await?;
        let service = held.service();
        let connection = service.connection()?;
        let login = CatalogLogin::capture(service, &connection)?;
        let workspace = workspace(folders).await?;
        let selected = Self {
            held,
            connection,
            login,
            workspace,
        };
        let (status, _) = selected
            .call(
                account,
                folders,
                Some(cancellation),
                CODEX_ACCOUNT_READ_TIMEOUT,
                async |requests| {
                    Ok(read_codex_account_state(requests, CODEX_ACCOUNT_READ_TIMEOUT).await?)
                },
            )
            .await?;
        if !matches!(status, CodexAccountReading::SignedIn {kind, ..} if read_codex_auth_mode(&kind) == legs.auth_mode())
        {
            return Err(unavailable());
        }
        Ok(selected)
    }

    async fn verify(&self, folders: &ProviderAccountFolders) -> Result<(), DriverError> {
        self.held.verify().await?;
        if self.workspace != workspace(folders).await? {
            return Err(unavailable());
        }
        self.login.verify(self.held.service())?;
        Ok(())
    }

    // A sign-in can change while an operation waits for the socket. Carry its
    // original registration, payer, dial and folders to each actual dispatch.
    async fn call<T>(
        &self,
        account: &RegisteredAccount,
        folders: &ProviderAccountFolders,
        cancellation: Option<&CancellationToken>,
        timeout: Duration,
        act: impl AsyncFnOnce(CodexRequests<'_>) -> Result<T, DriverError>,
    ) -> Result<T, DriverError> {
        self.verify(folders).await?;
        let service = self.held.service();
        let check = service.launch_check().ok_or_else(unavailable)?;
        let mut guards = self.login.guards(true);
        guards.extend(cancellation);
        let payer = || service.hold_payer(&account.account_id, &self.connection);
        let requests = CodexRequests::selected(
            &self.connection,
            &guards,
            Some(&check.folders),
            Instant::now() + timeout,
        )
        .for_payer(&payer)?;
        act(requests).await
    }

    async fn read(
        &self,
        legs: &CodexAccountLegs,
        account: &RegisteredAccount,
        folders: &ProviderAccountFolders,
        list: Option<&CancellationToken>,
    ) -> Result<Option<ProviderUsageResets>, DriverError> {
        let read = self
            .call(
                account,
                folders,
                list,
                CODEX_REQUEST_TIMEOUT,
                async |requests| {
                    Ok(legs
                        .rate_limits
                        .read_for_account(
                            self.held.service(),
                            requests,
                            Some(&self.workspace),
                            list.is_some(),
                        )
                        .await?)
                },
            )
            .await?;
        self.verify(folders).await?;
        legs.accounts()?
            .record_reset_credits(
                account,
                read.reset_credits
                    .as_ref()
                    .map(|summary| summary.available_count),
            )
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        switch::hand_switching_service_again(legs, &account.account_id, folders).await?;
        Ok(read.reset_credits)
    }

    async fn consume(
        &self,
        account: &RegisteredAccount,
        folders: &ProviderAccountFolders,
        request: &ProviderUsageResetRequest,
        cancellation: &CancellationToken,
    ) -> Result<Outcome, DriverError> {
        self.call(
            account,
            folders,
            Some(cancellation),
            CODEX_REQUEST_TIMEOUT,
            async |requests| {
                let reply = requests
                    .request(
                        ACCOUNT_RATE_LIMIT_RESET_CREDIT_CONSUME_METHOD,
                        &ConsumeAccountRateLimitResetCreditParams {
                            credit_id: Some(request.credit_id.as_str().to_owned()),
                            idempotency_key: request.idempotency_key.as_str().to_owned(),
                        },
                    )
                    .await
                    .map_err(|error| request_failed(&error))?;
                Ok(read_codex_object::<Redemption>(reply.get())
                    .ok_or_else(unavailable)?
                    .outcome)
            },
        )
        .await
    }
}

async fn workspace(folders: &ProviderAccountFolders) -> Result<String, DriverError> {
    read_codex_auth_file(folders)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .and_then(|read| read.workspace)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(unavailable)
}

const UNCONFIRMED: &str = "Codex could not confirm the selected usage action.";

fn unavailable() -> DriverError {
    DriverError::Internal(UNCONFIRMED.into())
}

// A provider refusal can contain account details. Keep the sanitized cause
// behind the same public failure as an unconfirmed receipt.
fn request_failed(error: &CodexError) -> DriverError {
    DriverError::Internal(Box::new(CodexError::transport_failure(
        UNCONFIRMED,
        RedactedError::new(error),
    )))
}
