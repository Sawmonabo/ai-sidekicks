//! One watch cursor consumes the latest complete list. A busy driver accumulates one pending
//! revision, and sessions compare the revision of their own pack before doing any work.

use std::error::Error;
use std::sync::{Arc, Weak};

use futures::future::join_all;
use sidekicks_contracts::skill::SkillListResponse;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_ipc::registry::HandlerError;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::SkillLibrary;
use super::refusal::internal;

/// A manual reload completes only after every driver has seen the new lists.
pub(crate) type ReloadReply = oneshot::Sender<Result<(), HandlerError>>;

/// Refreshes live sessions after publication, coalescing writes in the same burst.
pub(crate) async fn watch_changes(
    library: Weak<SkillLibrary>,
    mut changed: watch::Receiver<Arc<SkillListResponse>>,
    mut requests: mpsc::Receiver<ReloadReply>,
    stop: CancellationToken,
) {
    let refresh = async {
        loop {
            let request = tokio::select! {
                biased;
                request = requests.recv() => match request {
                    Some(request) => Some(request),
                    None => break,
                },
                result = changed.changed() => {
                    if result.is_err() { break; }
                    tokio::task::yield_now().await;
                    requests.try_recv().ok()
                }
            };
            let Some(library) = library.upgrade() else {
                break;
            };
            let force_reload = request.is_some();
            let mut failure = None;
            if force_reload {
                failure = library.refresh(true).await.err();
                let definitions = match library.agents.get().and_then(Weak::upgrade) {
                    Some(agents) => agents.refresh(None, &[]).await,
                    None => Err(internal("The registry stopped.")),
                };
                if let Err(error) = definitions {
                    tracing::error!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "Could not refresh saved agents"
                    );
                    failure.get_or_insert(error);
                }
            }
            // Deliver successful edits even if another file failed. Changes made during a
            // driver call stay pending, and neither registry lock crosses the call.
            changed.borrow_and_update();
            let deliveries = library
                .providers()
                .drivers()
                .map(|(provider, driver)| async move {
                    driver.refresh_skills(force_reload).await.map_err(|error| {
                        tracing::error!(
                            %provider,
                            error = &RedactedError::new(&error) as &(dyn Error + 'static),
                            "Could not refresh the running sessions' packs"
                        );
                        internal(error)
                    })
                });
            for result in join_all(deliveries).await {
                if let Err(error) = result {
                    failure.get_or_insert(error);
                }
            }
            if let Some(reply) = request
                && reply.send(failure.map_or(Ok(()), Err)).is_err()
            {
                tracing::debug!("The caller stopped waiting for a registry reload");
            }
        }
    };
    tokio::select! {
        () = stop.cancelled() => {},
        () = refresh => {},
    }
}

/// One provider may report the same change to every conversation on a service.
pub(super) async fn observe_providers(
    library: Weak<SkillLibrary>,
    mut changed: watch::Receiver<()>,
    stop: CancellationToken,
) {
    let reload = async {
        while changed.changed().await.is_ok() {
            tokio::task::yield_now().await;
            changed.borrow_and_update();
            let Some(library) = library.upgrade() else {
                break;
            };
            if let Err(error) = library.refresh(false).await {
                tracing::error!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not read updated provider skills"
                );
            }
        }
    };
    tokio::select! {
        ()=stop.cancelled()=>{},
        ()=reload=>{},
    }
}
