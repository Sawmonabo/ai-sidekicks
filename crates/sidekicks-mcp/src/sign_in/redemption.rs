//! The browser's return to one sign-in attempt: the issuer check, then the code's redemption.
//!
//! - **The issuer check** runs on every callback, a code or an error alike. A callback whose `iss`
//!   is not the server's, or that leaves `iss` out where the server says it always sends one, is
//!   refused with 400 and the attempt keeps waiting, so a forged return cannot end the real one and
//!   no token request is sent for it.
//! - **No scope, once.** The first error a callback that passes carries, where the daemon picked
//!   the scopes, sends the browser on to a new page asking for no scope; the attempt keeps waiting
//!   on that page's `state`.
//! - **Settling.** A callback claims the authorization once. A newer launch or sign-out can
//!   still retire its receiver and prevent the save. An error marks the daemon's own client
//!   unfinished so the next press goes to a provider's flow. A code is exchanged through the
//!   attempt's manager, which keeps the tokens through the attempt's credential store, marking the
//!   server signed in. Either way the attempt appends its one completion event and the browser is
//!   sent to its result page; the attempt, and with it the listener, goes once that page has been
//!   served.

use std::sync::{Arc, Mutex, Weak};

use futures::future::BoxFuture;
use rmcp::transport::auth::AuthError;
use sidekicks_std::mutex_lock::lock;

use crate::oauth::redirect_receiver::{
    AuthorizationResponse, CallbackAnswer, REDEMPTION_BOUND, RedirectCallback,
    RedirectCallbackOwner, RedirectReceiver, ResultPage,
};
use crate::sign_in::address_digest::ServerAddressDigest;
use crate::sign_in::completion_event::{SignInFailureReason, append_sign_in_completed};
use crate::sign_in::credential_store::SignInGeneration;
use crate::sign_in::service::SignInService;
use crate::sign_in::service::attempt::SignInAttempt;

/// The issuer a callback must name (RFC 9207), as the server's metadata gave it at the launch.
#[derive(Clone, Debug)]
pub(crate) struct ExpectedIssuer {
    issuer: Option<String>,
    is_required: bool,
}

/// The owner of one attempt's receiver: it checks each callback's issuer and settles the attempt
/// on the first one that passes.
pub(crate) struct AttemptRedemption {
    service: Weak<SignInService>,
    digest: ServerAddressDigest,
    generation: SignInGeneration,
    expected_issuer: ExpectedIssuer,
    // Keep the receiver through the result page so its answer reaches the browser.
    settled: Mutex<Option<RedirectReceiver>>,
}

impl ExpectedIssuer {
    /// The check for a server whose metadata names `issuer`, which sends `iss` with every response
    /// when `is_required`.
    pub(crate) fn new(issuer: Option<String>, is_required: bool) -> Self {
        Self {
            issuer,
            is_required,
        }
    }

    // Whether a callback naming `received` passes, by the same table the token exchange applies:
    // an `iss` must equal the issuer, an issuer the metadata never named admits no `iss`, and a
    // missing `iss` passes only where the server does not say it always sends one.
    fn admits(&self, received: Option<&str>) -> bool {
        match (self.issuer.as_deref(), received) {
            (Some(expected), Some(received)) => expected == received,
            (None, Some(_)) => false,
            (Some(_) | None, None) => !self.is_required,
        }
    }
}

impl AttemptRedemption {
    /// The owner of attempt `generation`, kept by `service` under `digest`, whose
    /// callbacks must name `expected_issuer`.
    pub(crate) fn new(
        service: Weak<SignInService>,
        digest: ServerAddressDigest,
        generation: SignInGeneration,
        expected_issuer: ExpectedIssuer,
    ) -> Self {
        Self {
            service,
            digest,
            generation,
            expected_issuer,
            settled: Mutex::new(None),
        }
    }
}

impl AttemptRedemption {
    // Opens the attempt's one more page asking for no scope, where it keeps one, and waits on
    // that page's `state`: `None` where it keeps none, or where the page could not be opened,
    // which settles the return as the failure it carried.
    async fn restart_without_scopes(&self, service: &SignInService) -> Option<CallbackAnswer> {
        let (manager, retry, review) =
            service.change_attempt(&self.digest, self.generation, |attempt| {
                let attempt = attempt.as_mut()?;
                Some((
                    Arc::clone(&attempt.manager),
                    attempt.scope_retry.take()?,
                    attempt.review.clone(),
                ))
            })?;
        review.check().await.ok()?;
        let page = match retry.open_page(&manager).await {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "an MCP sign-in's page asking for no scope did not open"
                );
                return None;
            }
        };
        let expected_state = page.expected_state.clone();
        service.change_attempt(&self.digest, self.generation, |attempt| {
            attempt.as_mut()?.expected_state = expected_state;
            Some(())
        })?;
        tracing::info!(
            "the authorization server sent an MCP sign-in back with an error for the scopes the \
             daemon picked, so it asks again for none"
        );
        Some(CallbackAnswer::Restart {
            browser_url: page.browser_url,
            expected_state: page.expected_state,
        })
    }
}

impl RedirectCallbackOwner for AttemptRedemption {
    fn answer(&self, callback: RedirectCallback) -> BoxFuture<'_, CallbackAnswer> {
        Box::pin(async move {
            if !self.expected_issuer.admits(callback.issuer.as_deref()) {
                return CallbackAnswer::Reject;
            }
            // An attempt already ended (replaced, past its life, signed out or stopped) appends
            // nothing and its receiver is closing; one being settled by an earlier callback keeps
            // the receiver waiting for that settling's answer.
            let Some(service) = self.service.upgrade() else {
                return CallbackAnswer::Reject;
            };
            if matches!(callback.response, AuthorizationResponse::Error { .. })
                && let Some(answer) = self.restart_without_scopes(&service).await
            {
                return answer;
            }
            let Some(attempt) = service.change_attempt(&self.digest, self.generation, Option::take)
            else {
                return CallbackAnswer::Reject;
            };
            // Settled on a task of its own, so a browser that leaves mid-exchange still gets its
            // sign-in kept and its one event appended.
            let settling = tokio::spawn(settle(
                Arc::clone(&service),
                self.digest.clone(),
                self.generation,
                attempt,
                callback,
            ));
            match settling.await {
                Ok(None) => CallbackAnswer::Reject,
                Ok(Some((page, receiver))) => {
                    *lock(&self.settled) = Some(receiver);
                    CallbackAnswer::Page(page)
                }
                Err(error) => {
                    tracing::error!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "an MCP sign-in's settling task failed"
                    );
                    *lock(&self.settled) =
                        service.finish_attempt(&self.digest, self.generation, false);
                    CallbackAnswer::Page(ResultPage::NotFinished)
                }
            }
        })
    }
}

// Settles the taken attempt on `callback`: redeems a code, or marks that the daemon's own client
// did not finish on an error, appends the one completion event, and answers the result page with
// the receiver to keep. A replaced attempt answers nothing.
async fn settle(
    service: Arc<SignInService>,
    digest: ServerAddressDigest,
    generation: SignInGeneration,
    attempt: SignInAttempt,
    callback: RedirectCallback,
) -> Option<(ResultPage, RedirectReceiver)> {
    let failure = match callback.response {
        AuthorizationResponse::Error { .. } => {
            tracing::info!("the authorization server sent an MCP sign-in back with an error");
            Some(SignInFailureReason::CallbackCarriedError)
        }
        AuthorizationResponse::Code(_)
            if attempt.review.check().await.is_err()
                || service.custody.generation(&digest) != generation =>
        {
            Some(SignInFailureReason::CodeNotRedeemed)
        }
        AuthorizationResponse::Code(code) => redeem(&attempt, &code, callback.issuer.as_deref())
            .await
            .err(),
    };
    let receiver = service.finish_attempt(&digest, generation, false)?;
    if matches!(failure, Some(SignInFailureReason::CallbackCarriedError)) {
        service.mark_unfinished_logged(&digest).await;
    }
    if let Err(error) = append_sign_in_completed(
        &service.events,
        &attempt.review.source.binding,
        &attempt.client_idempotency_key,
        failure,
    )
    .await
    {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "an MCP sign-in's completion event was not appended"
        );
    }
    let page = match failure {
        None => ResultPage::SignedIn,
        Some(_) => ResultPage::NotFinished,
    };
    Some((page, receiver))
}

// Exchanges `code` for tokens through the attempt's manager, which checks `issuer` once more and
// keeps the tokens through the attempt's credential store.
async fn redeem(
    attempt: &SignInAttempt,
    code: &str,
    issuer: Option<&str>,
) -> Result<(), SignInFailureReason> {
    let exchange =
        attempt
            .manager
            .exchange_code_for_token_with_issuer(code, &attempt.expected_state, issuer);
    match tokio::time::timeout(REDEMPTION_BOUND, exchange).await {
        Ok(Ok(_token)) => Ok(()),
        Ok(Err(error)) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "an MCP sign-in's code was not redeemed and kept"
            );
            // rmcp's error is open to new variants, so only the store's refusal is named.
            Err(if matches!(error, AuthError::CredentialStoreError(_)) {
                SignInFailureReason::SignInNotSaved
            } else {
                SignInFailureReason::CodeNotRedeemed
            })
        }
        Err(elapsed) => {
            tracing::warn!(
                error = &elapsed as &(dyn std::error::Error + 'static),
                "an MCP sign-in's code exchange did not finish in time"
            );
            Err(SignInFailureReason::DidNotFinishInTime)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use reqwest::Url;
    use rstest::rstest;
    use secrecy::{ExposeSecret, SecretString};
    use serde_json::Value;
    use sidekicks_contracts::mcp::server::config::McpServerAddress;
    use sidekicks_provider::captured_logs::CapturedLogs;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;

    use crate::sign_in::service::{AddressedServer, OwnerIssuedClient, SignInServer, SignInTarget};
    use crate::sign_in::test_service::{
        FakeServerAnswers, REGISTERED_CLIENT_SECRET, addressed_target, harness, launch_to_browser,
        serve_authorization_server,
    };

    const FORGED_ISSUER: &str = "http://attacker.example";

    // The browser URL's parameter `name`.
    fn parameter(browser_url: &Url, name: &str) -> String {
        browser_url
            .query_pairs()
            .find_map(|(key, value)| (key == name).then(|| value.into_owned()))
            .expect("the browser address names the parameter")
    }

    // Sends the browser's return to the attempt behind `browser_url` with the parameters
    // `parameters` beside its `state`, and answers the status and the `Location`.
    async fn return_to(browser_url: &Url, parameters: &[(&str, &str)]) -> (String, Option<String>) {
        let mut callback =
            Url::parse(&parameter(browser_url, "redirect_uri")).expect("the redirect is a URL");
        callback
            .query_pairs_mut()
            .extend_pairs(parameters)
            .append_pair("state", &parameter(browser_url, "state"));
        let host = format!(
            "{}:{}",
            callback.host_str().expect("a host"),
            callback.port().expect("a port")
        );
        let request = format!(
            "GET {}?{} HTTP/1.1\r\nHost: {host}\r\n\r\n",
            callback.path(),
            callback.query().expect("a query")
        );
        let mut stream = TcpStream::connect(&host)
            .await
            .expect("the receiver accepts");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("the request is written");
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(40), stream.read_to_end(&mut answer))
            .await
            .expect("the answer ends while the browser is held")
            .expect("the answer is read");
        let answer = String::from_utf8_lossy(&answer).into_owned();
        let status = answer.split(' ').nth(1).expect("a status line").to_owned();
        let location = answer.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("location")
                .then(|| value.trim().to_owned())
        });
        (status, location)
    }

    /// A callback naming another issuer, or none where the server says it always sends one, is
    /// refused with no token request, and the real callback after it still signs in with one
    /// success event, the secret the server issued the daemon's client kept with the sign-in.
    /// Killed by a check that skips error callbacks or the missing `iss` (the forged return
    /// settles the attempt, the real one gets 400), by an owner that settles before the check (a
    /// token request, or a failure event, for the forged return), and by a registration whose
    /// secret is not kept.
    #[rstest]
    #[case::a_code_from_another_issuer(&[("code", "forged-code"), ("iss", FORGED_ISSUER)])]
    #[case::a_code_without_its_issuer(&[("code", "forged-code")])]
    #[case::an_error_from_another_issuer(&[("error", "access_denied"), ("iss", FORGED_ISSUER)])]
    #[tokio::test]
    async fn a_return_from_another_issuer_is_refused_and_the_real_one_still_signs_in(
        #[case] forged: &[(&str, &str)],
    ) {
        let server = serve_authorization_server(FakeServerAnswers {
            is_issuer_in_response: true,
            ..FakeServerAnswers::default()
        })
        .await;
        let harness = harness().await;
        let browser_url = launch_to_browser(&harness, &addressed_target(&server.base)).await;
        let signed_in = harness.service.custody.signed_in_servers();

        let (status, _) = return_to(&browser_url, forged).await;

        assert_eq!(status, "400");
        assert_eq!(server.token_requests.load(Ordering::SeqCst), 0);
        assert_eq!(harness.completions(), Vec::<serde_json::Value>::new());

        let (status, location) = return_to(
            &browser_url,
            &[("code", "test-code"), ("iss", &server.base)],
        )
        .await;

        assert_eq!(status, "303");
        assert_eq!(location.as_deref(), Some("/signed-in"));
        assert_eq!(server.token_requests.load(Ordering::SeqCst), 1);
        let completions = harness.completions();
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0]["outcome"], "success");
        assert_eq!(completions[0]["provider"], "provider-a");
        assert_eq!(completions[0]["scope"], "user");
        assert_eq!(completions[0]["serverName"], "docs");
        assert!(completions[0].get("failureReason").is_none());
        let address = McpServerAddress::new(&server.base).expect("a server address");
        assert!(
            signed_in
                .borrow()
                .contains(&harness.service.custody.test_digest(&address).await)
        );
        let held = harness
            .service
            .custody
            .test_held_store(&address)
            .await
            .held()
            .await
            .expect("the keychain answers")
            .expect("the sign-in is kept");
        assert_eq!(
            held.client_secret.as_ref().map(ExposeSecret::expose_secret),
            Some(REGISTERED_CLIENT_SECRET)
        );
    }

    /// A client its owner issued with a secret signs in with that secret: the code's exchange
    /// sends it beside the owner's id, and the keychain keeps not it but the binding its secret
    /// is read through again for each renewal, while no event, no row or file of the database
    /// and no log line carries it. Killed by the owner's secret left off the client the exchange
    /// goes through (no `client_secret` in the token form), by the secret kept with the sign-in
    /// or its binding not kept, and by any event, row or log line that writes it.
    #[tokio::test]
    async fn an_owners_client_secret_reaches_the_token_endpoint_and_no_row_or_log() {
        const OWNER_CLIENT_SECRET: &str = "test-owner-client-secret";
        let (logs, _capture) = CapturedLogs::start();
        let server = serve_authorization_server(FakeServerAnswers {
            is_registration_refused: true,
            ..FakeServerAnswers::default()
        })
        .await;
        let harness = harness().await;
        let target = SignInTarget {
            server: SignInServer::Address(Box::new(AddressedServer::new(
                McpServerAddress::new(&server.base).expect("a server address"),
                Some(OwnerIssuedClient {
                    client_id: Some("owner-client".to_owned()),
                    client_secret: Some(SecretString::from(OWNER_CLIENT_SECRET)),
                    callback: None,
                }),
                None,
                None,
                false,
            ))),
            ..addressed_target(&server.base)
        };
        let browser_url = launch_to_browser(&harness, &target).await;

        let (status, location) = return_to(&browser_url, &[("code", "test-code")]).await;

        assert_eq!(status, "303");
        assert_eq!(location.as_deref(), Some("/signed-in"));
        let forms = server.token_forms.lock().expect("never poisoned").clone();
        assert_eq!(forms.len(), 1);
        for field in [
            ("client_id", "owner-client"),
            ("client_secret", OWNER_CLIENT_SECRET),
        ] {
            assert!(
                forms[0]
                    .iter()
                    .any(|(name, value)| (name.as_str(), value.as_str()) == field),
                "the token form carries {}",
                field.0
            );
        }
        let address = McpServerAddress::new(&server.base).expect("a server address");
        let held = harness
            .service
            .custody
            .test_held_store(&address)
            .await
            .held()
            .await
            .expect("the keychain answers")
            .expect("the sign-in is kept");
        assert!(
            held.client_secret.is_none(),
            "the owner's secret is not kept"
        );
        assert_eq!(
            held.owner_client.as_ref().map(|source| &source.binding),
            Some(&target.source.binding)
        );
        let completions = Value::from(harness.completions()).to_string();
        assert!(completions.contains("success"), "{completions}");
        assert!(!completions.contains(OWNER_CLIENT_SECRET), "{completions}");
        let database_folder = harness
            .database
            .path()
            .parent()
            .expect("the database sits in a folder")
            .to_owned();
        for file in std::fs::read_dir(&database_folder).expect("the database folder reads") {
            let path = file.expect("a database file is listed").path();
            let bytes = std::fs::read(&path).expect("a database file reads");
            assert!(
                !bytes
                    .windows(OWNER_CLIENT_SECRET.len())
                    .any(|window| window == OWNER_CLIENT_SECRET.as_bytes()),
                "{} holds the secret",
                path.display()
            );
        }
        assert!(!logs.text().contains(OWNER_CLIENT_SECRET));
    }
}
