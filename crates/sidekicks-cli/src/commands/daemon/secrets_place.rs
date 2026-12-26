//! Where the background service keeps an account's secrets, read from the record in its data
//! folder by a command that cannot ask the service, such as one run under `sudo`.

use std::io;
use std::path::Path;

use anyhow::Context as _;
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::daemon::secrets_place::{
    PLACE_RECORD_BYTES, PlaceRecord, PlaceRecordReadError, SECRETS_PLACE_RECORD_FILE_NAME,
    parse_place_record,
};
use sidekicks_platforms::HeldFolder;
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::missing_entry::MissingEntry as _;

/// The record of where the secrets are in the data folder under `home`, or `None` when the
/// service has recorded none. Fails, naming the file, when it cannot be read or does not parse.
pub(crate) fn read_secrets_place(home: &Path) -> anyhow::Result<Option<PlaceRecord>> {
    let folder = home.join(DAEMON_DATA_FOLDER_NAME);
    let path = folder.join(SECRETS_PLACE_RECORD_FILE_NAME);
    let read = || -> io::Result<Option<FileSnapshot>> {
        let Some(parent) = HeldFolder::open_stored(&folder, &folder).none_if_missing()? else {
            return Ok(None);
        };
        FileSnapshot::read_isolated(&parent, &path, PLACE_RECORD_BYTES)
    };
    read()
        .map_err(PlaceRecordReadError::Read)
        .and_then(|file| file.map(|file| parse_place_record(&file.bytes)).transpose())
        .with_context(|| {
            format!(
                "could not read where the secrets are kept from {}",
                path.display()
            )
        })
}
