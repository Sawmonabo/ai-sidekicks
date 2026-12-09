//! Reads Codex's version out of its `initialize` reply's `userAgent`, which also carries the
//! caller's own name and version.

use serde::Deserialize;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_provider::driver::ReportedVersionReading;

/// The client name the daemon sends at every Codex handshake, which Codex echoes at the start of
/// its `userAgent`; it holds no `/` and no whitespace.
pub(crate) const CODEX_CLIENT_NAME: &str = "ai-sidekicks-daemon";

/// The member of an `initialize` reply the version is read from.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexInitializeReply {
    /// Codex's agent text, `None` when the reply carried none as text.
    #[serde(default)]
    pub(crate) user_agent: Option<String>,
}

/// The version in `user_agent`: only the word right after `<client_name>/` counts, and only in its
/// canonical form, since the agent text names other versions too. `client_name` is the name the
/// daemon sent at the handshake, holding no `/` and no whitespace.
pub(super) fn read_reported_version(
    user_agent: Option<&str>,
    client_name: &str,
) -> ReportedVersionReading {
    let Some(user_agent) = user_agent else {
        return ReportedVersionReading::UnreadableReply(String::new());
    };
    match user_agent.split_once('/') {
        Some((name, rest)) if name == client_name => {
            let token = rest
                .find(is_ecmascript_whitespace)
                .map_or(rest, |end| &rest[..end]);
            ReportedVersionReading::from_token(token, user_agent)
        }
        Some(_) | None => ReportedVersionReading::UnreadableReply(user_agent.to_owned()),
    }
}
