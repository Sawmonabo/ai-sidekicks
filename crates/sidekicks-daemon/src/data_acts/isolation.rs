//! Checks existing test data before startup or offline actions can act on its records.

use std::error::Error;
use std::path::Path;

use sidekicks_provider::driver::PROVIDER_REGISTRATIONS;
use sidekicks_shell::orphan::guard::has_orphan_records;

use crate::data_acts::erase::read_volume_folders;
use crate::data_acts::provider_accounts::read_homes_to_erase;

/// Refuses a fixture that names accounts, processes or session folders on other volumes.
/// Fails when those records cannot be read.
pub(crate) async fn check_isolated_data_state(
    data_folder: &Path,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    check_isolated_process_state(data_folder).await?;
    check_isolated_store_state(data_folder).await
}

/// Refuses existing records that could lead the daemon to signal a process outside the fixture.
pub(crate) async fn check_isolated_process_state(
    data_folder: &Path,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if has_orphan_records(data_folder).await? {
        return Err("the store holds orphaned process records".into());
    }
    let data_folder = data_folder.to_path_buf();
    tokio::task::spawn_blocking(move || {
        for provider in PROVIDER_REGISTRATIONS {
            if let Some(services) = provider.recorded_services
                && (services.has_records)(&data_folder)?
            {
                return Err("the store holds provider service records".into());
            }
        }
        Ok(())
    })
    .await?
}

/// Refuses the store's external account and volume records before the running service uses them.
pub(crate) async fn check_isolated_store_state(
    data_folder: &Path,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    if !read_homes_to_erase(data_folder).await?.is_empty() {
        return Err("the store holds provider accounts".into());
    }
    let data_folder = data_folder.to_path_buf();
    tokio::task::spawn_blocking(move || {
        if !read_volume_folders(&data_folder)?.is_empty() {
            return Err("the store names session folders on other volumes".into());
        }
        Ok(())
    })
    .await?
}
