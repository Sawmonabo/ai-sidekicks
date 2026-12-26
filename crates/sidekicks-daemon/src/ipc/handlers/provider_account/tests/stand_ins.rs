//! The stand-ins the method inputs are built from: a status read that accepts every token, no
//! session to move a level of and a sign-in that never ends.

use std::error::Error;

use futures::FutureExt as _;
use futures::StreamExt as _;
use futures::future::BoxFuture;
use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::provider::account::sign_in::{
    PROVIDER_SIGN_IN_CODE_MAX_LEN, ProviderSignInArm,
};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::sign_in_attempt::SignInAttemptCancelStatus;
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::credential_home::CredentialHome;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::{
    ProviderSignInHandle, ProviderSignInInput, ProviderSignInLegs, ProviderSignInObservation,
    ProviderSignInStart, ProviderTokenStatusLegs,
};
use sidekicks_provider::driver::contract::error::DriverError;

use crate::orchestration::account_switch::SessionLevelMoves;

// A provider's status read that accepts every pasted token as an OAuth token.
pub(super) struct AcceptingStatusRead;

// No session runs here, so none has a level to move.
pub(super) struct NoSessions;

// A sign-in whose flow starts and never ends, so its account stays signing in.
pub(super) struct EndlessSignIn;

impl ProviderTokenStatusLegs for AcceptingStatusRead {
    fn read_token_status<'call>(
        &'call self,
        _provider_account_id: &'call ProviderAccountId,
        _folders: &'call ProviderAccountFolders,
        _token: &'call SecretString,
    ) -> BoxFuture<'call, Result<Option<ProviderAuthMode>, DriverError>> {
        async { Ok(Some(ProviderAuthMode::OauthToken)) }.boxed()
    }

    fn hand_resupplied_token<'call>(
        &'call self,
        _provider_account_id: &'call ProviderAccountId,
        _folders: &'call ProviderAccountFolders,
        _token: &'call SecretString,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        async { Ok(()) }.boxed()
    }
}

impl SessionLevelMoves for NoSessions {
    fn change_level(
        &self,
        _session_id: SessionId,
        _level: PermissionLevel,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async { Err("no session runs here".into()) }.boxed()
    }
}

impl ProviderSignInLegs for EndlessSignIn {
    fn start_sign_in<'call>(
        &'call self,
        _provider_account_id: ProviderAccountId,
        _home: CredentialHome,
        _arm: ProviderSignInArm,
        _start: &'call mut ProviderSignInStart,
    ) -> BoxFuture<'call, Result<ProviderSignInHandle, DriverError>> {
        async {
            Ok(ProviderSignInHandle {
                verification_uri: HttpsAddress::new("https://example.test/oauth/authorize")
                    .expect("an https address"),
                user_code: None,
                expires_at: None,
                is_browser_opened_by_provider: false,
                code_prompts: futures::stream::pending().boxed(),
                input: Box::new(EndlessSignIn),
                completion: futures::future::pending().boxed(),
            })
        }
        .boxed()
    }

    fn finish_sign_in(
        &self,
        _provider_account_id: ProviderAccountId,
        _home: Option<CredentialHome>,
    ) -> BoxFuture<'_, Result<Option<ProviderSignInObservation>, DriverError>> {
        unreachable!("the flow never ends")
    }
}

impl ProviderSignInInput for EndlessSignIn {
    fn write_code(
        &self,
        _code: FreeFormText<PROVIDER_SIGN_IN_CODE_MAX_LEN>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        unreachable!("no code is pasted")
    }

    fn cancel(&self) -> BoxFuture<'_, Result<SignInAttemptCancelStatus, DriverError>> {
        unreachable!("no sign-in is canceled")
    }
}
