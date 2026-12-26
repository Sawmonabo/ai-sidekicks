//! A distribution applies its login's setup and the host's project decisions under one lock.
//! Account ids select local files even after the person switched to another sign-in.

use std::io;
use std::sync::{Arc, OnceLock};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::wsl::{guest_environment, guest_folders, running_distributions};
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::account::credential_home::{home_account, home_path, is_account_home};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::rules::RuleFileRequest;
use sidekicks_provider::wsl::{GuestHome, GuestTarget};

use super::SetupCopies;
use crate::DESCRIPTOR;
use crate::lifecycle::internal;
use crate::mcp::config::ConfigProfile;
use crate::mcp::config::trust::ProjectChange;
use crate::session::conversation_home::guest_config_account;
use crate::session::distribution::Request;
use crate::session::rules::FileRequest;
use crate::spawn::environment::{claude_config_folder, is_claude_telemetry_name};
use crate::spawn::settings::account_pins::read_account_telemetry;

// The WSL server serves exactly one login for the life of its connection.
static COPIES: OnceLock<Arc<SetupCopies>> = OnceLock::new();

/// Refresh the configuration home and return only its telemetry variable names.
/// Temporary sign-in folders and the terminal user's own folder receive no copies.
pub(crate) async fn hand_over(
    spawner: &Spawner,
    guest: &GuestHome,
    environment: &[(String, String)],
    user: Option<ProviderAccountId>,
) -> Result<Option<Vec<String>>, DriverError> {
    let Some(folder) = claude_config_folder(environment, PathRules::Posix)
        .filter(|folder| is_account_home(&guest.data, folder))
    else {
        return Ok(None);
    };
    let account = guest_config_account(&guest.data, &folder).map_err(internal)?;
    let names: Vec<String> = Request::HandOver { account, user }
        .send(spawner, guest)
        .await?;
    if !names.iter().all(|name| is_claude_telemetry_name(name)) {
        return Err(internal(io::Error::from(io::ErrorKind::InvalidData)));
    }
    Ok(Some(names))
}

/// Stop each active server's updates. A disconnected server has lost its watches already.
pub(crate) async fn forget_in_distributions(
    spawner: &Spawner,
    account: &ProviderAccountId,
) -> Result<(), DriverError> {
    let places = running_distributions(spawner).borrow().clone();
    let request = FileRequest::Session(Request::ForgetSetup(account.clone()), None);
    let results = futures::future::join_all(places.iter().map(|place| {
        RuleFileRequest::send_if_running::<()>(
            spawner,
            GuestTarget::Running(place),
            DESCRIPTOR.provider_id(),
            &request,
        )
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
) -> io::Result<Vec<String>> {
    let guest = guest_folders(spawner)?;
    let copies = COPIES
        .get_or_init(|| SetupCopies::new(guest.data.clone(), Some(guest.mounted_data.clone())));
    let login = guest_environment(spawner)?.clone();
    let held = Arc::clone(&copies.handed_over).lock_owned().await;
    let home = home_path(&guest.data, account);
    if copies
        .hand_over(held, login, &home, user)
        .await
        .map_err(io::Error::other)?
    {
        read_account_telemetry(&home)
            .await
            .map_err(io::Error::other)
    } else {
        Err(io::ErrorKind::NotFound.into())
    }
}

/// The host verifies each retained owner against the registry or its removal mark.
pub(crate) async fn retained_homes(
    account: &ProviderAccountId,
) -> io::Result<Vec<ProviderAccountId>> {
    let Some(copies) = COPIES.get() else {
        return Ok(Vec::new());
    };
    copies
        .handed_over
        .lock()
        .await
        .retained_homes(account)
        .iter()
        .map(|path| home_account(path))
        .collect()
}

/// Edit the managed profile only after rechecking the service's own storage and login.
pub(crate) async fn project_config(
    spawner: &Spawner,
    account: &ProviderAccountId,
    profile: Option<ConfigProfile>,
    change: ProjectChange,
) -> io::Result<()> {
    let guest = guest_folders(spawner)?;
    let copies = COPIES
        .get_or_init(|| SetupCopies::new(guest.data.clone(), Some(guest.mounted_data.clone())));
    let _held = copies.handed_over.lock().await;
    let login = guest_environment(spawner)?.snapshot();
    change
        .apply(&guest.data, account, profile, &login, &guest.login)
        .await
}

/// Drop this sign-in's interest only after any in-flight update finishes.
pub(crate) async fn forget(account: &ProviderAccountId) {
    if let Some(copies) = COPIES.get() {
        copies.forget(account).await;
    }
}
