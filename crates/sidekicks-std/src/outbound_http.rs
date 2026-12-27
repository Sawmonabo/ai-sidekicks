//! The settings every outbound HTTP client of the daemon shares: an idle-connection cap per host
//! and a user agent naming the app with no version. No total timeout is set, since a long event
//! stream would be cut, and connection tracing is never on, since it writes raw bytes, paths and
//! headers included. A caller that follows no redirect keeps one client built on first use; a
//! body a caller reads whole is read here within the caller's cap. Also the download checked
//! against its digest before anything reads it.

use std::sync::Mutex;
use std::time::Duration;

use reqwest::redirect::Policy;
use sidekicks_contracts::app_identity::APP_DISPLAY_NAME;

use crate::mutex_lock::lock;

pub mod certificate;
pub mod download;

/// The `Authorization` scheme of a token presented as it is, with no proof (RFC 6750).
pub const BEARER_AUTHORIZATION_SCHEME: &str = "Bearer";

/// A client with the shared settings that follows no redirect, built on first use and kept, with
/// its idle connections, until released.
pub struct KeptOutboundClient {
    /// The idle connections the client keeps to one host.
    idle_connections_per_host: usize,
    /// Connect deadline for calls whose owner controls all retries.
    single_attempt: Option<Duration>,
    /// The client, while one is kept, as a call that clones it: behind `dyn`, a type holding this
    /// one proves `Send` and `Sync` here rather than through reqwest's connection pool, whose
    /// depth would otherwise pass the compiler's limit for a large holder.
    client: Mutex<Option<KeptClientClone>>,
}

type KeptClientClone = Box<dyn Fn() -> reqwest::Client + Send + Sync>;

/// Why a response body was not read within its cap.
#[derive(Debug, thiserror::Error)]
pub enum CappedBodyError {
    /// The body could not be read.
    #[error("the response body could not be read")]
    Read(#[source] reqwest::Error),
    /// The body, declared or read, is past the cap.
    #[error("the response body is past {max_bytes} bytes")]
    TooLarge {
        /// The cap, in bytes.
        max_bytes: usize,
    },
}

/// What one event holds as the SSE parser keeps it. A line
/// ends at a line feed, a carriage return or both, a comment line is not kept, a blank line ends
/// the event, and each kept line adds the newline the parser joins data lines with.
pub struct SseEventSizeLimiter {
    max_size: usize,
    retained_size: usize,
    line_size: usize,
    is_comment_line: bool,
    was_carriage_return: bool,
}

impl SseEventSizeLimiter {
    /// Limit each event in the stream to this many bytes.
    pub fn new(max_size: usize) -> Self {
        Self {
            max_size,
            retained_size: 0,
            line_size: 0,
            is_comment_line: false,
            was_carriage_return: false,
        }
    }

    /// The limit for an individual event.
    pub fn max_size(&self) -> usize {
        self.max_size
    }

    /// Counts `chunk`; false once the event it ends in runs past the bound.
    pub fn observe(&mut self, chunk: &[u8]) -> bool {
        for &byte in chunk {
            if self.was_carriage_return {
                self.was_carriage_return = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => {
                    self.was_carriage_return = true;
                    self.finish_line();
                }
                b'\n' => self.finish_line(),
                _ => {
                    if self.line_size == 0 {
                        self.is_comment_line = byte == b':';
                    }
                    self.line_size = self.line_size.saturating_add(1);
                }
            }
            if self.retained_size.saturating_add(self.line_size) > self.max_size {
                return false;
            }
        }
        true
    }

    fn finish_line(&mut self) {
        if self.line_size == 0 {
            self.retained_size = 0;
        } else if !self.is_comment_line {
            self.retained_size = self
                .retained_size
                .saturating_add(self.line_size)
                .saturating_add(1);
        }
        self.line_size = 0;
        self.is_comment_line = false;
    }
}

/// A client builder with the shared settings, keeping at most `idle_connections_per_host` idle
/// connections to one host, each closed by reqwest's 90 s idle timeout.
pub fn outbound_client_builder(idle_connections_per_host: usize) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .pool_max_idle_per_host(idle_connections_per_host)
        .user_agent(user_agent())
}

impl KeptOutboundClient {
    /// No client yet; the first [`Self::client`] builds one keeping at most
    /// `idle_connections_per_host` idle connections to one host.
    pub const fn new(idle_connections_per_host: usize) -> Self {
        Self {
            idle_connections_per_host,
            client: Mutex::new(None),
            single_attempt: None,
        }
    }

    /// Gives each connect its own bound and disables transparent retries of single-use grants.
    #[must_use]
    pub const fn single_attempt(mut self, connect_timeout: Duration) -> Self {
        self.single_attempt = Some(connect_timeout);
        self
    }

    /// The kept client, built when none is. Fails as reqwest's build fails, the error carrying no
    /// address.
    pub fn client(&self) -> Result<reqwest::Client, reqwest::Error> {
        self.client_with(Ok)
    }

    /// Configure a service-specific connection policy before opening this pool. Only runs
    /// when the pool is empty. Returns the policy error or the address-free build error.
    pub fn client_with<E: From<reqwest::Error>>(
        &self,
        configure: impl FnOnce(reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder, E>,
    ) -> Result<reqwest::Client, E> {
        let mut kept = lock(&self.client);
        if let Some(clone_kept) = kept.as_ref() {
            return Ok(clone_kept());
        }
        let mut builder =
            outbound_client_builder(self.idle_connections_per_host).redirect(Policy::none());
        if let Some(connect_timeout) = self.single_attempt {
            builder = builder
                .connect_timeout(connect_timeout)
                .retry(reqwest::retry::never());
        }
        let client = configure(builder)?
            .build()
            .map_err(reqwest::Error::without_url)?;
        let kept_client = client.clone();
        *kept = Some(Box::new(move || kept_client.clone()));
        Ok(client)
    }

    /// Drops the kept client and, once no request holds a clone, its idle connections.
    pub fn release(&self) {
        lock(&self.client).take();
    }

    /// Whether a client is kept.
    #[cfg(any(test, feature = "test-support"))]
    pub fn is_kept(&self) -> bool {
        lock(&self.client).is_some()
    }
}

/// The whole of `response`'s body, read chunk by chunk within `max_bytes`. A declared length past
/// the cap is refused before any read, and a body that would pass it as soon as it would.
pub async fn read_capped_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, CappedBodyError> {
    let too_large = CappedBodyError::TooLarge { max_bytes };
    if response
        .content_length()
        .is_some_and(|declared| declared > max_bytes as u64)
    {
        return Err(too_large);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(CappedBodyError::Read)? {
        if chunk.len() > max_bytes - body.len() {
            return Err(too_large);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The app's name as one product token: a space would read as two.
pub fn user_agent() -> String {
    APP_DISPLAY_NAME.replace(' ', "-")
}

/// The value of the parameter `name` of the `scheme` challenge in `challenge`, a header value that
/// may hold several, as RFC 9110 §11.2 writes one: the scheme and the name matched without case,
/// the value a token or a quoted string with its escapes undone. `None` when no such challenge has
/// such a parameter.
pub fn read_auth_param(challenge: &str, scheme: &str, name: &str) -> Option<String> {
    let mut rest = challenge;
    let mut current_scheme = "";
    while !rest.is_empty() {
        let name_end = rest.find(['=', ',', ' ', '\t']).unwrap_or(rest.len());
        let candidate = &rest[..name_end];
        let after_name = rest[name_end..].trim_start_matches([' ', '\t']);
        rest = if let Some(value) = after_name.strip_prefix('=') {
            let (read, after_value) = read_param_value(value.trim_start_matches([' ', '\t']));
            if current_scheme.eq_ignore_ascii_case(scheme) && candidate.eq_ignore_ascii_case(name) {
                return read;
            }
            after_value
        } else {
            // A scheme, or a token68 credential, has no `=` after it, and starts a challenge.
            current_scheme = candidate;
            &rest[name_end..]
        };
        rest = rest.trim_start_matches([',', ' ', '\t']);
    }
    None
}

/// One parameter's value at the start of `value`, a quoted string or a token, and what follows
/// it; `None` for an empty token or an unclosed quoted string.
fn read_param_value(value: &str) -> (Option<String>, &str) {
    if let Some(quoted) = value.strip_prefix('"') {
        let mut text = String::new();
        let mut characters = quoted.char_indices();
        while let Some((offset, character)) = characters.next() {
            match character {
                '"' => return (Some(text), &quoted[offset + 1..]),
                '\\' => match characters.next() {
                    Some((_, escaped)) => text.push(escaped),
                    None => break,
                },
                _ => text.push(character),
            }
        }
        return (None, "");
    }
    let end = value.find([',', ' ', '\t']).unwrap_or(value.len());
    ((end > 0).then(|| value[..end].to_owned()), &value[end..])
}
