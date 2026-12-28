//! The machine's account switches. Only an explicit wake change can ask for installation
//! or removal. Neither prompt holds account publication or blocks unrelated settings.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{MachineSettings, MachineSettingsChange};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{WakeHelperError, WakeHelperStatus};
use sidekicks_provider::account::observer::ProviderAccountObserver;
use sidekicks_provider::account::sign_in::ProviderSignInBroker;
use sidekicks_provider::account::wake_helper::MachineWakeHelper;
use sidekicks_std::text_cut::cut_to_code_points;

use super::file::MachineSettingsFile;

/// Save a maintenance preference and update all eligible accounts before replying.
pub(crate) type UpdateMaintenance = Arc<
    dyn Fn(
            Arc<MachineSettingsFile>,
            MachineSettingsChange,
        ) -> BoxFuture<'static, Result<MachineSettings, HandlerError>>
        + Send
        + Sync,
>;

/// How this profile can enable a wake. Isolated services have no authority to
/// administer the machine helper even on behalf of its registered user.
#[derive(Clone)]
pub(crate) enum WakeAccess {
    /// The platform schedules wakes without installing a helper.
    Direct,
    /// This profile cannot install or administer the machine's helper.
    Isolated,
    /// Wake settings and bookings share this helper's registration.
    Helper(Arc<dyn MachineWakeHelper>),
}

/// Bind the machine settings writer to the account plane's observer and shutdown guard.
pub(crate) fn account_maintenance(
    observer: Arc<ProviderAccountObserver>,
    sign_in: Arc<ProviderSignInBroker>,
    wake: WakeAccess,
) -> UpdateMaintenance {
    Arc::new(move |file, change| {
        let observer = Arc::clone(&observer);
        let sign_in = Arc::clone(&sign_in);
        let wake = wake.clone();
        async move {
            // Finish the change even if the client disconnects during the prompt or file write.
            tokio::spawn(async move {
                let _change = sign_in.begin_account_change()?;
                let helper = match &wake {
                    WakeAccess::Isolated if matches!(change, MachineSettingsChange::WakeForWindowStart(true)) => {
                        return Err(DomainError::new(
                            "The helper was not installed: an isolated profile cannot schedule a wake on this computer.",
                            RefusalCode::MachineWakeHelperInstallFailed,
                        ).into());
                    }
                    WakeAccess::Isolated | WakeAccess::Direct => None,
                    WakeAccess::Helper(helper) => Some(helper.as_ref()),
                };
                update(&file, &observer, helper, change).await
            })
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?
        }
        .boxed()
    })
}

async fn update(
    file: &MachineSettingsFile,
    observer: &ProviderAccountObserver,
    helper: Option<&dyn MachineWakeHelper>,
    change: MachineSettingsChange,
) -> Result<MachineSettings, HandlerError> {
    let helper = helper.filter(|_| matches!(change, MachineSettingsChange::WakeForWindowStart(_)));
    // A later enable must wait for an earlier off to cancel bookings and remove the helper.
    let _wake_change = match helper {
        Some(helper) => Some(helper.settings().write().await),
        None => None,
    };
    let mut installed_here = false;
    let mut registration = None;
    if let Some(helper) = helper
        && matches!(change, MachineSettingsChange::WakeForWindowStart(true))
        && !file.read().await?.settings.wake_for_window_start
        && !installed(helper).await
    {
        registration = helper.install().await.map_err(install_failure)?;
        installed_here = registration.is_none();
    }
    let result = observer
        .update_maintenance(change, async |change| {
            let settings = file.update(change).await?;
            // Account publication is held. Only a confirmed installation can
            // reach the observer's timer queue after this save.
            if let Some(pending) = registration.take()
                && let Err(error) = pending.finish(true).await
            {
                file.update(MachineSettingsChange::WakeForWindowStart(false))
                    .await?;
                return Err(install_failure(error).into());
            }
            Ok(settings)
        })
        .await;
    // The save was refused or its preparation failed. The original prompt
    // owns rollback, including any partial registration it encountered.
    if let Some(pending) = registration {
        pending.finish(false).await.map_err(install_failure)?;
    }
    if let Some(helper) = helper {
        if result
            .as_ref()
            .is_ok_and(|settings| !settings.wake_for_window_start)
        {
            remove_helper(observer, helper).await?;
        } else if installed_here
            && result.is_err()
            && let Err(error) = remove_helper(observer, helper).await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the unused wake helper could not be removed"
            );
        }
    }
    result
}

// A socket entry can survive an activation failure. Verify the queue on
// explicit enable without activating a privileged handler on every status read.
async fn installed(helper: &dyn MachineWakeHelper) -> bool {
    match helper.status().await {
        Ok(WakeHelperStatus::TurnedOff) => true,
        Ok(WakeHelperStatus::Installed) => helper.booked().await.is_ok(),
        Ok(WakeHelperStatus::Missing) | Err(_) => false,
    }
}

fn install_failure(error: WakeHelperError) -> DomainError {
    let words = error.to_string().replace('\0', " ");
    let reason = cut_to_code_points(&words, 1024);
    DomainError::new(
        format!("The helper was not installed: {reason}."),
        RefusalCode::MachineWakeHelperInstallFailed,
    )
    .with_source(error)
}

// The off choice is already durable. Repeating it retries cleanup without enabling wakes.
async fn remove_helper(
    observer: &ProviderAccountObserver,
    helper: &dyn MachineWakeHelper,
) -> Result<(), DomainError> {
    if !observer.release_wakes().await {
        return Err(DomainError::new(
            "A scheduled wake could not be canceled. Try again to cancel it and remove the helper.",
            RefusalCode::MachineWakeHelperCleanupFailed,
        ));
    }
    // A missing socket can still have a registration and live bookings.
    if helper.cancels_on_removal()
        || !matches!(helper.status().await, Ok(WakeHelperStatus::Missing))
    {
        helper.uninstall().await.map_err(|error| {
            let words = error.to_string().replace('\0', " ");
            let reason = cut_to_code_points(&words, 1024);
            DomainError::new(
                format!("The wake helper could not be removed: {reason}."),
                RefusalCode::MachineWakeHelperCleanupFailed,
            )
            .with_source(error)
        })?;
    }
    Ok(())
}
