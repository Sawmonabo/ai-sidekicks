//! The machine's git-host list, validated by the same tools that read change requests.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::git::hosting::{
    GitHost, GitHostAddRequest, GitHostAddResponse, GitHostInvalidDetails, GitHostInvalidReason,
    GitHostKind, GitHostListResponse, GitHostRemoveRequest, GitHostRemoveResponse,
};
use sidekicks_contracts::git::methods::{GitHostAdd, GitHostList, GitHostRemove};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::hosting;
use sidekicks_workspace::git::process::{
    GitRunner,
    hosting::{HostingError, signed_in},
};

/// The registered host list and the runner that locates signed-in hosting tools.
pub(crate) struct GitHosts {
    /// Checks whether a hosting tool is signed in before adding a host.
    pub(crate) git: GitRunner,
    /// Lists registered hosts and checks for an existing registration.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// Saves and removes host registrations.
    pub(crate) writer: Arc<DatabaseWriter>,
}

/// Install the hosting controls on the same machine as the repositories.
pub(crate) fn register_git_hosts(
    builder: &mut MethodRegistryBuilder,
    hosts: GitHosts,
) -> Result<(), RegistrationError> {
    let hosts = Arc::new(hosts);
    let reads = Arc::clone(&hosts.reads);
    builder.register::<GitHostList, _>(move |_: EmptyPayload, _: HandlerContext| {
        let reads = Arc::clone(&reads);
        async move {
            let hosts = reads
                .read(ReadLength::Short, |reader| {
                    hosting::list(reader).map_err(HostingError::from)
                })
                .await
                .map_err(|error| HandlerError::Internal(error.into()))?;
            Ok(GitHostListResponse { hosts })
        }
        .boxed()
    })?;
    let writer = Arc::clone(&hosts.writer);
    builder.register::<GitHostRemove, _>(
        move |request: GitHostRemoveRequest, _: HandlerContext| {
            let writer = Arc::clone(&writer);
            async move {
                let removed = match hosting::canonical_name(request.host.as_str()) {
                    Some(name) => hosting::remove(&writer, &name)
                        .await
                        .map_err(HandlerError::Internal)?,
                    None => false,
                };
                Ok(GitHostRemoveResponse { removed })
            }
            .boxed()
        },
    )?;
    builder.register::<GitHostAdd, _>(move |request: GitHostAddRequest, _: HandlerContext| {
        let hosts = Arc::clone(&hosts);
        async move {
            Ok(GitHostAddResponse {
                host: hosts.add(request).await?,
            })
        }
        .boxed()
    })
}

impl GitHosts {
    async fn add(&self, request: GitHostAddRequest) -> Result<GitHost, HandlerError> {
        let host = hosting::canonical_name(request.host.as_str())
            .ok_or_else(|| invalid(GitHostInvalidReason::NotAHostName))?;
        let name = host.clone();
        let existing = self
            .reads
            .read(ReadLength::Short, move |reader| {
                hosting::find(reader, name.as_str()).map_err(HostingError::from)
            })
            .await
            .map_err(|error| HandlerError::Internal(error.into()))?;
        if let Some(existing) = existing {
            return Ok(existing);
        }
        for kind in [GitHostKind::Github, GitHostKind::Gitlab] {
            if signed_in(&self.git, kind, host.as_str())
                .await
                .map_err(|error| HandlerError::Internal(error.into()))?
            {
                return hosting::register(
                    &self.writer,
                    &GitHost {
                        host,
                        kind,
                        added_at: WireInstant::now(),
                    },
                )
                .await
                .map_err(HandlerError::Internal);
            }
        }
        Err(invalid(GitHostInvalidReason::NotAnswered).into())
    }
}

fn invalid(reason: GitHostInvalidReason) -> DomainError {
    DomainError::new(
        "The git host could not be registered.",
        RefusalCode::GitHostInvalid,
    )
    .with_detail(GitHostInvalidDetails { reason })
}
