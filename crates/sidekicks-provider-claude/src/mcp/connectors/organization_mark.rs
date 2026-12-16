//! Whether an account's organization manages each of its claude.ai connectors: one read of the
//! account's connector list from claude.ai, sent exactly as Claude Code sends it at its own start
//! and only after the account's own Claude Code process answered, so that process has already
//! renewed an expiring token under its lock. The daemon renews nothing itself: a refused token
//! leaves every mark absent for that read. Budget: one request per account read, none where
//! Claude Code fetches no list, at most three tries within twelve seconds, and the one plain try
//! after them, without the additional accounts.

use std::collections::HashMap;
use std::time::Duration;

use base64::Engine;
use reqwest::StatusCode;
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONTENT_TYPE, HeaderValue, USER_AGENT,
};
use secrecy::SecretString;
use serde::Deserialize;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::mcp_server::address::{ServerAddressIdentity, read_server_address};
use sidekicks_provider::lenient_json::{LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_std::outbound_http::{CappedBodyError, outbound_client_builder, read_capped_body};
use tokio::sync::OnceCell;
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::account::credentials::{
    CUSTOM_SIGN_IN_HOST_VARIABLE, ClaudeAiSignIn, ClaudeSignInReader, ClaudeSignInReading,
    is_claude_api_key_approved,
};
use crate::mcp::connectors::list_fetch::{
    ClaudeConnectorFetchSettings, does_api_key_need_approval, skips_connector_fetch,
    skips_fetch_for_scopes,
};

/// Where Claude Code reads the connector list from unless its account names another approved host.
const CLAUDE_API_BASE: &str = "https://api.anthropic.com";

/// The connector list's path and query, the whole list in one page.
const CONNECTOR_LIST_PATH: &str = "/v1/mcp_servers?limit=1000";

/// The query Claude Code adds to list a connector's additional accounts too.
const ADDITIONAL_INSTALLS_QUERY: &str = "&include_additional_installs=true";

/// The beta the connector list is served under.
const MCP_SERVERS_BETA: &str = "mcp-servers-2025-12-04";

/// The API version Claude Code names on the request.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// The MCP client capabilities Claude Code declares on the request, before their base64.
const CLIENT_CAPABILITIES: &str = r#"{"roots":{"listChanged":true},"elicitation":{}}"#;

/// The MCP protocol version Claude Code declares on the request.
const MCP_PROTOCOL_VERSION: &str = "2025-11-25";

/// The `Accept` Claude Code's HTTP library sends on every request.
const ACCEPT_ANY_TEXT: &str = "application/json, text/plain, */*";

/// The `Accept-Encoding` Claude Code's HTTP library sends on every request; the reply is decoded
/// from whichever of them the server picks but `compress`, which no server sends.
const ACCEPT_ENCODINGS: &str = "gzip, compress, deflate, br";

/// How long one try may take.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);

/// The tries a transient failure gets.
const TRANSIENT_ATTEMPTS: u32 = 3;

/// The wait before the first retry, tripled before each later one.
const RETRY_BASE_DELAY: Duration = Duration::from_millis(500);

/// The time every try and wait of one read fits in.
const RETRY_BUDGET: Duration = Duration::from_secs(12);

/// The second request one try can make: on a 401 the try renews the token and asks again, with no
/// latch, so every try can make one.
const REFUSED_TOKEN_RETRY: Duration = ATTEMPT_TIMEOUT;

/// The longest Claude Code's own fetch of the connector list runs once it starts: the budget, which
/// the last of its tries starts inside, that try's refused-token request past it, then the one
/// plain try without the additional accounts, which the budget does not bound, and that try's own
/// refused-token request: 12 + 5 + 5 + 5 seconds. The token renewals themselves, one before the
/// first try and one on each 401, are bounded only by the read's ceiling.
pub(crate) const CLAUDE_CONNECTOR_FETCH_WINDOW: Duration = RETRY_BUDGET
    .saturating_add(REFUSED_TOKEN_RETRY)
    .saturating_add(ATTEMPT_TIMEOUT)
    .saturating_add(REFUSED_TOKEN_RETRY);

/// The idle connections the client keeps per host: the read sends one request at a time.
const IDLE_CONNECTIONS_PER_HOST: usize = 1;

/// The most bytes of the connector list's body the read takes, so a reply with no end cannot fill
/// the daemon's memory.
const CONNECTOR_LIST_MAX_BYTES: usize = 4 * 1024 * 1024;

/// What the read of an account's connector list found, which says how long its `mcp_status` can
/// still be waiting on Claude Code's own fetch of the list.
pub(crate) enum ClaudeConnectorListReading {
    /// The account's Claude Code fetches no list, so it lists no connector; the list is not read.
    NotFetched,
    /// Claude Code fetches the list, but the daemon could not read it.
    Unread,
    /// The list's marks.
    Read(ClaudeConnectorMarks),
}

/// Reads each account's connector list for its organization marks, with the account's sign-in.
pub(crate) struct ClaudeOrganizationMarks {
    sign_in: ClaudeSignInReader,
    http: OnceCell<reqwest::Client>,
}

/// The organization mark of each connector the list holds, by its normalized id, and the folded
/// address of each connector Claude Code lists from it, `None` for one whose address does not
/// parse.
pub(crate) struct ClaudeConnectorMarks {
    by_connector_id: HashMap<String, bool>,
    listed_rows: Vec<Option<ServerAddressIdentity>>,
}

// The connector list's body: its entries under `data`, every other member skipped.
#[derive(Deserialize)]
struct ConnectorList {
    #[serde(default, deserialize_with = "read_lenient")]
    data: Option<LenientList<ConnectorListEntry>>,
}

// One entry of the list, by the members its mark and its match need.
#[derive(Deserialize)]
struct ConnectorListEntry {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    url: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    enterprise_managed: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    additional_install: Option<bool>,
}

lenient_object!(ConnectorListEntry);

// The request's header values, the token's held only until the read ends.
struct ConnectorListRequest {
    authorization: HeaderValue,
    user_agent: HeaderValue,
    client_capabilities: HeaderValue,
}

// One failed try: the status the list answered, the transport's error, or a body past its cap.
enum AttemptFailure {
    Status(StatusCode),
    Transport(reqwest::Error),
    TooLarge { max_bytes: usize },
}

impl ClaudeOrganizationMarks {
    /// The marks read with the sign-in `sign_in` finds; the HTTP client is built at the first read.
    pub(crate) fn new(sign_in: ClaudeSignInReader) -> Self {
        Self {
            sign_in,
            http: OnceCell::new(),
        }
    }

    /// The marks of the connectors on the list of the account whose process `environment`
    /// started with `settings`, signed in with `handed_token` where it is a token account, read as
    /// the build `build_version` reads it. Not fetched, and not
    /// read, where Claude Code skips its own fetch for the environment, the settings, an approved
    /// API key, an absent sign-in or its scopes; unread, with the reason logged at debug, where
    /// its sign-in cannot be read, the build reported no version, the destination cannot be
    /// trusted with the account token, or the list cannot be read.
    pub(crate) async fn read(
        &self,
        environment: &[(String, String)],
        handed_token: Option<&SecretString>,
        build_version: Option<&str>,
        settings: &ClaudeConnectorFetchSettings,
    ) -> ClaudeConnectorListReading {
        // The key's approval is read only where Claude Code reads it.
        let is_api_key_approved = does_api_key_need_approval(environment)
            && is_claude_api_key_approved(environment).await;
        if skips_connector_fetch(environment, settings, is_api_key_approved) {
            return ClaudeConnectorListReading::NotFetched;
        }
        let sign_in = match self.sign_in.read(environment, handed_token).await {
            ClaudeSignInReading::Absent => return ClaudeConnectorListReading::NotFetched,
            ClaudeSignInReading::Unreadable => return ClaudeConnectorListReading::Unread,
            ClaudeSignInReading::Read(sign_in) => sign_in,
        };
        if skips_fetch_for_scopes(&sign_in.scopes) {
            tracing::debug!(
                "no connector marks read: the claude.ai sign-in lacks a scope the list needs"
            );
            return ClaudeConnectorListReading::NotFetched;
        }
        let Some(build_version) = build_version else {
            tracing::debug!(
                "no connector marks read: the account's Claude Code reported no version to send"
            );
            return ClaudeConnectorListReading::Unread;
        };
        let Some(base) = claude_api_base(environment) else {
            return ClaudeConnectorListReading::Unread;
        };
        self.read_list(base, &sign_in, build_version).await.map_or(
            ClaudeConnectorListReading::Unread,
            ClaudeConnectorListReading::Read,
        )
    }

    // The marks of the list at `base`, read with `sign_in` as the build `build_version` reads it;
    // `None`, logged, where the list is not read.
    async fn read_list(
        &self,
        base: &str,
        sign_in: &ClaudeAiSignIn,
        build_version: &str,
    ) -> Option<ClaudeConnectorMarks> {
        let http = match self.http.get_or_try_init(build_http_client).await {
            Ok(http) => http,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "no connector marks read: the HTTP client could not be built"
                );
                return None;
            }
        };
        let request = ConnectorListRequest::new(sign_in, build_version)?;
        let body = request.send_with_retries(http, base).await?;
        read_connector_list(&body)
    }
}

impl ClaudeConnectorListReading {
    /// The list's marks; `None` where it was not read.
    pub(crate) fn into_marks(self) -> Option<ClaudeConnectorMarks> {
        match self {
            Self::Read(marks) => Some(marks),
            Self::NotFetched | Self::Unread => None,
        }
    }
}

impl ClaudeConnectorMarks {
    /// How many connectors Claude Code lists from the list, one per address and one per additional
    /// account, less those it suppresses as duplicates of a server configured at one of
    /// `configured_addresses`, matched by the connector's address.
    pub(crate) fn listed_row_count(&self, configured_addresses: &[ServerAddressIdentity]) -> usize {
        self.listed_rows
            .iter()
            .filter(|address| {
                address
                    .as_ref()
                    .is_none_or(|address| !configured_addresses.contains(address))
            })
            .count()
    }

    /// Whether the organization manages the connector `connector_id` names; `None` for a
    /// connector the list does not hold.
    pub(crate) fn mark(&self, connector_id: &str) -> Option<bool> {
        self.by_connector_id
            .get(&normalize_connector_id(connector_id))
            .copied()
    }
}

/// The marks of the connector list `body` holds; `None`, logged, where it is not a JSON object.
pub(crate) fn read_connector_list(body: &[u8]) -> Option<ClaudeConnectorMarks> {
    let list: ConnectorList = match serde_json::from_slice(body) {
        Ok(list) => list,
        Err(error) => {
            tracing::debug!(
                category = ?error.classify(),
                "no connector marks read: the connector list is not a JSON object"
            );
            return None;
        }
    };
    Some(index_connector_marks(
        &list.data.map_or_default(|entries| entries.0),
    ))
}

// The client the list is read through: the app's shared outbound settings with one idle
// connection, decoding a gzip, deflate or brotli reply; the request's own `Accept-Encoding` keeps
// the client from naming its own.
async fn build_http_client() -> Result<reqwest::Client, reqwest::Error> {
    outbound_client_builder(IDLE_CONNECTIONS_PER_HOST).build()
}

// A token can predate an environment change or have been pasted. This HTTP client sends it
// only to trusted service origins, independently of the provider's interactive sign-in.
fn claude_api_base(environment: &[(String, String)]) -> Option<&str> {
    let Some(custom) =
        PathRules::NATIVE.environment_value(environment, CUSTOM_SIGN_IN_HOST_VARIABLE)
    else {
        return Some(CLAUDE_API_BASE);
    };
    let base = custom.strip_suffix('/').unwrap_or(custom);
    match base {
        CLAUDE_API_BASE
        | "https://beacon.claude-ai.staging.ant.dev"
        | "https://claude.fedstart.com"
        | "https://claude-staging.fedstart.com" => Some(base),
        _ => {
            tracing::debug!("no connector marks read for an untrusted service origin");
            None
        }
    }
}

impl AttemptFailure {
    fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Status(status) => Some(*status),
            Self::Transport(error) => error.status(),
            Self::TooLarge { .. } => None,
        }
    }

    // A server error, or a connection that failed, reset or ran out of time, as Claude Code
    // retries them.
    fn is_transient(&self) -> bool {
        match self {
            Self::Status(status) => status.is_server_error(),
            Self::Transport(error) => {
                error.is_timeout() || error.is_connect() || error.is_request()
            }
            Self::TooLarge { .. } => false,
        }
    }
}

impl ConnectorListRequest {
    // The values for `sign_in` and `build_version`; `None`, logged, where a value is no header.
    fn new(sign_in: &ClaudeAiSignIn, build_version: &str) -> Option<Self> {
        let authorization = Zeroizing::new(format!("Bearer {}", sign_in.access_token.as_str()));
        let Ok(mut authorization) = HeaderValue::from_str(&authorization) else {
            tracing::debug!("no connector marks read: the access token is no header value");
            return None;
        };
        authorization.set_sensitive(true);
        let Ok(user_agent) = HeaderValue::from_str(&format!("claude-code/{build_version}")) else {
            tracing::debug!("no connector marks read: the build version is no header value");
            return None;
        };
        let client_capabilities = HeaderValue::from_str(
            &base64::engine::general_purpose::STANDARD.encode(CLIENT_CAPABILITIES),
        )
        .expect("base64 text is a header value");
        Some(Self {
            authorization,
            user_agent,
            client_capabilities,
        })
    }

    // The list's body, retried as Claude Code retries it: a transient failure up to three tries,
    // waiting 500 ms then 1.5 s within the twelve-second budget, and any status but 401 and 429
    // asked once more without the additional accounts, that try not counted unless transient.
    // `None`, logged once, where every try failed.
    async fn send_with_retries(&self, http: &reqwest::Client, base: &str) -> Option<Vec<u8>> {
        let plain = format!("{base}{CONNECTOR_LIST_PATH}");
        let mut address = format!("{plain}{ADDITIONAL_INSTALLS_QUERY}");
        let started = Instant::now();
        let mut attempts: u32 = 0;
        let mut uncounted: u32 = 0;
        loop {
            attempts += 1;
            let failure = match self.send(http, &address).await {
                Ok(body) => return Some(body),
                Err(failure) => failure,
            };
            let counted = attempts - uncounted;
            let mut ask_plain = || {
                let status = failure.status()?;
                if address == plain
                    || status == StatusCode::UNAUTHORIZED
                    || status == StatusCode::TOO_MANY_REQUESTS
                {
                    return None;
                }
                tracing::debug!(
                    status = status.as_u16(),
                    "the connector list was refused; asking once more without a connector's \
                     additional accounts"
                );
                address.clone_from(&plain);
                if !failure.is_transient() {
                    uncounted += 1;
                }
                Some(())
            };
            if counted >= TRANSIENT_ATTEMPTS || !failure.is_transient() {
                if ask_plain().is_some() {
                    continue;
                }
                log_final_failure(&failure, attempts);
                return None;
            }
            let delay = RETRY_BASE_DELAY * 3_u32.pow(counted - 1);
            if started.elapsed() + delay + ATTEMPT_TIMEOUT >= RETRY_BUDGET {
                tracing::debug!(attempts, "the connector list's retry budget ran out");
                if ask_plain().is_some() {
                    continue;
                }
                log_final_failure(&failure, attempts);
                return None;
            }
            tracing::debug!(
                status = failure.status().map(|status| status.as_u16()),
                attempt = counted,
                delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                "the connector list failed transiently; retrying"
            );
            tokio::time::sleep(delay).await;
        }
    }

    // One try at `address`, with exactly the headers Claude Code sends on it.
    async fn send(&self, http: &reqwest::Client, address: &str) -> Result<Vec<u8>, AttemptFailure> {
        let response = http
            .get(address)
            .header(USER_AGENT, self.user_agent.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .header("anthropic-beta", MCP_SERVERS_BETA)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header(
                "anthropic-mcp-client-capabilities",
                self.client_capabilities.clone(),
            )
            .header("MCP-Protocol-Version", MCP_PROTOCOL_VERSION)
            .header(ACCEPT, ACCEPT_ANY_TEXT)
            .header(ACCEPT_ENCODING, ACCEPT_ENCODINGS)
            .timeout(ATTEMPT_TIMEOUT)
            .send()
            .await
            .map_err(AttemptFailure::Transport)?;
        let status = response.status();
        if !status.is_success() {
            return Err(AttemptFailure::Status(status));
        }
        read_capped_body(response, CONNECTOR_LIST_MAX_BYTES)
            .await
            .map_err(|failure| match failure {
                CappedBodyError::Read(error) => AttemptFailure::Transport(error),
                CappedBodyError::TooLarge { max_bytes } => AttemptFailure::TooLarge { max_bytes },
            })
    }
}

// Logs the read's last failure once, a refused token's included.
fn log_final_failure(failure: &AttemptFailure, attempts: u32) {
    match failure {
        AttemptFailure::Status(status) => tracing::debug!(
            status = status.as_u16(),
            attempts,
            "no connector marks read: the connector list was refused"
        ),
        AttemptFailure::Transport(error) => tracing::debug!(
            error = error as &(dyn std::error::Error + 'static),
            attempts,
            "no connector marks read: the connector list could not be reached"
        ),
        AttemptFailure::TooLarge { max_bytes } => tracing::debug!(
            max_bytes,
            attempts,
            "no connector marks read: the connector list is past its cap"
        ),
    }
}

// Each entry's mark by its normalized id, as Claude Code indexes its list: the first entry per
// normalized address is a row, a later one at that address its sibling read with the row's mark,
// and an additional account's entry a row of its own.
fn index_connector_marks(entries: &[ConnectorListEntry]) -> ClaudeConnectorMarks {
    let mut row_by_address: HashMap<String, bool> = HashMap::new();
    let mut by_connector_id: HashMap<String, bool> = HashMap::new();
    let mut listed_rows = Vec::new();
    let listed_address = |entry: &ConnectorListEntry| {
        entry
            .url
            .as_deref()
            .and_then(|url| read_server_address(url).identity)
    };
    for entry in entries {
        let mark = entry.enterprise_managed == Some(true);
        if entry.additional_install == Some(true) {
            if let Some(id) = &entry.id {
                by_connector_id.insert(normalize_connector_id(id), mark);
                listed_rows.push(listed_address(entry));
            }
            continue;
        }
        let address = entry.url.as_deref().map(normalize_connector_address);
        if let Some(address) = &address
            && row_by_address.contains_key(address)
        {
            continue;
        }
        if let Some(address) = address {
            row_by_address.insert(address, mark);
            listed_rows.push(listed_address(entry));
        }
        if let Some(id) = &entry.id {
            by_connector_id.insert(normalize_connector_id(id), mark);
        }
    }
    for entry in entries {
        let Some(id) = &entry.id else { continue };
        let id = normalize_connector_id(id);
        if by_connector_id.contains_key(&id) {
            continue;
        }
        let row_mark = entry
            .url
            .as_deref()
            .map(normalize_connector_address)
            .and_then(|address| row_by_address.get(&address).copied());
        if let Some(mark) = row_mark {
            by_connector_id.insert(id, mark);
        }
    }
    ClaudeConnectorMarks {
        by_connector_id,
        listed_rows,
    }
}

// A connector id as Claude Code compares it: an `mcprs` prefix read as `mcpsrv`.
fn normalize_connector_id(id: &str) -> String {
    match id.strip_prefix("mcprs") {
        Some(rest) => format!("mcpsrv{rest}"),
        None => id.to_owned(),
    }
}

// An address as Claude Code compares two entries' by: parsed and written back, its trailing `/`
// dropped; an address that does not parse compared as written.
fn normalize_connector_address(address: &str) -> String {
    url::Url::parse(address).map_or_else(
        |_unparsed| address.to_owned(),
        |parsed| parsed.as_str().trim_end_matches('/').to_owned(),
    )
}
