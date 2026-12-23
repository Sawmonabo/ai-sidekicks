//! The OAuth routes through the relay's router: the pushed request, the code and refresh grants,
//! the revoke and the account's delete.

use std::sync::atomic::{AtomicU32, Ordering};

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use rstest::rstest;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use sidekicks_control_plane::server::router::{RequestId, SourceAddress};

use crate::helpers::{DpopKey, ORIGIN, Relay, call, post, start_relay};

const USER: &str = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
const MACHINE: &str = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a60";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const LOOPBACK: &str = "http://127.0.0.1:49152/callback";

// A machine key of 32 bytes of `seed`, in standard base64.
fn make_machine_key(seed: u8) -> String {
    base64::engine::general_purpose::STANDARD.encode([seed; 32])
}

// A form POST to `path` with `pairs`, a proof when given, from `address`.
fn post_form(
    path: &str,
    pairs: &[(&str, &str)],
    proof: Option<&str>,
    address: &str,
) -> Request<Body> {
    let mut body = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in pairs {
        body.append_pair(name, value);
    }
    let mut request = Request::post(path).header(CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(proof) = proof {
        request = request.header("DPoP", proof);
    }
    let mut request = request
        .body(Body::from(body.finish()))
        .expect("the request builds");
    request
        .extensions_mut()
        .insert(SourceAddress(address.to_owned()));
    request
        .extensions_mut()
        .insert(RequestId("ray-test".to_owned()));
    request
}

// An address no other request uses, so no test meets the routes' limit by accident.
fn fresh_address() -> String {
    static NEXT_ADDRESS: AtomicU32 = AtomicU32::new(0x0b00_0001);
    std::net::Ipv4Addr::from(NEXT_ADDRESS.fetch_add(1, Ordering::SeqCst)).to_string()
}

fn code_challenge() -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER))
}

// A pushed request under `key` for `redirect_uri`, with `extra` pairs added.
async fn push(
    relay: &Relay,
    key: &DpopKey,
    redirect_uri: &str,
    identity_seed: u8,
    extra: &[(&str, &str)],
    address: &str,
) -> (StatusCode, serde_json::Value) {
    let challenge = code_challenge();
    let state = make_code(0);
    let (identity_key, channel_key) = (make_machine_key(identity_seed), make_machine_key(0));
    let mut pairs = vec![
        ("client_id", "sidekicks"),
        ("started_from", "commandLine"),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("state", state.as_str()),
        ("machine_id", MACHINE),
        ("identity_key", identity_key.as_str()),
        ("channel_key", channel_key.as_str()),
        ("machine_name", "Desk"),
        ("platform", "linux"),
        ("service_version", "1.0.0"),
    ];
    pairs.extend_from_slice(extra);
    let proof = key.prove("/oauth/par", None);
    let (status, _, body) = call(
        &relay.router,
        post_form("/oauth/par", &pairs, Some(&proof), address),
    )
    .await;
    (status, body)
}

// Approves `request_uri` for the test's user with `code`, good for 60 seconds.
fn approve(relay: &Relay, request_uri: &str, code: &str) {
    relay.execute(&format!(
        "INSERT OR IGNORE INTO users (id, display_name, identity_ref) VALUES ('{USER}', 'Sam', 'dXNlci1vbmU')"
    ));
    let expires = Timestamp::now().as_second() + 60;
    relay.execute(&format!(
        "UPDATE authorization_requests SET approved_user_id = '{USER}', \
         authorization_code = '{code}', code_expires_at = {expires} \
         WHERE request_uri = '{request_uri}'"
    ));
}

// A code of the form a code takes, distinct per `seed`.
fn make_code(seed: u8) -> String {
    URL_SAFE_NO_PAD.encode([seed; 32])
}

async fn redeem(
    relay: &Relay,
    key: &DpopKey,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> (StatusCode, serde_json::Value) {
    let proof = key.prove("/oauth/token", None);
    let pairs = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", "sidekicks"),
        ("code_verifier", verifier),
    ];
    let request = post_form("/oauth/token", &pairs, Some(&proof), &fresh_address());
    let (status, _, body) = call(&relay.router, request).await;
    (status, body)
}

// A pushed request under `key`, approved with `code` and redeemed: the token reply.
async fn sign_in(relay: &Relay, key: &DpopKey, code: &str) -> serde_json::Value {
    let (status, pushed) = push(relay, key, LOOPBACK, 0, &[], &fresh_address()).await;
    assert_eq!(status, StatusCode::CREATED, "{pushed}");
    approve(relay, pushed["request_uri"].as_str().unwrap(), code);
    let (status, reply) = redeem(relay, key, code, VERIFIER, LOOPBACK).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    reply
}

async fn trade(
    relay: &Relay,
    key: &DpopKey,
    refresh_token: &str,
) -> (StatusCode, serde_json::Value) {
    let proof = key.prove("/oauth/token", None);
    let pairs = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", "sidekicks"),
    ];
    let request = post_form("/oauth/token", &pairs, Some(&proof), &fresh_address());
    let (status, _, body) = call(&relay.router, request).await;
    (status, body)
}

// The status a signed-in route answers `access_token` under `key`.
async fn call_signed_in(relay: &Relay, key: &DpopKey, access_token: &str) -> StatusCode {
    let path = "/webauthn.credential.revoke";
    let proof = key.prove(path, Some(access_token));
    let authorization = format!("DPoP {access_token}");
    let headers = [
        ("Authorization", authorization.as_str()),
        ("DPoP", proof.as_str()),
    ];
    let body = json!({ "passkeyId": "AAAA" });
    call(&relay.router, post(path, &body, &headers)).await.0
}

// The account's delete under `access_token` and `key`.
async fn call_delete(
    relay: &Relay,
    key: &DpopKey,
    access_token: &str,
) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
    let proof = key.prove("/account.delete", Some(access_token));
    let authorization = format!("DPoP {access_token}");
    let headers = [
        ("Authorization", authorization.as_str()),
        ("DPoP", proof.as_str()),
    ];
    call(&relay.router, post("/account.delete", &json!({}), &headers)).await
}

fn text(value: &serde_json::Value, name: &str) -> String {
    value[name].as_str().expect("a text member").to_owned()
}

// Kills dropping the code grant's key check and the pushed request's `dpop_jkt` check.
#[tokio::test]
async fn a_code_is_redeemed_only_under_the_key_that_pushed_it() {
    let relay = start_relay();
    let (key, other) = (DpopKey::generate(), DpopKey::generate());
    let (status, pushed) = push(&relay, &key, LOOPBACK, 0, &[], &fresh_address()).await;
    assert_eq!(status, StatusCode::CREATED, "{pushed}");
    let code = make_code(1);
    approve(&relay, pushed["request_uri"].as_str().unwrap(), &code);

    let (status, refused) = redeem(&relay, &other, &code, VERIFIER, LOOPBACK).await;
    assert_eq!(
        (status, &refused["error"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_dpop_proof"))
    );
    assert!(
        relay
            .query("SELECT family_id FROM refresh_token_families")
            .is_empty()
    );

    let (status, reply) = redeem(&relay, &key, &code, VERIFIER, LOOPBACK).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let bound = relay.query(
        "SELECT f.cnf_jkt = r.dpop_jkt AS bound FROM refresh_token_families f, \
         authorization_requests r",
    );
    assert_eq!(bound, vec![json!({ "bound": 1 })]);

    let first_jkt = relay.query("SELECT dpop_jkt FROM authorization_requests")[0]["dpop_jkt"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, refused) = push(
        &relay,
        &other,
        LOOPBACK,
        0,
        &[("dpop_jkt", first_jkt.as_str())],
        &fresh_address(),
    )
    .await;
    assert_eq!(
        (status, &refused["error"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_request"))
    );
}

#[derive(Clone, Copy, Debug)]
enum CodeFault {
    PresentedTwice,
    WrongVerifier,
    OtherRedirect,
    Expired,
}

// Kills each code check and the presented-again arm not revoking what it issued.
#[rstest]
#[case::presented_twice(CodeFault::PresentedTwice)]
#[case::wrong_verifier(CodeFault::WrongVerifier)]
#[case::other_redirect(CodeFault::OtherRedirect)]
#[case::expired(CodeFault::Expired)]
#[tokio::test]
async fn a_bad_code_is_invalid_grant(#[case] fault: CodeFault) {
    let relay = start_relay();
    let key = DpopKey::generate();
    let (_, pushed) = push(&relay, &key, LOOPBACK, 0, &[], &fresh_address()).await;
    let code = make_code(2);
    approve(&relay, pushed["request_uri"].as_str().unwrap(), &code);
    let other_verifier = "x".repeat(43);
    let (verifier, redirect_uri) = match fault {
        CodeFault::PresentedTwice => (VERIFIER, LOOPBACK),
        CodeFault::WrongVerifier => (other_verifier.as_str(), LOOPBACK),
        CodeFault::OtherRedirect => (VERIFIER, "http://127.0.0.1:49153/callback"),
        CodeFault::Expired => {
            relay.execute("UPDATE authorization_requests SET code_expires_at = 1");
            (VERIFIER, LOOPBACK)
        }
    };
    let first = if let CodeFault::PresentedTwice = fault {
        Some(redeem(&relay, &key, &code, VERIFIER, LOOPBACK).await.1)
    } else {
        None
    };

    let (status, refused) = redeem(&relay, &key, &code, verifier, redirect_uri).await;
    assert_eq!(
        (status, &refused["error"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_grant"))
    );

    if let Some(first) = first {
        let (status, trade_refused) = trade(&relay, &key, &text(&first, "refresh_token")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(trade_refused["error_description"], "reusedSignIn");
        let access_status = call_signed_in(&relay, &key, &text(&first, "access_token")).await;
        assert_eq!(access_status, StatusCode::UNAUTHORIZED);
        let reasons = relay.query("SELECT reason FROM revoked_token_families");
        assert_eq!(reasons, vec![json!({ "reason": "codeReuse" })]);
    } else {
        assert!(
            relay
                .query("SELECT family_id FROM refresh_token_families")
                .is_empty()
        );
    }
}

// Kills the overlap's bound and a late duplicate that moves the family.
#[tokio::test]
async fn a_late_duplicate_gets_the_current_token_and_an_older_one_ends_the_family() {
    let relay = start_relay();
    let key = DpopKey::generate();
    let first = sign_in(&relay, &key, &make_code(3)).await;
    let (status, second) = trade(&relay, &key, &text(&first, "refresh_token")).await;
    assert_eq!(status, StatusCode::OK, "{second}");

    let (status, duplicate) = trade(&relay, &key, &text(&first, "refresh_token")).await;
    assert_eq!(status, StatusCode::OK, "{duplicate}");
    let current = relay.query("SELECT current_jti FROM refresh_token_families");
    let (status, from_copy) = trade(&relay, &key, &text(&duplicate, "refresh_token")).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the copy carries the current token: {from_copy}"
    );
    assert_ne!(
        current,
        relay.query("SELECT current_jti FROM refresh_token_families")
    );
    let access = text(&duplicate, "access_token");
    assert_eq!(call_signed_in(&relay, &key, &access).await, StatusCode::OK);

    relay.execute("UPDATE refresh_token_families SET rotated_at = rotated_at - 31");
    let (status, refused) = trade(&relay, &key, &text(&second, "refresh_token")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["error_description"], "reusedSignIn");
    let (status, _) = trade(&relay, &key, &text(&from_copy, "refresh_token")).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "the newest token goes with its family"
    );
}

// Kills a trade whose read and write are split, which would move the family twice.
#[tokio::test]
async fn two_trades_of_one_token_sent_together_move_the_family_once() {
    let relay = start_relay();
    let key = DpopKey::generate();
    let reply = sign_in(&relay, &key, &make_code(11)).await;
    let refresh = text(&reply, "refresh_token");
    let before = relay.query("SELECT current_jti FROM refresh_token_families");

    let ((first, _), (second, _)) =
        tokio::join!(trade(&relay, &key, &refresh), trade(&relay, &key, &refresh));
    assert_eq!((first, second), (StatusCode::OK, StatusCode::OK));
    let moved = relay.query("SELECT current_jti, previous_jti FROM refresh_token_families");
    assert_eq!(moved.len(), 1);
    assert_eq!(
        moved[0]["previous_jti"], before[0]["current_jti"],
        "one move, from the first"
    );
    assert_ne!(moved[0]["current_jti"], before[0]["current_jti"]);
}

// Kills a bare `invalid_grant`, a missing or inverted idle bound, and `issued_at` read over a
// later `last_traded_at`.
#[rstest]
#[case::reuse(Some("refreshReuse"), "reusedSignIn")]
#[case::machine_removed(Some("deviceRevoked"), "machineRemoved")]
#[case::account_deleted(None, "accountDeleted")]
#[case::unused(Some("unusedExpiry"), "unusedSignIn")]
#[tokio::test]
async fn a_revoked_family_names_its_cause(#[case] reason: Option<&str>, #[case] description: &str) {
    let relay = start_relay();
    let key = DpopKey::generate();
    let reply = sign_in(&relay, &key, &make_code(4)).await;
    // A family revoked for `reason`, or, with none, the account deleted through its route.
    if let Some(reason) = reason {
        relay.execute(&format!(
            "INSERT INTO revoked_token_families (family_id, user_id, reason) \
             SELECT family_id, user_id, '{reason}' FROM refresh_token_families"
        ));
        relay.execute("DELETE FROM refresh_token_families");
    } else {
        let (status, _, _) = call_delete(&relay, &key, &text(&reply, "access_token")).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, refused) = trade(&relay, &key, &text(&reply, "refresh_token")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["error_description"], description);
}

#[rstest]
#[case::past_ninety_days(90 * 86_400 + 1, false)]
#[case::under_ninety_days(90 * 86_400 - 1, true)]
#[tokio::test]
async fn a_family_unused_ninety_days_ends_at_its_next_trade(
    #[case] idle: i64,
    #[case] trades: bool,
) {
    let relay = start_relay();
    let key = DpopKey::generate();
    let reply = sign_in(&relay, &key, &make_code(5)).await;
    let last = Timestamp::now().as_second() - idle;
    relay.execute(&format!(
        "UPDATE refresh_token_families SET issued_at = 1, last_traded_at = {last}"
    ));
    let refresh = text(&reply, "refresh_token");
    let (status, answered) = trade(&relay, &key, &refresh).await;
    if trades {
        assert_eq!(status, StatusCode::OK, "{answered}");
        return;
    }
    assert_eq!(answered["error_description"], "unusedSignIn");
    let reasons = relay.query("SELECT reason FROM revoked_token_families");
    assert_eq!(reasons, vec![json!({ "reason": "unusedExpiry" })]);
    let (_, again) = trade(&relay, &key, &refresh).await;
    assert_eq!(again["error_description"], "unusedSignIn");
}

// Kills a revoke that leaves the family or its live access token, and one that fails on junk.
#[tokio::test]
async fn a_revoke_ends_the_family_once_and_answers_junk_alike() {
    let relay = start_relay();
    let key = DpopKey::generate();
    let reply = sign_in(&relay, &key, &make_code(6)).await;
    let revoke = |token: String| {
        let relay = &relay;
        async move {
            let pairs = [("token", token.as_str()), ("client_id", "sidekicks")];
            call(
                &relay.router,
                post_form("/oauth/revoke", &pairs, None, &fresh_address()),
            )
            .await
            .0
        }
    };
    assert_eq!(revoke(text(&reply, "refresh_token")).await, StatusCode::OK);
    let access = text(&reply, "access_token");
    assert_eq!(
        call_signed_in(&relay, &key, &access).await,
        StatusCode::UNAUTHORIZED
    );
    let revoked = relay.query("SELECT family_id, reason FROM revoked_token_families");
    assert_eq!(revoked.len(), 1);

    assert_eq!(revoke(text(&reply, "refresh_token")).await, StatusCode::OK);
    assert_eq!(revoke("v4.local.junk".to_owned()).await, StatusCode::OK);
    assert_eq!(revoke("junk".to_owned()).await, StatusCode::OK);
    assert_eq!(
        revoked,
        relay.query("SELECT family_id, reason FROM revoked_token_families")
    );
    assert!(
        relay
            .query("SELECT family_id FROM refresh_token_families")
            .is_empty()
    );
}

// Kills a delete that leaves a row naming the user or drops `revoked_jtis` rows.
#[tokio::test]
async fn a_delete_leaves_nothing_that_names_the_user() {
    let relay = start_relay();
    let key = DpopKey::generate();
    let first = sign_in(&relay, &key, &make_code(7)).await;
    let pairs = [
        ("token", first["access_token"].as_str().unwrap()),
        ("client_id", "sidekicks"),
    ];
    call(
        &relay.router,
        post_form("/oauth/revoke", &pairs, None, &fresh_address()),
    )
    .await;
    let second = sign_in(&relay, &key, &make_code(8)).await;
    let access = text(&second, "access_token");
    let delete = || call_delete(&relay, &key, &access);
    let (status, _, body) = delete().await;
    assert_eq!((status, body), (StatusCode::OK, json!({})));
    for table in [
        "users WHERE id",
        "machines WHERE user_id",
        "refresh_token_families WHERE user_id",
        "revoked_token_families WHERE user_id",
        "authorization_requests WHERE approved_user_id",
    ] {
        let rows = relay.query(&format!("SELECT 1 AS present FROM {table} = '{USER}'"));
        assert!(rows.is_empty(), "{table} still names the user");
    }
    let kept = relay.query("SELECT user_id FROM revoked_jtis");
    assert_eq!(kept, vec![json!({ "user_id": null })]);
    assert_eq!(
        call_signed_in(&relay, &key, &access).await,
        StatusCode::UNAUTHORIZED
    );
    let (status, _, _) = delete().await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the account's tokens stay refused"
    );
    assert_eq!(kept, relay.query("SELECT user_id FROM revoked_jtis"));
}

// Kills the form rejection's mapping and each redirect admission check.
#[rstest]
#[case::another_host("http://example.com:49152/callback")]
#[case::https("https://127.0.0.1:49152/callback")]
#[case::userinfo("http://127.0.0.1@evil.example/callback")]
#[case::another_path("http://127.0.0.1:49152/other")]
#[tokio::test]
async fn a_redirect_outside_the_admitted_ones_is_refused(#[case] redirect_uri: &str) {
    let relay = start_relay();
    let key = DpopKey::generate();
    let (status, refused) = push(&relay, &key, redirect_uri, 0, &[], &fresh_address()).await;
    assert_eq!(
        (status, &refused["error"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_request"))
    );
}

#[tokio::test]
async fn a_form_is_read_as_the_rfcs_have_it() {
    let relay = start_relay();
    let key = DpopKey::generate();
    let pairs = [
        ("grant_type", "refresh_token"),
        ("grant_type", "refresh_token"),
        ("refresh_token", "v4.local.junk"),
        ("client_id", "sidekicks"),
    ];
    let request = post_form("/oauth/token", &pairs, None, &fresh_address());
    let (status, headers, body) = call(&relay.router, request).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "invalid_request" })
        )
    );
    assert_eq!(headers[CACHE_CONTROL], "no-store");

    let extra = [("unknown", "kept out"), ("dpop_jkt", "")];
    let (status, pushed) = push(&relay, &key, LOOPBACK, 0, &extra, &fresh_address()).await;
    assert_eq!(status, StatusCode::CREATED, "{pushed}");
    let relay_page = format!("{ORIGIN}/signed-in/code");
    let (status, _) = push(&relay, &key, &relay_page, 0, &[], &fresh_address()).await;
    assert_eq!(status, StatusCode::CREATED);

    let address = fresh_address();
    let mut last = StatusCode::OK;
    for _ in 0..21 {
        last = push(&relay, &key, LOOPBACK, 0, &[], &address).await.0;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}

// Kills the code grant writing no machine row and accepting another key for an enrolled machine.
#[tokio::test]
async fn a_machine_keeps_the_key_it_enrolled_with() {
    let relay = start_relay();
    let key = DpopKey::generate();
    sign_in(&relay, &key, &make_code(9)).await;
    let machines = relay.query("SELECT machine_id FROM machines");
    assert_eq!(machines, vec![json!({ "machine_id": MACHINE })]);

    let (_, pushed) = push(&relay, &key, LOOPBACK, 1, &[], &fresh_address()).await;
    let code = make_code(10);
    approve(&relay, pushed["request_uri"].as_str().unwrap(), &code);
    let (status, refused) = redeem(&relay, &key, &code, VERIFIER, LOOPBACK).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["error_description"], "machineKeyChanged");
}
