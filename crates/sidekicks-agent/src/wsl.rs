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
use crate::definition::registry::recovery::{Approval, Evidence, Receipt};
use crate::definition::registry::source::Edit;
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
    ReadDefinition,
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

// The operation id stays the same for the original request and every recovery.
pub(crate) fn definition_owner(id: &str) -> PathBuf {
    std::path::Path::new("agent_definitions").join(id)
}

pub(crate) async fn edit(
    spawner: &Spawner,
    place: Option<&WslPlace>,
    task: Edit,
    approval: Approval,
) -> Result<Option<Receipt>, HandlerError> {
    let check = approval.clone();
    let result = if let Some(place) = place {
        let owner = match &task {
            Edit::Recover(_, _, id, ..) => definition_owner(id),
            Edit::Publish { .. } | Edit::Remove(..) => approval.reserve().await?,
        };
        wsl::write_with_checks(
            spawner,
            place,
            &owner,
            &Request(Kind::Write, ()),
            &task,
            wsl::WritePolicy::RunningOnly,
            move |evidence| {
                let check = check.clone();
                async move {
                    match check.check(evidence).await {
                        Ok(allowed) => allowed,
                        Err(error) => {
                            tracing::error!(
                                error = &error as &(dyn std::error::Error + 'static),
                                "Failed to authorize a guest definition write"
                            );
                            false
                        }
                    }
                }
            },
        )
        .await
    } else {
        tokio::task::spawn_blocking(move || {
            let mut failure = None;
            let result = task.apply(|evidence| {
                match tokio::runtime::Handle::current().block_on(check.check(evidence)) {
                    Ok(allowed) => allowed,
                    Err(error) => {
                        failure = Some(io::Error::other(error));
                        false
                    }
                }
            });
            failure.map_or(result, Err)
        })
        .await
        .map_err(internal)?
    };
    if approval.canceled() && matches!(result, Ok(None))
        || approval.canceled()
            && result
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::Interrupted)
    {
        return Err(HandlerError::Canceled);
    }
    result.map_err(internal)
}

async fn serve_edit(mut stream: WslStream) -> io::Result<()> {
    type Step = wsl::WriteStep<Option<Evidence>, Option<Receipt>>;
    let task = stream.read_reply::<Edit>().await?;
    tokio::task::spawn_blocking(move || {
        let handle = tokio::runtime::Handle::current();
        let mut failure = None;
        let result = task.apply(|evidence| {
            let answer = handle.block_on(async {
                tokio::time::timeout(wsl::CALL_DEADLINE, async {
                    stream.reply(&Step::Check(evidence)).await?;
                    stream.read_reply::<bool>().await
                })
                .await?
            });
            match answer {
                Ok(allowed) => allowed,
                Err(error) => {
                    failure = Some(error);
                    false
                }
            }
        });
        if let Some(error) = failure {
            return Err(error);
        }
        handle.block_on(stream.finish_write::<Option<Evidence>, _>(result))
    })
    .await?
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
            stream.reply(&wsl::guest_folders(spawner)?.login).await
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
        Kind::ReadDefinition => reply::<registry::source::Read>(args, stream, providers).await,
        Kind::Write => serve_edit(stream).await,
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
