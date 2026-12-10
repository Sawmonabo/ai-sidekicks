//! The start's own facts in the forms the wire carries them: this machine's device id and a
//! folder's path.

use std::path::Path;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::trust_statement::DeviceId;

use crate::daemon::process::method_inputs::error::MethodInputsError;

/// This machine's own device id, which the served socket and a run's hold on a shell name: a
/// machine's id is the device of every local connection to its service. Fails with
/// [`MethodInputsError::MachineDeviceId`] when the stored id is no device id.
pub(crate) fn device_id_of(machine_id: &MachineId) -> Result<DeviceId, MethodInputsError> {
    DeviceId::new(machine_id.as_str().to_owned()).ok_or_else(|| {
        MethodInputsError::MachineDeviceId {
            machine_id: machine_id.clone(),
        }
    })
}

/// `path` as the wire carries a folder. Fails with [`MethodInputsError::FolderPathText`] when the
/// path's text is refused.
pub(crate) fn filesystem_path(path: &Path) -> Result<FilesystemPath, MethodInputsError> {
    FilesystemPath::new(path.to_string_lossy().into_owned()).map_err(|source| {
        MethodInputsError::FolderPathText {
            path: path.to_path_buf(),
            source,
        }
    })
}
