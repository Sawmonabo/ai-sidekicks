//! One watch cursor consumes the latest complete list. A busy driver accumulates one pending
//! revision, and sessions compare the revision of their own pack before doing any work.

use std::sync::{Arc, Weak};

use sidekicks_contracts::skill::SkillListResponse;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::SkillLibrary;

/// Refreshes live sessions after publication, coalescing writes in the same burst.
pub(super) async fn watch_changes(
    library: Weak<SkillLibrary>,
    mut changed: watch::Receiver<Arc<SkillListResponse>>,
    stop: CancellationToken,
) {
    let refresh = async {
        while changed.changed().await.is_ok() {
            tokio::task::yield_now().await;
            changed.borrow_and_update();
            let Some(library) = library.upgrade() else {
                break;
            };
            for (provider, driver) in library.providers().drivers() {
                if let Err(error) = driver.refresh_skills().await {
                    tracing::error!(%provider, %error, "could not refresh the running sessions' skills");
                }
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
            if let Err(error) = library.refresh().await {
                tracing::error!(%error, "could not read updated provider skills");
            }
        }
    };
    tokio::select! {
        ()=stop.cancelled()=>{},
        ()=reload=>{},
    }
}
