//! File work runs on the disk that owns the registry. The host alone owns the database.
//! A background read always uses an existing channel, including recovery at guest startup.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{Spawner, distribution_of};
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_workspace::wsl::join;
use tokio::sync::Mutex;

use crate::definition::registry;
use crate::definition::registry::recovery::{Approval, Evidence, Receipt};
use crate::definition::registry::source::{Edit, Read, Source};
use crate::skill;

/// One registry operation on a distribution's private channel.
#[derive(Serialize, Deserialize)]
pub struct Request<T = ()>(Kind, T);

impl<T: Serialize> Operation for Request<T> {
    const SERVICE: &'static str = "registry";
}

/// Selects the registry operation and the frame sequence for its reply.
#[derive(Serialize, Deserialize)]
pub(crate) enum Kind {
    /// Stream registry changes while the distribution is running.
    Watch,
    /// Read the login home during explicit activation.
    Home,
    /// Read skills and visibility settings for one disk.
    Skills,
    /// Read a listed skill file.
    File,
    /// Check draft skill contents for provider-specific references.
    Scan,
    /// Validate a skill edit and plan any file changes.
    Prepare,
    /// Reserve a private staging folder and report its identity.
    Reserve,
    /// Stage skill files and return the evidence needed to publish them.
    Apply,
    /// Publish the staged files and return the updated skill record.
    Publish,
    /// Complete or roll back a skill write according to its durable disposition.
    Finish,
    /// Check whether a selected path exists.
    Exists,
    /// Collect changed agent files below one registry root.
    Definitions,
    /// Read the selected agent file and its revision.
    ReadDefinition,
    /// Apply or recover an agent file edit with approval from the host.
    Write,
    /// Build the selected skills for a session.
    Pack,
}

#[derive(Serialize, Deserialize)]
struct Refusal {
    code: RefusalCode,
    message: String,
    detail: Option<Box<Map<String, Value>>>,
}

// Only Text is followed by a binary body, even when that body is empty.
#[derive(Serialize, Deserialize)]
enum SourceHeader {
    Missing,
    InvalidUtf8(String),
    Text(String),
}

/// The providers registered on the machine serving a library operation.
pub(crate) type Descriptors = Vec<&'static ProviderDescriptor>;

/// A file operation shared by a native library and the guest serving the same request.
pub(crate) trait Work: Serialize + DeserializeOwned + Send + Sync {
    /// Dispatcher entry for this operation.
    const KIND: Kind;
    /// The value encoded in one successful reply.
    type Output: Serialize + DeserializeOwned + Send + Sync;
    /// Run on the owning disk and propagate any refusal or local failure.
    fn run(
        self,
        providers: Descriptors,
    ) -> impl Future<Output = Result<Self::Output, HandlerError>> + Send;
}

/// Run locally or in a live guest, preserving refusals and reporting channel failures.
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
            .ok_or_else(|| internal(not_running(place)))?;
    answer.map_err(Refusal::into_error)
}

impl Refusal {
    fn into_error(self) -> HandlerError {
        DomainError {
            message: self.message,
            code: self.code,
            detail: self.detail,
            source: None,
        }
        .into()
    }
}

/// Keep all phases of one skill journal under the same receipt owner. Retire uses
/// only a live guest and waits for its final file call even past a caller deadline.
pub(crate) async fn write_skill<T: Work>(
    spawner: &Spawner,
    place: Option<&WslPlace>,
    id: &str,
    task: T,
) -> Result<T::Output, HandlerError>
where
    T::Output: 'static,
{
    let Some(place) = place else {
        return task.run(vec![]).await;
    };
    let owner = std::path::Path::new("skills").join(id);
    wsl::confirm_writes(spawner, Some(&owner))
        .await
        .map_err(internal)?;
    let answer: Result<T::Output, Refusal> = wsl::write_request(
        spawner,
        place,
        &owner,
        &Request(T::KIND, ()),
        Some(&task),
        wsl::WritePolicy::Retire(wsl::CALL_DEADLINE),
    )
    .await
    .map_err(internal)?;
    answer.map_err(Refusal::into_error)
}

fn not_running(place: &WslPlace) -> io::Error {
    io::Error::other(format!("{} is no longer running.", place.distro.as_str()))
}

/// Read a saved definition without waking a guest. Discard a partial or
/// oversized reply and propagate failures from the disk or channel.
pub(crate) async fn read_definition(
    spawner: &Spawner,
    place: Option<&WslPlace>,
    task: Read,
) -> Result<Option<Source>, HandlerError> {
    let Some(place) = place else {
        return task.run().await.map_err(internal);
    };
    wsl::request_if_running_with(
        spawner,
        place,
        &Request(Kind::ReadDefinition, task),
        read_source,
    )
    .await
    .map_err(internal)?
    .ok_or_else(|| internal(not_running(place)))
}

async fn read_source(stream: &mut WslStream) -> io::Result<Option<Source>> {
    let (revision, text) = match stream.read_reply::<SourceHeader>().await? {
        SourceHeader::Missing => return Ok(None),
        SourceHeader::InvalidUtf8(revision) => (revision, None),
        SourceHeader::Text(revision) => (revision, Some(read_text(stream).await?)),
    };
    Ok(Some(Source { revision, text }))
}

async fn serve_read(task: Read, mut stream: WslStream) -> io::Result<()> {
    let Some(Source { revision, text }) = task.run().await? else {
        return stream.reply(&SourceHeader::Missing).await;
    };
    let Some(text) = text else {
        return stream.reply(&SourceHeader::InvalidUtf8(revision)).await;
    };
    stream.reply(&SourceHeader::Text(revision)).await?;
    stream.reply_bytes(text.as_bytes()).await
}

async fn read_text(stream: &mut WslStream) -> io::Result<String> {
    let bytes = stream.read_bytes_reply().await?;
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    String::from_utf8(bytes.into())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.utf8_error()))
}

/// The operation id stays the same for the original request and every recovery.
pub(crate) fn definition_owner(id: &str) -> PathBuf {
    std::path::Path::new("agent_definitions").join(id)
}

/// Check a file change on the host and wait for its receipt. Report a canceled
/// denial separately from host failures and uncertain disk or channel results.
pub(crate) async fn edit(
    spawner: &Spawner,
    place: Option<&WslPlace>,
    task: Edit,
    approval: Approval,
) -> Result<Option<Receipt>, HandlerError> {
    // A guest receives only permission or denial. Keep the host's original cause
    // until a terminal reply confirms that the denied edit did not commit.
    let failure = Arc::new(Mutex::new(None));
    let check = {
        let approval = approval.clone();
        let failure = Arc::clone(&failure);
        move |evidence| {
            let approval = approval.clone();
            let failure = Arc::clone(&failure);
            async move {
                match approval.check(evidence).await {
                    Ok(allowed) => allowed,
                    Err(error) => {
                        *failure.lock().await = Some(error);
                        false
                    }
                }
            }
        }
    };
    let result = if let Some(place) = place {
        let (owner, body) = match &task {
            Edit::Recover(_, _, id, ..) => (definition_owner(id), None),
            Edit::Publish { text, .. } => (approval.reserve().await?, Some(text.as_bytes())),
            Edit::Remove(..) => (approval.reserve().await?, None),
        };
        wsl::write_with_checks(
            spawner,
            place,
            &owner,
            &Request(Kind::Write, ()),
            (&task, body),
            wsl::WritePolicy::RunningOnly,
            check,
        )
        .await
    } else {
        tokio::task::spawn_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            task.apply(|evidence| handle.block_on(check(evidence)))
        })
        .await
        .map_err(internal)?
    };
    if let Some(error) = failure.lock().await.take() {
        if matches!(result, Ok(None)) {
            return Err(error);
        }
        tracing::error!(
            error = &error as &(dyn std::error::Error + 'static),
            "Failed to authorize a definition write without a confirmed denial"
        );
    }
    if matches!(result, Ok(None)) && approval.canceled() {
        return Err(HandlerError::Canceled);
    }
    result.map_err(internal)
}

async fn serve_edit(mut stream: WslStream) -> io::Result<()> {
    type Step = wsl::WriteStep<Option<Evidence>, Option<Receipt>>;
    let mut task = stream.read_reply::<Edit>().await?;
    if let Edit::Publish { text, .. } = &mut task {
        *text = read_text(&mut stream).await?;
    }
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

/// Start the guest if needed and return its login home or the launch or request error.
pub(crate) async fn activate(spawner: &Spawner, place: &WslPlace) -> io::Result<PathBuf> {
    wsl::request(spawner, place, &Request(Kind::Home, ())).await
}

/// Open a watch in a live guest, returning none when stopped or an error on channel failure.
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
        Kind::Reserve => reply_write::<skill::save::Reserve>(stream).await,
        Kind::Apply => reply_write::<skill::save::Apply>(stream).await,
        Kind::Publish => reply_write::<skill::save::Publish>(stream).await,
        Kind::Finish => reply_write::<skill::save::Finish>(stream).await,
        Kind::Exists => reply::<Exists>(args, stream, providers).await,
        Kind::Definitions => reply::<registry::scan::Collect>(args, stream, providers).await,
        Kind::ReadDefinition => serve_read(serde_json::from_value(args)?, stream).await,
        Kind::Write => serve_edit(stream).await,
        Kind::Pack => reply::<skill::pack::Build>(args, stream, providers).await,
    }
}

async fn reply<T: Work>(
    args: Value,
    stream: WslStream,
    providers: &[&'static ProviderDescriptor],
) -> io::Result<()> {
    respond(
        serde_json::from_value::<T>(args)?,
        stream,
        providers.to_vec(),
    )
    .await
}

async fn reply_write<T: Work>(mut stream: WslStream) -> io::Result<()> {
    let task = tokio::time::timeout(wsl::CALL_DEADLINE, stream.read_reply::<T>()).await??;
    respond(task, stream, vec![]).await
}

async fn respond<T: Work>(
    task: T,
    mut stream: WslStream,
    providers: Descriptors,
) -> io::Result<()> {
    let result = task.run(providers).await;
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

/// Check a path on its owning disk, propagating errors from the file system.
#[derive(Serialize, Deserialize)]
pub(crate) struct Exists(
    /// Path in the owning machine's spelling.
    pub(crate) PathBuf,
);

impl Work for Exists {
    const KIND: Kind = Kind::Exists;
    type Output = bool;
    async fn run(self, _: Descriptors) -> Result<bool, HandlerError> {
        tokio::fs::try_exists(self.0).await.map_err(internal)
    }
}

/// Append a child using the folder's native or guest spelling.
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
