//! Renew the credential Codex refused. A concurrent account change or later login invalidates
//! the answer. A dead renewal just after a switch opens a return to the previous account.
//! A key is handed back after the refusal. The same failed credential gets no second
//! provider renewal. A later sign-in can leave a new credential in the home. A timeout
//! refuses the reply while the shared renewal may still finish under the home lock.

use std::error::Error;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;

use crate::account::auth_file::{CodexAuthTokens, is_same_token};
use crate::server_requests::CodexTokenRefresher;
use crate::service::switching::CodexSwitchingAccount;
use crate::service::switching::hand_back::CodexHandBack;

/// How long a refresh's answer may take: Codex waits about 10 s for it.
const CODEX_TOKEN_REFRESH_BOUND: Duration = Duration::from_secs(8);

impl CodexTokenRefresher for CodexSwitchingAccount {
    fn refresh_tokens(&self) -> BoxFuture<'_, Option<CodexAuthTokens>> {
        async move {
            if let Ok(answer) =
                tokio::time::timeout(CODEX_TOKEN_REFRESH_BOUND, self.answer_refresh()).await
            {
                return answer;
            }
            tracing::warn!("a Codex token refresh was refused: its answer outlived its bound");
            None
        }
        .boxed()
    }
}

impl CodexSwitchingAccount {
    // The tokens a refresh is answered with, `None` for its refusal.
    async fn answer_refresh(&self) -> Option<CodexAuthTokens> {
        let revision = self.windows.revision();
        let (provider_account_id, refused) = self.carried_token()?;
        // A key carried has no token to renew; its home's tokens are never handed over it.
        let refused = refused?;
        let renewer = self.renewer.get()?;
        let renewal = renewer
            .renew(provider_account_id.clone(), refused.clone())
            .await
            .inspect_err(|error| report_refusal(error))
            .ok()?;
        let _hand = self.hands.lock().await;
        let (current, active) = self.carried_token()?;
        if current != provider_account_id
            || self.windows.revision() != revision
            || renewal.observation.superseded.is_cancelled()
        {
            return None;
        }
        let active = active?;
        match renewal.tokens {
            Some(tokens) => {
                if is_same_token(&tokens.access_token, &refused)
                    || renewer.is_dead(&provider_account_id, &tokens.access_token)
                    || !is_same_token(&active, &refused)
                        && !is_same_token(&active, &tokens.access_token)
                {
                    return None;
                }
                self.renew_carried_token(&provider_account_id, tokens.access_token.clone());
                Some(tokens)
            }
            None => {
                if !is_same_token(&active, &refused) {
                    return None;
                }
                // Refused right after a switch moved onto it: the previous account goes back, its
                // tokens the answer; a previous account on its key is handed back after a refusal.
                let hand_back = tokio::select! {
                    biased;
                    () = renewal.observation.superseded.cancelled() => return None,
                    result = self.hand_back(&provider_account_id) => result,
                };
                if let CodexHandBack::Tokens(previous_tokens) = hand_back {
                    return Some(previous_tokens);
                }
                // A key handed back after the refusal recovers the sessions, so no end is logged.
                if matches!(hand_back, CodexHandBack::NotHanded) {
                    tracing::warn!("a Codex token refresh was refused: its sign-in renews no more");
                }
                None
            }
        }
    }
}

// Logs why a refresh was refused; no error here carries a token.
fn report_refusal(error: &(dyn Error + 'static)) {
    tracing::warn!(error, "a Codex token refresh was refused");
}
