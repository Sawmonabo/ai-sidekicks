//! Whether a path lies in the Recycle Bin, as the shell lists the bin: the bin is a virtual folder
//! with no path of its own, so each item it lists is read for its own file-system path and
//! compared. Each volume keeps its part of the bin in a `$Recycle.Bin` folder, so a path with no
//! such folder is in no bin and the bin is not listed for it.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use ::windows::Win32::Foundation::{E_INVALIDARG, RPC_E_CHANGED_MODE};
use ::windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use ::windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_RecycleBinFolder, IEnumShellItems, IShellItem, KF_FLAG_DEFAULT,
    SHGetKnownFolderItem, SIGDN_FILESYSPATH,
};

use crate::PathRules;

// The folder each volume keeps its part of the Recycle Bin in.
const RECYCLE_BIN_FOLDER_NAME: &str = "$Recycle.Bin";

/// Whether `path`, a resolved path, is an item the Recycle Bin lists or lies inside one, compared
/// by the system's rules. Fails with the system's error when the bin cannot be read.
pub(crate) fn is_in_trash(path: &Path) -> io::Result<bool> {
    let held = PathRules::NATIVE.comparable_components(path);
    let bin_folder = PathRules::NATIVE.comparable_components(Path::new(RECYCLE_BIN_FOLDER_NAME));
    if !held.iter().any(|component| bin_folder.contains(component)) {
        return Ok(false);
    }
    // SAFETY: the reserved argument is none, as the call requires.
    let joined = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    // A thread already in another apartment reads the bin from there.
    if joined != RPC_E_CHANGED_MODE {
        joined.ok()?;
    }
    let listed = read_item_paths().map(|items| {
        items
            .iter()
            .any(|item| held.starts_with(&PathRules::NATIVE.comparable_components(item)))
    });
    if joined.is_ok() {
        // SAFETY: this call joined the apartment, so it leaves it once.
        unsafe { CoUninitialize() };
    }
    Ok(listed?)
}

// The file-system path of each item the calling user's Recycle Bin lists; an item with none holds
// no folder, so it is passed over, and any other failure to name an item fails the read.
fn read_item_paths() -> ::windows::core::Result<Vec<PathBuf>> {
    // SAFETY: the folder id is a live constant, and no token is given, so the calling user's bin
    // is read.
    let bin: IShellItem =
        unsafe { SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None) }?;
    // SAFETY: the handler id is a live constant, and no bind context is given.
    let items: IEnumShellItems = unsafe { bin.BindToHandler(None, &BHID_EnumItems) }?;
    let mut paths = Vec::new();
    loop {
        let mut next = [None];
        // SAFETY: the slot is live for the call, which writes at most the one item it holds.
        unsafe { items.Next(&mut next, None) }?;
        let [Some(item)] = next else {
            return Ok(paths);
        };
        // SAFETY: the item is live for the call.
        let name = match unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) } {
            Ok(name) => name,
            // What the shell answers for an item with no file-system path.
            Err(error) if error.code() == E_INVALIDARG => continue,
            Err(error) => return Err(error),
        };
        // SAFETY: the call answered a live string ended by a NUL, which the caller frees once,
        // after the copy is taken.
        unsafe {
            paths.push(PathBuf::from(OsString::from_wide(name.as_wide())));
            CoTaskMemFree(Some(name.0.cast_const().cast()));
        }
    }
}
