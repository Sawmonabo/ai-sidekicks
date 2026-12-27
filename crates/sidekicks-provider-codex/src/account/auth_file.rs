//! The reader of a Codex home's `auth.json`, the sign-in Codex's `file` store keeps there: when
//! Codex last renewed it and when its access token expires, and the tokens the switching service is
//! handed, which leave the read only as secrets.

use std::borrow::Borrow;
use std::io::{ErrorKind, Read as _};
use std::marker::PhantomData;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use secrecy::{ExposeSecret as _, SecretString};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serializer};
use sidekicks_platforms::file_facts_of;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::saved_secret::{read_optional_secret, read_secret};
use sidekicks_provider::lenient_json::LenientObjectVisitor;
use sidekicks_std::file::run_on_blocking_thread;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

/// The file Codex's `file` store writes in its home.
pub(crate) const CODEX_AUTH_FILE_NAME: &str = "auth.json";

// Bound a damaged or sparse file before allocating a buffer for the credential.
const CODEX_AUTH_FILE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// What a Codex home's `auth.json` says of its sign-in's renewal.
pub(crate) struct CodexAuthFile {
    /// The workspace bound to this sign-in. Kept off the wire and out of diagnostics.
    pub(crate) workspace: Option<String>,
    /// When Codex last wrote renewed tokens, absent before the first renewal.
    pub(crate) last_refresh: Option<Timestamp>,
    /// The access token's `exp` claim, absent when Codex's token has no readable expiry.
    pub(crate) access_token_expiry: Option<Timestamp>,
}

/// A `ChatGPT` sign-in's tokens as a Codex home's `auth.json` holds them, what
/// `account/login/start` hands a service as `chatgptAuthTokens` and a token refresh is answered
/// with.
#[derive(Clone)]
pub(crate) struct CodexAuthTokens {
    /// `tokens.access_token`.
    pub(crate) access_token: SecretString,
    /// `tokens.account_id`, the `ChatGPT` workspace the sign-in is for.
    pub(crate) chatgpt_account_id: String,
    /// The identity token's `chatgpt_plan_type` claim, absent where it names none.
    pub(crate) chatgpt_plan_type: Option<String>,
}

/// Why a Codex home's `auth.json` could not be read. No variant carries the file's content.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CodexAuthFileError {
    /// The file exists and could not be read.
    #[error("the Codex home's auth.json could not be read")]
    Unreadable(#[source] std::io::Error),
    /// The file is not the JSON Codex writes.
    #[error("the Codex home's auth.json is not a sign-in Codex wrote: {0}")]
    Malformed(JsonFault),
    /// `last_refresh` is not an instant.
    #[error("the Codex home's auth.json has a last renewal that is not an instant")]
    LastRefresh,
    /// The sign-in has a token record with an empty access token.
    #[error("the Codex home's auth.json has an empty access token")]
    EmptyAccessToken,
    /// The sign-in names a workspace but gives no usable id.
    #[error("the Codex home's auth.json has a blank workspace id")]
    BlankWorkspaceId,
    /// The identity token's claims could not be read.
    #[error("the identity token in the Codex home's auth.json could not be read")]
    IdentityToken(#[source] TokenClaimsError),
}

/// A claims failure safe to include in the account observer's error chain.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TokenClaimsError {
    /// The token does not have exactly three nonempty segments.
    #[error("the token is not a JWT")]
    Shape,
    /// The payload is not URL-safe base64 without padding.
    #[error("the token payload is not base64")]
    Encoding,
    /// The decoded payload does not contain the expected claims.
    #[error("the token claims could not be read: {0}")]
    Claims(JsonFault),
}

/// Where and how a JSON read failed, without serde's message, which can quote the value it met.
#[derive(Debug)]
pub(crate) struct JsonFault {
    category: serde_json::error::Category,
    line: usize,
    column: usize,
}

// Credential fields must be named. Serde's derived structs also accept positional arrays.
#[derive(Default)]
struct CredentialObject<T>(T);

// The members of `auth.json` the reader takes; serde skips the rest unread.
#[derive(Deserialize)]
struct AuthFileMembers {
    #[serde(default)]
    tokens: Option<CredentialObject<TokenMembers>>,
    #[serde(default)]
    last_refresh: Option<String>,
}

#[derive(Deserialize)]
struct TokenMembers {
    #[serde(deserialize_with = "read_secret")]
    access_token: SecretString,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default, deserialize_with = "read_optional_secret")]
    id_token: Option<SecretString>,
}

#[derive(Deserialize)]
struct ExpiryClaim {
    #[serde(default)]
    exp: Option<i64>,
}

// The identity token's claim Codex reads the plan from.
#[derive(Deserialize)]
struct IdentityClaims {
    #[serde(default, rename = "https://api.openai.com/auth")]
    auth: CredentialObject<IdentityAuthClaim>,
}

#[derive(Default, Deserialize)]
struct IdentityAuthClaim {
    #[serde(default)]
    chatgpt_plan_type: Option<String>,
}

/// Reads the selected home's renewal details, returning `None` for an absent file.
/// Fails on a changed home, unreadable file or malformed sign-in.
pub(crate) async fn read_codex_auth_file(
    folders: &ProviderAccountFolders,
) -> Result<Option<CodexAuthFile>, CodexAuthFileError> {
    let Some(members) = read_members(folders).await? else {
        return Ok(None);
    };
    let last_refresh = members
        .last_refresh
        .map(|text| text.parse::<Timestamp>())
        .transpose()
        // The parser's error can quote the contents of the credential file.
        .map_err(|_private| CodexAuthFileError::LastRefresh)?;
    let access_token_expiry = members
        .tokens
        .as_ref()
        .and_then(|CredentialObject(tokens)| read_expiry(&tokens.access_token));
    Ok(Some(CodexAuthFile {
        workspace: members
            .tokens
            .and_then(|CredentialObject(tokens)| tokens.account_id),
        last_refresh,
        access_token_expiry,
    }))
}

/// Reads the home's `ChatGPT` tokens, returning `None` without a file, tokens or account id.
/// Fails on a changed home, unreadable or malformed file, or invalid identity token.
pub(crate) async fn read_codex_auth_tokens(
    folders: &ProviderAccountFolders,
) -> Result<Option<CodexAuthTokens>, CodexAuthFileError> {
    let Some(AuthFileMembers {
        tokens: Some(CredentialObject(tokens)),
        ..
    }) = read_members(folders).await?
    else {
        return Ok(None);
    };
    let Some(chatgpt_account_id) = tokens.account_id else {
        return Ok(None);
    };
    if chatgpt_account_id.trim().is_empty() {
        return Err(CodexAuthFileError::BlankWorkspaceId);
    }
    let chatgpt_plan_type = match &tokens.id_token {
        Some(id_token) => {
            read_claims::<IdentityClaims>(id_token)
                .map_err(CodexAuthFileError::IdentityToken)?
                .auth
                .0
                .chatgpt_plan_type
        }
        None => None,
    };
    Ok(Some(CodexAuthTokens {
        access_token: tokens.access_token,
        chatgpt_account_id,
        chatgpt_plan_type,
    }))
}

/// Writes a secret's text into an encoded request or answer, the one place a token leaves its
/// wrapper; serde hands it the secret or a borrow of it.
pub(crate) fn serialize_secret<S: Serializer>(
    secret: &impl Borrow<SecretString>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(secret.borrow().expose_secret())
}

/// Whether two access tokens are the same, compared in constant time.
pub(crate) fn is_same_token(left: &SecretString, right: &SecretString) -> bool {
    left.expose_secret()
        .as_bytes()
        .ct_eq(right.expose_secret().as_bytes())
        .into()
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for CredentialObject<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer
            .deserialize_map(LenientObjectVisitor(PhantomData))?
            .map(Self)
            .ok_or_else(|| D::Error::custom("expected a credential object"))
    }
}

impl std::fmt::Display for JsonFault {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{:?} at line {}, column {}",
            self.category, self.line, self.column
        )
    }
}

impl From<serde_json::Error> for JsonFault {
    fn from(error: serde_json::Error) -> Self {
        Self {
            category: error.classify(),
            line: error.line(),
            column: error.column(),
        }
    }
}

// Codex may replace auth.json between operations. Bind each open to the original home
// and keep the secret in a single allocation, including on cancellation or a short read.
async fn read_members(
    folders: &ProviderAccountFolders,
) -> Result<Option<AuthFileMembers>, CodexAuthFileError> {
    let folders = folders.clone();
    let contents = run_on_blocking_thread(move || {
        let selected = folders.identity.ok_or(ErrorKind::InvalidData)?;
        let opened = selected.configuration().open_isolated_file(
            &folders.configuration_folder,
            Path::new(CODEX_AUTH_FILE_NAME),
        )?;
        let bytes = if let Some((mut file, facts)) = opened {
            if facts.size > CODEX_AUTH_FILE_MAX_BYTES {
                return Err(ErrorKind::FileTooLarge.into());
            }
            let size = usize::try_from(facts.size)
                .map_err(|error| std::io::Error::new(ErrorKind::FileTooLarge, error))?;
            let mut bytes = Zeroizing::new(vec![0; size]);
            file.read_exact(&mut bytes)?;
            if file_facts_of(&file)? != facts {
                return Err(ErrorKind::InvalidData.into());
            }
            Some(bytes)
        } else {
            None
        };
        folders.verify_entry()?;
        Ok(bytes)
    })
    .await
    .map_err(|error| CodexAuthFileError::Unreadable(error.into()))?;
    let Some(bytes) = contents else {
        return Ok(None);
    };
    let CredentialObject(members) =
        serde_json::from_slice::<CredentialObject<AuthFileMembers>>(&bytes)
            .map_err(|error| CodexAuthFileError::Malformed(error.into()))?;
    if let Some(CredentialObject(tokens)) = &members.tokens
        && tokens.access_token.expose_secret().is_empty()
    {
        return Err(CodexAuthFileError::EmptyAccessToken);
    }
    Ok(Some(members))
}

// Codex can use opaque tokens. Only a readable expiry can establish that renewal was due.
fn read_expiry(access_token: &SecretString) -> Option<Timestamp> {
    let claim = read_claims::<ExpiryClaim>(access_token).ok()?;
    Timestamp::from_second(claim.exp?).ok()
}

// Read metadata only. Codex authenticates the token.
fn read_claims<Claims: DeserializeOwned>(token: &SecretString) -> Result<Claims, TokenClaimsError> {
    let mut segments = token.expose_secret().split('.');
    let (Some(header), Some(payload), Some(signature)) =
        (segments.next(), segments.next(), segments.next())
    else {
        return Err(TokenClaimsError::Shape);
    };
    if header.is_empty() || payload.is_empty() || signature.is_empty() || segments.next().is_some()
    {
        return Err(TokenClaimsError::Shape);
    }
    let mut claims = Zeroizing::new(Vec::new());
    // The decoder's error can contain the offending byte.
    URL_SAFE_NO_PAD
        .decode_vec(payload, &mut claims)
        .map_err(|_private| TokenClaimsError::Encoding)?;
    serde_json::from_slice::<CredentialObject<Claims>>(&claims)
        .map(|CredentialObject(claims)| claims)
        .map_err(|error| TokenClaimsError::Claims(error.into()))
}
