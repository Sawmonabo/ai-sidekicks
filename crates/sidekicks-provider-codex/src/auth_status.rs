//! Codex's sign-in state as `account/read` reports it, read into the account signed in, the
//! sign-in read that tells a failed resume needing a new sign-in from one needing recovery, and the
//! renewing read that has Codex renew a home's sign-in.

use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAuthMode;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_provider::lenient_json::read_lenient;

use crate::app_server_protocol::{ACCOUNT_READ_METHOD, GetAccountParams};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, CodexRequests, read_codex_object};
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// How long an account read after a sign-in or beside a limits read waits: it reads the home's
/// local sign-in and gates nothing.
pub(crate) const CODEX_ACCOUNT_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a failed resume's sign-in read waits; short, so it never delays the failure.
const CODEX_RESUME_AUTH_CLASSIFICATION_TIMEOUT: Duration = Duration::from_secs(2);

/// The members of an `account/read` reply the readers take; the account's email and plan are kept
/// only to name the account on its row, never logged.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountReadReply {
    #[serde(default, with = "serde_with::rust::double_option")]
    #[expect(
        clippy::option_option,
        reason = "an absent account and a `null` one are two different answers"
    )]
    account: Option<Option<Box<RawValue>>>,
    #[serde(default, deserialize_with = "read_lenient")]
    requires_openai_auth: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    user_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    workspace_routing: Option<WorkspaceRouting>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceRouting {
    #[serde(default, deserialize_with = "read_lenient")]
    chatgpt_account_id: Option<String>,
}

sidekicks_provider::lenient_object!(WorkspaceRouting);

/// Account identifiers used to scope thread ownership, plugins and managed sign-ins.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AccountScope {
    /// The user reported by Codex, when available.
    pub(crate) user: Option<String>,
    /// The workspace account reported by Codex, when available.
    pub(crate) account: Option<String>,
}

impl AccountReadReply {
    fn scope(self) -> AccountScope {
        AccountScope {
            user: self.user_id.filter(|id| !id.is_empty()),
            account: self
                .workspace_routing
                .and_then(|route| route.chatgpt_account_id),
        }
    }
}

async fn current_account(
    connection: CodexRequests<'_>,
    timeout: Duration,
) -> Result<Option<AccountReadReply>, CodexError> {
    let reply = request_account(connection, false, timeout).await?;
    Ok(read_codex_object(reply.get()))
}

/// The members of an account the readers take: its sign-in kind, a closed tag, its email and its
/// plan, each read as text and dropped where it is anything else.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountKind {
    #[serde(rename = "type")]
    kind: Option<Value>,
    #[serde(default, deserialize_with = "read_lenient")]
    email: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    plan_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    workspace_name: Option<String>,
}

/// The account an `account/read` reply names.
pub(crate) enum CodexAccountReading {
    /// An account is signed in: its sign-in kind as Codex names it, and the email and plan it
    /// names.
    SignedIn {
        /// The sign-in kind, `chatgpt`, `apiKey` or `amazonBedrock` at the pinned release.
        kind: String,
        /// The account's email, where it names a non-empty one.
        email: Option<String>,
        /// The account's plan in Codex's word, where it names a non-empty one.
        plan: Option<String>,
        /// Routing identity from this same reply, independent of the displayed plan.
        scope: AccountScope,
        /// Workspace label for display only.
        workspace_name: Option<String>,
    },
    /// No account is signed in.
    SignedOut,
    /// The reply could not be read, so it says nothing of the sign-in.
    Unreadable,
}

/// How an account Codex names by the sign-in `kind` signs in: a `ChatGPT` sign-in is a
/// subscription, an API key is one, a Bedrock sign-in comes from elsewhere, and any other kind is
/// unknown.
pub(crate) fn read_codex_auth_mode(kind: &str) -> ProviderAuthMode {
    match kind {
        "chatgpt" => ProviderAuthMode::OauthSubscription,
        "apiKey" => ProviderAuthMode::ApiKey,
        "amazonBedrock" => ProviderAuthMode::External,
        _ => ProviderAuthMode::Unknown,
    }
}

/// Asks `connection` for the account signed in, without a refresh, waiting at most `timeout`.
/// Fails as the request does; a reply it cannot read answers `Unreadable`.
pub(crate) async fn read_codex_account(
    connection: &CodexAppServerConnection,
    timeout: Duration,
) -> Result<CodexAccountReading, CodexError> {
    let (account, _) = read_codex_account_state(connection, timeout).await?;
    Ok(account)
}

/// Read the account and whether the default provider requires `OpenAI` authentication.
/// Fails as the request does. A missing or malformed requirement stays unknown.
pub(crate) async fn read_codex_account_state<'a>(
    connection: impl Into<CodexRequests<'a>>,
    timeout: Duration,
) -> Result<(CodexAccountReading, Option<bool>), CodexError> {
    let Some(reply) = current_account(connection.into(), timeout).await? else {
        return Ok((CodexAccountReading::Unreadable, None));
    };
    let requires_openai_auth = reply.requires_openai_auth;
    let account = match &reply.account {
        Some(Some(account)) => match read_codex_object::<AccountKind>(account.get()) {
            Some(AccountKind {
                kind: Some(Value::String(kind)),
                email,
                plan_type,
                workspace_name,
            }) if !kind.is_empty() => CodexAccountReading::SignedIn {
                kind,
                email: email.filter(|email| !email.is_empty()),
                plan: plan_type.filter(|plan| !plan.is_empty()),
                scope: reply.scope(),
                workspace_name,
            },
            Some(_) | None => CodexAccountReading::Unreadable,
        },
        Some(None) => CodexAccountReading::SignedOut,
        None => CodexAccountReading::Unreadable,
    };
    Ok((account, requires_openai_auth))
}

/// The provider's current history scope, read without refreshing the sign-in.
/// Fail on transport errors. Missing identifiers cannot establish a restricted owner.
pub(crate) async fn history_scope(
    connection: &CodexAppServerConnection,
) -> Result<AccountScope, CodexError> {
    current_account(connection.into(), CODEX_ACCOUNT_READ_TIMEOUT)
        .await?
        .map(AccountReadReply::scope)
        .ok_or_else(|| crate::transport::connection::unreadable_reply(ACCOUNT_READ_METHOD))
}

/// Identify the terminal account on a remote plugin listing without refreshing its login.
/// A local plugin never depends on this reading.
pub(crate) async fn plugin_account(
    connection: &CodexAppServerConnection,
) -> Result<Option<sidekicks_contracts::plugin::PluginToken>, CodexError> {
    let Some(reply) = current_account(connection.into(), CODEX_ACCOUNT_READ_TIMEOUT).await? else {
        return Ok(None);
    };
    let Some(Some(account)) = &reply.account else {
        return Ok(None);
    };
    let Some(identity) = read_codex_object::<AccountKind>(account.get()) else {
        return Ok(None);
    };
    if identity.kind.as_ref().and_then(Value::as_str) != Some("chatgpt") {
        return Ok(None);
    }
    let scope = reply.scope();
    let email = identity.email.filter(|value| !value.is_empty());
    if scope.user.is_none() && email.is_none() {
        return Ok(None);
    }
    sidekicks_provider::driver::plugin::plugin_revision((
        scope.user,
        email,
        scope.account,
        identity.workspace_name,
    ))
    .map(Some)
    .map_err(CodexError::Driver)
}

/// Asks `connection`'s service to renew the sign-in it holds, waiting at most `timeout`: Codex
/// renews it with its own refresh token under its own refresh lock and writes what it got to its
/// home's `auth.json`. Its reply is not read, since Codex does not report the renewal there; the
/// caller reads the home's `auth.json` again. Fails as the request does.
pub(crate) async fn renew_codex_sign_in(
    connection: &CodexAppServerConnection,
    timeout: Duration,
) -> Result<(), CodexError> {
    request_account(connection.into(), true, timeout).await?;
    Ok(())
}

/// Tells a failed resume that needs a new sign-in from one that needs recovery. Only a refusal the
/// service itself answered, on a service still up, asks the service again, since asking a wedged
/// one would wait out a second deadline; anything short of a signed-out reading is recovery, and a
/// read that failed is reported.
pub(crate) async fn classify_codex_resume_recovery_condition(
    service: &CodexService,
    failure: &CodexError,
) -> RecoveryCondition {
    if !matches!(failure, CodexError::ProviderRequest { .. }) {
        return RecoveryCondition::RecoveryNeeded;
    }
    let Ok(connection) = service.connection() else {
        return RecoveryCondition::RecoveryNeeded;
    };
    match read_codex_account(&connection, CODEX_RESUME_AUTH_CLASSIFICATION_TIMEOUT).await {
        Ok(CodexAccountReading::SignedOut) => RecoveryCondition::ReauthRequired,
        Ok(CodexAccountReading::SignedIn { .. } | CodexAccountReading::Unreadable) => {
            RecoveryCondition::RecoveryNeeded
        }
        Err(error) => {
            CodexTransportDiagnostic::ResumeAuthClassificationFailed {
                error: Box::new(error),
            }
            .report();
            RecoveryCondition::RecoveryNeeded
        }
    }
}

// Sends `account/read`, which answers the sign-in Codex holds without touching a conversation,
// renewing the sign-in only where `refresh_token`: the providers rotate refresh tokens single-use,
// so only the renewer, under the home's hold, asks for one, and a read that only checks never ends
// the sign-in it checks.
async fn request_account(
    connection: CodexRequests<'_>,
    refresh_token: bool,
    timeout: Duration,
) -> Result<Box<RawValue>, CodexError> {
    connection
        .request_within(
            ACCOUNT_READ_METHOD,
            &GetAccountParams {
                refresh_token: Some(refresh_token),
            },
            timeout,
        )
        .await
}
