//! Whether the person allows a legacy launchd property list in the system's login items: the
//! answer of `SMAppService.statusForLegacyURL` for the list, read beside whether the list is still
//! in place. The wake helper's list and the command line's own login agent are read through it.
//! A list turned off there is still started by launchd when asked, so whoever starts it reads this
//! first.

use std::fs;
use std::io;
use std::path::Path;

use objc2_foundation::NSURL;
use objc2_service_management::{SMAppService, SMAppServiceStatus};

/// What the login items say of a legacy property list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoginItemStatus {
    /// The list is in place and allowed to run.
    Allowed,
    /// The list is in place, but the person turned it off in the login items.
    TurnedOff,
    /// The list is gone, or the login items do not know it.
    Missing,
}

/// Why the login items' status of a list could not be read.
#[derive(Debug)]
pub(crate) enum LoginItemStatusError {
    /// Whether the list is in place could not be read.
    File(io::Error),
    /// The system answered a status this build does not know.
    UnknownStatus {
        /// The status's number.
        value: isize,
    },
}

/// The login items' status of the legacy property list at `list_path`, which is absolute. Blocks
/// on the system's answer. Fails with [`LoginItemStatusError::File`] when the list's folder cannot
/// be read, and with [`LoginItemStatusError::UnknownStatus`] on a status this build does not know.
pub(crate) fn read_login_item_status(
    list_path: &Path,
) -> Result<LoginItemStatus, LoginItemStatusError> {
    let has_list = match fs::symlink_metadata(list_path) {
        Ok(_) => true,
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => false,
        Err(source) => return Err(LoginItemStatusError::File(source)),
    };
    let list_url = NSURL::from_file_path(list_path).expect("the property list's path is absolute");
    // SAFETY: the URL is a live file URL for the call, which only reads the login items.
    let status = unsafe { SMAppService::statusForLegacyURL(&list_url) };
    login_item_status(status, has_list)
}

// The status from the login items' answer for a list and whether the list is in place: a list gone
// is missing whatever the login items still record.
fn login_item_status(
    status: SMAppServiceStatus,
    has_list: bool,
) -> Result<LoginItemStatus, LoginItemStatusError> {
    if !has_list {
        return Ok(LoginItemStatus::Missing);
    }
    match status {
        SMAppServiceStatus::Enabled => Ok(LoginItemStatus::Allowed),
        SMAppServiceStatus::RequiresApproval => Ok(LoginItemStatus::TurnedOff),
        SMAppServiceStatus::NotRegistered | SMAppServiceStatus::NotFound => {
            Ok(LoginItemStatus::Missing)
        }
        SMAppServiceStatus(value) => Err(LoginItemStatusError::UnknownStatus { value }),
    }
}
