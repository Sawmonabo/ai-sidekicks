//! A selected resource stays on its listing connection. The provider handles its native
//! resources and authorizes any private copy. A URI is never read as a local path.

use sha2::{Digest as _, Sha256};
use sidekicks_artifact::staging::StagingSource;
use sidekicks_artifact::validation::normalize_file_name;
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::provider::driver::commands::McpConnectionOrigin;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::draft::{SessionAttachmentRefusalCause, SessionResourcePart};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{ComposedText, NonEmptyText};
use sidekicks_mcp::client::resources::{McpResourceReadError, McpResourceSelection};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceContent, McpResourceReadSource,
};
use tokio_util::sync::CancellationToken;

use super::{PickContent, copy_failed, count_of, resource_refusal_name};
use crate::ipc::handlers::session::mcp_servers::{McpServerMethods, is_server_working};

// The cause a server the session does not read as working, or its provider does not run, is
// refused with, nothing asked of it.
pub(crate) const SERVER_NOT_CONNECTED: &str = "Server not connected";

// The cause a read that answered no content is refused with, so no item goes unanswered.
const NO_CONTENT: &str = "No content";

// The causes a failed read is refused with, each naming only the failure's kind; a raw error
// can carry the server's address, headers or command.
const READ_FAILED: &str = "Read failed";
const PROVIDER_REFUSED: &str = "Refused by the provider";
const NO_ANSWER: &str = "No answer";
const TURN_RUNNING: &str = "Turn running";
const SERVER_UNREACHABLE: &str = "Server unreachable";
const UNREADABLE_CONTENT: &str = "Unreadable content";

/// Keep credential ownership visible without exposing a server's configuration.
pub(crate) fn provider_sign_in(provider: &str) -> String {
    format!("{provider} holds this server's sign-in")
}

/// A server can repeat its resource address in the name the picker displays.
pub(crate) fn listed_name(name: &ComposedText, server: &McpServerName) -> ComposedText {
    let display =
        if url::Url::parse(name.as_str()).is_ok() || name.as_str().contains(['?', '#', '@']) {
            resource_name(name.as_str(), server)
        } else {
            normalize_file_name(name.as_str()).as_str().to_owned()
        };
    ComposedText::new(display).expect("a normalized file name has visible text")
}

/// A resource chosen by the person, including any shared transport that listed it.
pub(crate) struct ResourcePick<'a> {
    /// The server as known in this session.
    pub(crate) server_name: &'a McpServerName,
    /// The address this server listed.
    pub(crate) uri: &'a NonEmptyText,
    /// Absent on a native or private read.
    pub(crate) origin: Option<&'a McpConnectionOrigin>,
}

/// The contents `server_name` answers for `uri` in `session_id`, in the server's order, or the
/// item's refusal: a server not working, one whose sign-in the provider holds, a read that failed,
/// or one that answered nothing. No connection is opened and the driver is
/// not asked for a server that is not working.
pub(crate) async fn read_resource(
    servers: &McpServerMethods,
    driver: &dyn ProviderDriver,
    provider_name: &str,
    session_id: SessionId,
    pick: ResourcePick<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<McpResourceContent>, SessionAttachmentRefusalCause> {
    let ResourcePick {
        server_name,
        uri,
        origin,
    } = pick;
    if !is_server_working(&servers.statuses, session_id, server_name) {
        return Err(copy_failed(SERVER_NOT_CONNECTED));
    }
    let selected = match origin {
        Some(origin) => McpResourceSelection::Listed {
            server: server_name,
            origin,
        },
        None => {
            let source = cancel
                .run_until_cancelled(driver.read_mcp_resource(
                    session_id,
                    server_name.clone(),
                    uri.as_str().to_owned(),
                ))
                .await
                .ok_or_else(|| copy_failed(READ_FAILED))?
                .map_err(|error| copy_failed(driver_failure(&error).1))?;
            match source {
                McpResourceReadSource::Read(contents) => return require_contents(contents),
                McpResourceReadSource::Reach(target) => McpResourceSelection::Private(target),
                McpResourceReadSource::SignedInByProvider => {
                    return Err(copy_failed(provider_sign_in(provider_name)));
                }
            }
        }
    };
    let contents = servers
        .client
        .read_server_resource(session_id, selected, uri.as_str(), &servers.spawner, cancel)
        .await
        .map_err(|error| copy_failed(client_failure_cause(&error)))?;
    require_contents(contents)
}

fn require_contents(
    contents: Vec<McpResourceContent>,
) -> Result<Vec<McpResourceContent>, SessionAttachmentRefusalCause> {
    if contents.is_empty() {
        return Err(copy_failed(NO_CONTENT));
    }
    Ok(contents)
}

/// The name a resource's content is stored and shown under: the last non-empty segment of its
/// address, else the server's name.
pub(super) fn resource_name(uri: &str, server_name: &McpServerName) -> String {
    let parsed = url::Url::parse(uri).ok();
    let segment = parsed
        .as_ref()
        .and_then(url::Url::path_segments)
        .and_then(|mut parts| parts.rfind(|part| !part.is_empty()))
        .filter(|part| !part.contains('@'))
        .unwrap_or_else(|| server_name.as_str());
    normalize_file_name(segment).as_str().to_owned()
}

// Bind an explicit retry to exactly the same bytes and server content. A new list selection
// may take changed bytes, but a retry must never substitute a sibling with the same name.
pub(super) async fn resource_files(
    contents: Vec<McpResourceContent>,
    server: &McpServerName,
    selected: &NonEmptyText,
    retry: Option<&SessionResourcePart>,
    cancel: &CancellationToken,
) -> Result<Vec<PickContent>, SessionAttachmentRefusalCause> {
    let server = server.clone();
    let selected = selected.clone();
    let retry = retry.cloned();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        let mut selection = Sha256::new();
        for value in [server.as_str(), selected.as_str()] {
            selection.update(count_of(value.len()).to_be_bytes());
            selection.update(value.as_bytes());
        }
        for (offset, content) in contents.into_iter().enumerate() {
            let index = SafeInt::new(count_of(offset)).expect("a resource index fits on the wire");
            if retry.as_ref().is_some_and(|part| part.index != index) {
                continue;
            }
            let (uri, bytes) = match content {
                McpResourceContent::Text { uri, text, .. } => (uri, text.into_bytes()),
                McpResourceContent::Blob { uri, bytes, .. } => (uri, bytes),
            };
            let mut hash = selection.clone();
            hash.update(count_of(uri.len()).to_be_bytes());
            hash.update(uri.as_bytes());
            for chunk in bytes.chunks(ARTIFACT_CHUNK_MAX_BYTES) {
                if cancel.is_cancelled() {
                    return Err(copy_failed("Copy interrupted"));
                }
                hash.update(chunk);
            }
            let part = SessionResourcePart {
                index,
                digest: Sha256Hex::new(base16ct::lower::encode_string(&hash.finalize()))
                    .expect("SHA-256 has 64 hex digits"),
                size_bytes: SafeInt::new(count_of(bytes.len()))
                    .expect("a resource reply fits on the wire"),
            };
            if retry.as_ref().is_some_and(|expected| *expected != part) {
                continue;
            }
            let file_name = resource_name(&uri, &server);
            files.push(PickContent {
                name: resource_refusal_name(file_name.clone()),
                part: Some(part),
                source: StagingSource::Bytes { file_name, bytes },
            });
        }
        if files.is_empty() {
            Err(copy_failed("Resource changed"))
        } else {
            Ok(files)
        }
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "could not prepare resource contents"
        );
        Err(copy_failed(READ_FAILED))
    })
}

// The cause of the driver's failed read: a server its provider does not run reads as the working
// check's, and every other failure by its kind alone.
pub(crate) fn driver_failure(error: &DriverError) -> (RefusalCode, &'static str) {
    let cause = match error {
        DriverError::Refused(refusal) if refusal.code == RefusalCode::McpServerNotRunning => {
            return (RefusalCode::McpServerNotRunning, SERVER_NOT_CONNECTED);
        }
        DriverError::Refused(_) => PROVIDER_REFUSED,
        DriverError::Unanswered(_) => NO_ANSWER,
        DriverError::SessionTurnInFlight { .. } => TURN_RUNNING,
        DriverError::SteerTurnEnded(_)
        | DriverError::RunRefused(_)
        | DriverError::CapabilityProbe(_)
        | DriverError::ExecutableUnresolvable(_)
        | DriverError::ModelCatalogUnreadable(_)
        | DriverError::ProviderAxisInvalid(_)
        | DriverError::RuleNotKept(_)
        | DriverError::SkillNotListed(_)
        | DriverError::NoPersonServerEntry(_)
        | DriverError::SignInFailed(_)
        | DriverError::Internal(_) => READ_FAILED,
    };
    (RefusalCode::ProviderUnavailable, cause)
}

// The cause of the daemon's own failed read, by its kind.
fn client_failure_cause(error: &McpResourceReadError) -> &'static str {
    match error {
        McpResourceReadError::Reach(_) => SERVER_UNREACHABLE,
        McpResourceReadError::Read(_) => READ_FAILED,
        McpResourceReadError::Unreadable => UNREADABLE_CONTENT,
    }
}
