//! Windows supplies the account environment directly, without a login shell.

use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{FALSE, TRUE};
use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};

use crate::session_child::SessionCommand;
use crate::windows::known_folder::{program_files_folder, system_folder};
use crate::windows::pinned_process::current_process;
use crate::windows::process_user::open_process_token;
use crate::windows::wide_text::read_wide_string;

/// Native environment names redirected to a private home before launch.
pub const PRIVATE_HOME_VARIABLES: [&str; 4] = ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"];

/// A private service's command environment with system tools and no account variables.
pub fn isolated_service_environment(home: &Path) -> Vec<(String, String)> {
    let home = home.to_string_lossy().into_owned();
    let system = system_folder();
    let root = system.parent().expect("the system folder has a parent");
    let programs = program_files_folder();
    let search_path = std::env::join_paths([
        system.as_path(),
        root,
        &system.join(r"WindowsPowerShell\v1.0"),
        &programs.join(r"Git\cmd"),
        &programs.join(r"Git\bin"),
        &programs.join(r"PowerShell\7"),
    ])
    .expect("Windows folder names cannot contain double quotes");
    let root = root.to_string_lossy().into_owned();
    let mut environment =
        Vec::from(PRIVATE_HOME_VARIABLES.map(|name| (name.to_owned(), home.clone())));
    environment.extend([
        ("SystemRoot".to_owned(), root.clone()),
        ("WINDIR".to_owned(), root),
        (
            "ComSpec".to_owned(),
            system.join("cmd.exe").to_string_lossy().into_owned(),
        ),
        (
            "PATH".to_owned(),
            search_path.to_string_lossy().into_owned(),
        ),
        ("TEMP".to_owned(), home.clone()),
        ("TMP".to_owned(), home),
    ]);
    environment
}

/// The account's login shell: always `None`, since Windows names none. Never fails.
pub fn login_shell() -> io::Result<Option<PathBuf>> {
    Ok(None)
}

/// Leaves `command` as it is: Windows has no login shell, and a program's command line has no
/// separate name to set.
pub fn name_as_login_shell(_command: &mut SessionCommand, _shell: &Path) {}

/// Rereads the account's variables over the service's inherited environment. Fails if the
/// process token or the account environment cannot be read or the block cannot be freed.
pub(crate) fn account_environment() -> io::Result<Vec<(String, String)>> {
    let token = open_process_token(current_process(), TOKEN_QUERY | TOKEN_DUPLICATE)?;
    let mut block = std::ptr::null_mut();
    // SAFETY: the token is live with both rights required for a primary token.
    if unsafe { CreateEnvironmentBlock(&raw mut block, token.as_raw_handle(), TRUE) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    let mut cursor = block.cast::<u16>();
    let mut pairs = Vec::new();
    loop {
        // SAFETY: the block contains NUL-terminated wide strings and a final empty entry.
        let entry = unsafe { read_wide_string(cursor) };
        if entry.is_empty() {
            break;
        }
        // SAFETY: the next entry starts immediately after this string and its terminator.
        cursor = unsafe { cursor.add(entry.encode_wide().count() + 1) };
        let text = entry.to_string_lossy();
        // A leading equals sign records the parent's per-drive working folder. Such entries
        // have no variable name a child can set and belong to the parent's working directory.
        if let Some((name, value)) = text.split_once('=')
            && !name.is_empty()
        {
            pairs.push((name.to_owned(), value.to_owned()));
        }
    }
    // SAFETY: this is the block returned by CreateEnvironmentBlock. All entries were copied.
    if unsafe { DestroyEnvironmentBlock(block) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(pairs)
}
