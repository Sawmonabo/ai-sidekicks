//! The machine's account switches. Only an explicit wake change can ask for installation
//! or removal. Neither prompt holds account publication or blocks unrelated settings.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{MachineSettings, MachineSettingsChange};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::WakeHelperStatus;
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

/// Bind the machine settings writer to the account plane's observer and shutdown guard.
pub(crate) fn account_maintenance(
    observer: Arc<ProviderAccountObserver>,
    sign_in: Arc<ProviderSignInBroker>,
    helper: Option<Arc<dyn MachineWakeHelper>>,
) -> UpdateMaintenance {
    Arc::new(move |file, change| {
        let observer = Arc::clone(&observer);
        let sign_in = Arc::clone(&sign_in);
        let helper = helper.clone();
        async move {
            // Finish the change even if the client disconnects during the prompt or file write.
            tokio::spawn(async move {
                let _change = sign_in.begin_account_change()?;
                update(&file, &observer, helper.as_deref(), change).await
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
    if let Some(helper) = helper
        && matches!(change, MachineSettingsChange::WakeForWindowStart(true))
        && !file.read().await?.settings.wake_for_window_start
        && !matches!(
            helper.status().await,
            Ok(WakeHelperStatus::Installed | WakeHelperStatus::TurnedOff)
        )
    {
        helper.install().await.map_err(|error| {
            let words = error.to_string().replace('\0', " ");
            let reason = cut_to_code_points(&words, 1024);
            DomainError::new(
                format!("The helper was not installed: {reason}."),
                RefusalCode::MachineWakeHelperInstallFailed,
            )
            .with_source(error)
        })?;
        installed_here = true;
    }
    let result = observer
        .update_maintenance(change, async |change| Ok(file.update(change).await?))
        .await;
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
            tracing::warn!(error = %error, "the unused wake helper could not be removed");
        }
    }
    result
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
    if !matches!(helper.status().await, Ok(WakeHelperStatus::Missing)) {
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
