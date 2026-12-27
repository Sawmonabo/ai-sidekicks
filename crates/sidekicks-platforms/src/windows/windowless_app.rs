//! The app that shipped this service owns its toasts. Only an interactive login can post
//! them or remove them from that login's notification history.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io;

use ::windows::UI::Notifications::{ToastNotificationHistory, ToastNotificationManager};
use ::windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use ::windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use ::windows::core::HSTRING;
use sidekicks_contracts::app_identity::{APP_BUNDLE_IDENTIFIER, APP_DISPLAY_NAME, BANNER_ARGUMENT};

use crate::windows::address_opening::can_reach_display;
use crate::{
    LastingCommand, NULL_DEVICE_PATH, Spawner, WindowlessLaunch, real_path, spawn_lasting_child,
};

/// Starts the packaged app with no window from this service's own installation. Fails outside
/// a desktop installation or on a failed launch. A noninteractive task leaves it to the login.
pub async fn launch_app_windowless(spawner: &Spawner) -> io::Result<WindowlessLaunch> {
    if !can_reach_display(&[]) {
        return Ok(WindowlessLaunch::Unwatched);
    }
    let child = spawner
        .run(|| {
            let daemon = real_path(&std::env::current_exe()?)?;
            let folder = crate::service::desktop_installation(&daemon).ok_or_else(|| {
                io::Error::new(io::ErrorKind::Unsupported, "no desktop installation")
            })?;
            spawn_lasting_child(LastingCommand {
                program: folder.join(format!("{APP_DISPLAY_NAME}.exe")),
                arguments: vec![BANNER_ARGUMENT.to_owned()],
                working_folder: folder.to_owned(),
                environment: std::env::vars_os().collect(),
                error_output: OpenOptions::new().write(true).open(NULL_DEVICE_PATH)?,
            })
        })
        .await??;
    Ok(WindowlessLaunch::Watched { exit: child.exit })
}

/// Local moments alone use the same tag and group. A linked computer has
/// its own group and the local service cannot settle or withdraw its banners.
pub(crate) fn posted_banners() -> io::Result<HashSet<String>> {
    if !can_reach_display(&[]) {
        return Ok(HashSet::new());
    }
    with_history(|history| {
        let entries = history.GetHistoryWithId(&APP_BUNDLE_IDENTIFIER.into())?;
        let mut moments = HashSet::new();
        for index in 0..entries.Size()? {
            let toast = entries.GetAt(index)?;
            let tag = toast.Tag()?;
            if !tag.is_empty() && tag == toast.Group()? {
                moments.insert(tag.to_string());
            }
        }
        Ok(moments)
    })
}

/// Removes the moment belonging to this application from the current desktop.
pub(crate) fn withdraw_banner(moment_id: &str, group_id: &str) -> io::Result<()> {
    if !can_reach_display(&[]) {
        return Ok(());
    }
    let tag = HSTRING::from(moment_id);
    with_history(|history| {
        history.RemoveGroupedTagWithId(
            &tag,
            &HSTRING::from(group_id),
            &APP_BUNDLE_IDENTIFIER.into(),
        )
    })
}

fn with_history<T>(
    visit: impl FnOnce(ToastNotificationHistory) -> ::windows::core::Result<T>,
) -> io::Result<T> {
    // SAFETY: this thread either joins the runtime or uses its existing apartment.
    let joined = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    if let Err(error) = &joined
        && error.code() != RPC_E_CHANGED_MODE
    {
        return Err(error.clone().into());
    }
    let result = ToastNotificationManager::History().and_then(visit);
    if joined.is_ok() {
        // SAFETY: all history interfaces dropped on this thread before leaving the runtime.
        unsafe { RoUninitialize() };
    }
    Ok(result?)
}
