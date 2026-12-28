//! Read the original JSON in the invoking filesystem. No diagnostic quotes
//! a rejected key or value. Messages, hooks and MCP settings can contain secrets.

use std::collections::HashSet;
use std::fmt;
use std::io::{self, IsTerminal as _, Read as _};
use std::path::{self, Path};

use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::wire::attachment::{ReceivedError, parse_received};
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use tokio_util::sync::CancellationToken;

use super::CommandClient;
use crate::exit_codes::CommandFailure;
use crate::input::read_stdin;

/// Read a complete method request without echoing input. Refuse an interactive terminal,
/// unreadable input or invalid fields.
pub(super) async fn request<M: Method + 'static>(
    client: &CommandClient<'_>,
    file: &Path,
) -> anyhow::Result<M::Params> {
    if file == Path::new("-") && io::stdin().is_terminal() {
        return Err(CommandFailure::InputTerminal(M::DESCRIPTOR.method).into());
    }
    read_request(M::DESCRIPTOR.method, file, client.cancel, |bytes| {
        parse_received::<M::Params>(bytes, Vec::new())
    })
    .await
}

/// Read a bounded request, refusing duplicate keys before the contract
/// reader builds an object. Propagate cancellation and safe input errors.
pub(super) async fn read_request<T>(
    kind: &'static str,
    file: &Path,
    cancel: &CancellationToken,
    parse: impl FnOnce(&[u8]) -> Result<T, ReceivedError>,
) -> anyhow::Result<T> {
    let read = async {
        if file == Path::new("-") {
            read_stdin(|input| {
                let mut bytes = Vec::new();
                input
                    .take(MAX_MESSAGE_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                Ok(bytes)
            })
            .await
            .map_err(|error| {
                let cause = error
                    .downcast_ref::<io::Error>()
                    .map_or(io::ErrorKind::Other, io::Error::kind);
                CommandFailure::InputUnreadable(kind, cause)
            })
        } else {
            read_within_ceiling(file, |path| {
                let absolute = path::absolute(path)?;
                FileSnapshot::read(&absolute, MAX_MESSAGE_BYTES, |_| Ok(()))
                    .map(|snapshot| snapshot.bytes)
            })
            .await
            .map_err(|failure| {
                let cause = failure.kind();
                if cause == io::ErrorKind::FileTooLarge {
                    too_large(kind)
                } else {
                    CommandFailure::InputUnreadable(kind, cause)
                }
            })
        }
    };
    let bytes = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ClientError::Canceled.into()),
        result = read => result?,
    };
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(too_large(kind).into());
    }
    serde_json::from_slice::<UniqueMembers>(&bytes).map_err(|error| {
        CommandFailure::InputInvalid(
            kind,
            format!(
                "Check the JSON and repeated keys at line {}, column {}.",
                error.line(),
                error.column()
            ),
        )
    })?;
    // Check the original shape. Deserializing directly into the request would
    // also allow a positional array wherever an object is required.
    parse(&bytes).map_err(|_invalid| {
        CommandFailure::InputInvalid(
            kind,
            format!("Check the fields against the {kind} request format."),
        )
        .into()
    })
}

fn too_large(kind: &'static str) -> CommandFailure {
    CommandFailure::InputInvalid(kind, format!("Use at most {MAX_MESSAGE_BYTES} bytes."))
}

// In particular a hook's free-form handler is a map. A typed read alone
// would silently keep only the last occurrence of its command.
struct UniqueMembers;

impl<'de> Deserialize<'de> for UniqueMembers {
    fn deserialize<D: Deserializer<'de>>(reader: D) -> Result<Self, D::Error> {
        reader.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for UniqueMembers {
    type Value = Self;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON with unique object keys")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self, M::Error> {
        let mut keys = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(M::Error::custom("duplicate key"));
            }
            map.next_value::<Self>()?;
        }
        Ok(self)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut items: S) -> Result<Self, S::Error> {
        while items.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }

    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }
}
