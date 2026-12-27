//! Preview's session tabs, browser preferences and connection-bound desktop reports.

mod files;
pub(crate) mod marks;
mod screencast;

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_browser::host::Browser;
use sidekicks_browser::page_link::PageLink as _;
use sidekicks_browser::pages::Refusal;
use sidekicks_contracts::browser::{
    BrowserChromiumFetch, BrowserChromiumRead, BrowserCookieClear, BrowserSiteDataClear,
    BrowserSiteDataForget, BrowserSiteDataList,
};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use sidekicks_contracts::preview::methods::{
    PreviewDevServerSubscribe, PreviewPageActivate, PreviewPageClose, PreviewPageNavigate,
    PreviewPageOpen, PreviewPageReorder, PreviewPageSubscribe, PreviewPageZoomUpdate,
};
use sidekicks_contracts::preview::page::PreviewAddressRefusedDetails;
use sidekicks_contracts::preview::page_host::{
    PreviewPageDebuggerReport, PreviewPageDownloadReport, PreviewPageLocalInputReport,
    PreviewPageMenuReport, PreviewPageSiteDataCarry, PreviewPageSizeReport,
    PreviewPageStagingFolderRead, PreviewPageTargetReport, PreviewReceivedResponse,
};
use sidekicks_contracts::preview::staging::PreviewPageStagingFolderReadResponse;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_ipc::stream::latest_value::{watch_changes, watch_values};

use crate::ipc::local_gateway::page_host::PageHostRole;

fn failure(error: sidekicks_workflow::engine::ports::PortError) -> HandlerError {
    match error.downcast_ref::<Refusal>() {
        Some(Refusal::CannotStart(reason)) => {
            DomainError::new(error.to_string(), RefusalCode::PreviewBrowserCannotStart)
                .with_detail(reason)
                .into()
        }
        Some(Refusal::Address(reason)) => {
            DomainError::new(error.to_string(), RefusalCode::PreviewAddressRefused)
                .with_detail(PreviewAddressRefusedDetails { reason: *reason })
                .into()
        }
        Some(Refusal::NoSession) => {
            DomainError::new(error.to_string(), RefusalCode::SessionNotFound).into()
        }
        Some(Refusal::FilePath) => {
            DomainError::new(error.to_string(), RefusalCode::PreviewFilePathRefused).into()
        }
        Some(Refusal::NoPage) => {
            DomainError::new(error.to_string(), RefusalCode::PreviewPageNotFound).into()
        }
        None if error.is::<sidekicks_browser::screencast::EditRefused>() => {
            DomainError::new(error.to_string(), RefusalCode::PreviewEditRefused).into()
        }
        None => HandlerError::Internal(error),
    }
}

fn verify_host(host: &PageHostRole, transport: u64) -> Result<u64, HandlerError> {
    if host.transport_id() != Some(transport) {
        return Err(DomainError::new(
            "Only the desktop can report a page.",
            RefusalCode::AuthCallerRefused,
        )
        .into());
    }
    Ok(transport)
}

/// Registers page operations and accepts debugger results only from the active desktop host.
pub(crate) fn register(
    registry: &mut MethodRegistryBuilder,
    browser: Arc<Browser<PageHostRole>>,
    host: Arc<PageHostRole>,
    attachments: Arc<dyn sidekicks_provider::driver::attachments::AttachmentResolver>,
    pipeline: Arc<sidekicks_artifact::validation::ArtifactPipeline>,
) -> Result<(), RegistrationError> {
    let lists = Arc::clone(&browser);
    registry.register_subscription::<PreviewPageSubscribe, _>(
        move |request, _, subscription_id| {
            let browser = Arc::clone(&lists);
            async move {
                let pages = browser
                    .subscribe(request.session_id)
                    .await
                    .map_err(failure)?;
                let feed = watch_values(pages);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;

    let servers = Arc::clone(&browser);
    registry.register_subscription::<PreviewDevServerSubscribe, _>(
        move |request, _, subscription_id| {
            let browser = Arc::clone(&servers);
            async move {
                let updates = browser
                    .subscribe_servers(request.session_id)
                    .await
                    .map_err(failure)?;
                let feed = watch_changes(updates, |reading| async move {
                    reading
                        .transpose()
                        .map_err(|kind| HandlerError::Internal(std::io::Error::from(kind).into()))
                });
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;

    macro_rules! method {
        ($name:ty,$call:ident,$arg:ident $(,$request:ident)?)=>{
            let service=Arc::clone(&browser);
            registry.register::<$name,_>(move|$arg,_|{
                let browser=Arc::clone(&service);
                async move{browser.$call($($request)?).await.map_err(failure)}.boxed()
            })?;
        };
    }
    method!(PreviewPageOpen, open, request, request);
    method!(PreviewPageActivate, activate, request, request);
    method!(PreviewPageClose, close, request, request);
    method!(PreviewPageReorder, reorder, request, request);
    method!(PreviewPageNavigate, navigate, request, request);
    method!(PreviewPageZoomUpdate, zoom, request, request);
    method!(BrowserChromiumRead, chromium, _request);
    method!(BrowserChromiumFetch, fetch, _request);
    method!(BrowserSiteDataList, sites, _request);
    screencast::register(registry, &browser)?;
    files::register(registry, &browser, attachments, pipeline)?;
    method!(BrowserCookieClear, clear_cookies, request, request);
    method!(BrowserSiteDataForget, forget, request, request);
    method!(BrowserSiteDataClear, clear, _request);

    let link = Arc::clone(&host);
    let pages = Arc::clone(&browser);
    registry.register::<PreviewPageStagingFolderRead, _>(move |request, context| {
        let link = Arc::clone(&link);
        let browser = Arc::clone(&pages);
        async move {
            let owner = verify_host(&link, context.transport_id.0)?;
            browser
                .bind_partition(owner, request.partition_id)
                .await
                .map_err(failure)?;
            let folder =
                FilesystemPath::new(browser.staging().folder().to_string_lossy().into_owned())
                    .map_err(|error| HandlerError::Internal(error.into()))?;
            Ok(PreviewPageStagingFolderReadResponse { folder })
        }
        .boxed()
    })?;

    macro_rules! report{
        ($name:ty,|$service:ident,$owner:ident,$request:ident|$body:block)=>{
            let link=Arc::clone(&host);
            let target=Arc::clone(&browser);
            registry.register::<$name,_>(move|$request,context|{
                let link=Arc::clone(&link);
                let $service=Arc::clone(&target);
                async move{
                    let $owner=verify_host(&link,context.transport_id.0)?;
                    $body
                    Ok(PreviewReceivedResponse{received:Default::default()})
                }.boxed()
            })?;
        };
    }
    report!(PreviewPageTargetReport, |service, owner, request| {
        service.target(owner, request).await.map_err(failure)?;
    });
    report!(PreviewPageDebuggerReport, |service, owner, request| {
        service.report(owner, &request).map_err(failure)?;
    });
    report!(PreviewPageMenuReport, |service, owner, request| {
        service.menu(owner, request);
    });
    report!(PreviewPageLocalInputReport, |service, owner, request| {
        service.local_input(owner, &request.page_id);
    });
    report!(PreviewPageSizeReport, |service, owner, request| {
        service.size(owner, &request.page_id, request.is_held);
    });
    let files = Arc::clone(&browser);
    let link = Arc::clone(&host);
    registry.register::<PreviewPageDownloadReport, _>(move |request, context| {
        let browser = Arc::clone(&files);
        let host = Arc::clone(&link);
        async move {
            let owner = verify_host(&host, context.transport_id.0)?;
            browser.download(owner, request).await.map_err(failure)
        }
        .boxed()
    })?;
    registry.register::<PreviewPageSiteDataCarry, _>(move |_, context| {
        let browser = Arc::clone(&browser);
        let host = Arc::clone(&host);
        async move {
            let owner = verify_host(&host, context.transport_id.0)?;
            browser.carry(owner).await.map_err(failure)
        }
        .boxed()
    })?;
    Ok(())
}
