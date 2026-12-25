//! A distribution applies its own personal setup on launch and after saves. Only account IDs
//! cross the channel. After a switch the sign-in may differ from the configuration's owner.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::wsl::{guest_environment, guest_folders, running_distributions};
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::account::credential_home::{home_path, is_account_home};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::rules::RuleFileRequest;
use sidekicks_provider::wsl::GuestHome;

use super::SetupCopies;
use crate::DESCRIPTOR;
use crate::lifecycle::internal;
use crate::session::distribution::Request;
use crate::session::rules::FileRequest;
use crate::spawn::environment::claude_config_folder;

// The WSL server serves exactly one login for the life of its connection.
static COPIES: OnceLock<Arc<SetupCopies>> = OnceLock::new();

/// Refresh the actual configuration home before reading its settings for account pins.
/// Temporary sign-in folders and the terminal user's own folder receive no copies.
pub(crate) async fn hand_over(
    spawner: &Spawner,
    guest: &GuestHome,
    environment: &[(String, String)],
    user: Option<ProviderAccountId>,
) -> Result<Option<PathBuf>, DriverError> {
    let Some(folder) = claude_config_folder(environment, PathRules::Posix)
        .filter(|folder| is_account_home(&guest.data, folder))
    else {
        return Ok(None);
    };
    let account = owner(&guest.data, &folder).map_err(internal)?;
    RuleFileRequest::send::<()>(
        spawner,
        guest,
        DESCRIPTOR.provider_id(),
        &FileRequest::Session(Request::HandOver { account, user }, None),
    )
    .await?;
    Ok(Some(guest.host_path(&folder)))
}

/// Stop each active server's updates. A disconnected server has lost its watches already.
pub(crate) async fn forget_in_distributions(
    spawner: &Spawner,
    account: &ProviderAccountId,
) -> Result<(), DriverError> {
    let places = running_distributions(spawner).borrow().clone();
    let request = FileRequest::Session(Request::ForgetSetup(account.clone()), None);
    let results = futures::future::join_all(places.iter().map(|place| {
        RuleFileRequest::send_if_running::<()>(spawner, place, DESCRIPTOR.provider_id(), &request)
    }))
    .await;
    for result in results {
        let _ = result?;
    }
    Ok(())
}

/// Use the server's login and data folder for the same setup and watch as a native session.
pub(crate) async fn apply(
    spawner: &Spawner,
    account: &ProviderAccountId,
    user: Option<ProviderAccountId>,
) -> io::Result<()> {
    let guest = guest_folders(spawner)?;
    let copies = COPIES
        .get_or_init(|| SetupCopies::new(guest.data.clone(), Some(guest.mounted_data.clone())));
    let login = guest_environment(spawner)?.clone();
    if copies
        .hand_over(login, &home_path(&guest.data, account), user)
        .await
        .map_err(io::Error::other)?
    {
        Ok(())
    } else {
        Err(io::ErrorKind::NotFound.into())
    }
}

/// Drop this sign-in's interest only after any in-flight update finishes.
pub(crate) async fn forget(account: &ProviderAccountId) {
    if let Some(copies) = COPIES.get() {
        copies.forget(account).await;
    }
}

// Decode only the exact location assigned to a local account. Recheck on the guest, whose
// path rules and view of links and bind mounts are authoritative.
fn owner(data: &Path, folder: &Path) -> io::Result<ProviderAccountId> {
    folder
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| ProviderAccountId::new(name.to_owned()))
        .filter(|id| PathRules::NATIVE.posix_form(&home_path(data, id)) == folder.to_string_lossy())
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}
