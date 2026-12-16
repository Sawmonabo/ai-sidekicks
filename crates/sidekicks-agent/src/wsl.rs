//! File work runs on the disk that owns the registry. The host alone owns the database.
//! A background read always uses an existing channel, including recovery at guest startup.

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{Spawner, distribution_of};
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_workspace::wsl::join;

use crate::definition::registry;
use crate::skill;

/// One registry operation on a distribution's private channel.
#[derive(Serialize, Deserialize)]
pub struct Request<T = ()>(Kind, T);

impl<T: Serialize> Operation for Request<T> {
    const SERVICE: &'static str = "registry";
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Kind {
    Watch,
    Home,
    Skills,
    File,
    Scan,
    Prepare,
    Apply,
    Finish,
    Exists,
    Definitions,
    Write,
    Pack,
}

#[derive(Serialize, Deserialize)]
struct Refusal {
    code: RefusalCode,
    message: String,
    detail: Option<Box<Map<String, Value>>>,
}

pub(crate) type Descriptors = Vec<&'static ProviderDescriptor>;

/// A file operation shared by a native library and the guest serving the same request.
pub(crate) trait Work: Serialize + DeserializeOwned + Send + Sync {
    const KIND: Kind;
    type Output: Serialize + DeserializeOwned + Send + Sync;
    fn run(
        self,
        providers: Descriptors,
    ) -> impl Future<Output = Result<Self::Output, HandlerError>> + Send;
}

pub(crate) async fn execute<T: Work>(
    spawner: &Spawner,
    place: Option<&WslPlace>,
    providers: Descriptors,
    task: T,
) -> Result<T::Output, HandlerError> {
    let Some(place) = place else {
        return task.run(providers).await;
    };
    let answer: Result<T::Output, Refusal> =
        wsl::request_if_running(spawner, place, &Request(T::KIND, task))
            .await
            .map_err(internal)?
            .ok_or_else(|| internal(format!("{} is no longer running.", place.distro.as_str())))?;
    answer.map_err(|failure| {
        DomainError {
            message: failure.message,
            code: failure.code,
            detail: failure.detail,
            source: None,
        }
        .into()
    })
}

pub(crate) fn home(spawner: &Spawner) -> io::Result<PathBuf> {
    wsl::guest_folders(spawner)?
        .data
        .parent()
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("No home directory for the registry"))
}

pub(crate) async fn activate(spawner: &Spawner, place: &WslPlace) -> io::Result<PathBuf> {
    wsl::request(spawner, place, &Request(Kind::Home, ())).await
}

pub(crate) async fn observe<T: Serialize>(
    spawner: &Spawner,
    place: &WslPlace,
    roots: T,
) -> io::Result<Option<WslStream>> {
    wsl::observe(spawner, place, &Request(Kind::Watch, roots)).await
}

/// Serves one file request, keeping provider parsing on the same side as the source files.
pub async fn serve(
    spawner: &Spawner,
    arguments: Value,
    stream: WslStream,
    providers: &'static [&'static ProviderDescriptor],
) -> io::Result<()> {
    let Request(kind, args) = serde_json::from_value::<Request<Value>>(arguments)?;
    match kind {
        Kind::Home => {
            let mut stream = stream;
            stream.reply(&home(spawner)?).await
        }
        Kind::Watch => skill::watch::serve(spawner, args, stream, providers).await,
        Kind::Skills => reply::<skill::registry::Read>(args, stream, providers).await,
        Kind::File => reply::<skill::folder::ReadFile>(args, stream, providers).await,
        Kind::Scan => reply::<skill::scan::Scan>(args, stream, providers).await,
        Kind::Prepare => reply::<skill::save::Prepare>(args, stream, providers).await,
        Kind::Apply => reply::<skill::save::Apply>(args, stream, providers).await,
        Kind::Finish => reply::<skill::save::Finish>(args, stream, providers).await,
        Kind::Exists => reply::<Exists>(args, stream, providers).await,
        Kind::Definitions => reply::<registry::scan::Collect>(args, stream, providers).await,
        Kind::Write => reply::<registry::write::Edit>(args, stream, providers).await,
        Kind::Pack => reply::<skill::pack::Build>(args, stream, providers).await,
    }
}

async fn reply<T: Work>(
    args: Value,
    mut stream: WslStream,
    providers: &[&'static ProviderDescriptor],
) -> io::Result<()> {
    let result = serde_json::from_value::<T>(args)?
        .run(providers.to_vec())
        .await;
    let answer = match result {
        Ok(value) => Ok(value),
        Err(HandlerError::Refused(error)) => Err(Refusal {
            code: error.code,
            message: error.message,
            detail: error.detail,
        }),
        Err(error) => return Err(io::Error::other(error)),
    };
    stream.reply(&answer).await
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Exists(pub(crate) PathBuf);

impl Work for Exists {
    const KIND: Kind = Kind::Exists;
    type Output = bool;
    async fn run(self, _: Descriptors) -> Result<bool, HandlerError> {
        tokio::fs::try_exists(self.0).await.map_err(internal)
    }
}

pub(crate) fn child(place: Option<&WslPlace>, folder: &std::path::Path, name: &str) -> PathBuf {
    join(place.cloned().map(Place::Wsl).as_ref(), folder, name)
}

/// A native chooser returns a Windows share for a guest file. Never infer its owner from
/// the Linux path alone or let a share for another distribution reattach this record.
pub(crate) fn picked(path: &str, place: Option<&WslPlace>) -> Option<PathBuf> {
    let path = std::path::Path::new(path);
    match (distribution_of(path), place) {
        (Some(unc), Some(owner)) if unc.distro.eq_ignore_ascii_case(owner.distro.as_str()) => {
            Some(unc.linux_path.into())
        }
        (None, None) => Some(path.to_owned()),
        (None, Some(_)) if path.to_string_lossy().starts_with('/') => Some(path.to_owned()),
        _ => None,
    }
}

fn internal(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> HandlerError {
    HandlerError::Internal(error.into())
}
