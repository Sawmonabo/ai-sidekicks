//! Recover a damaged record only far enough to retire its original process. A partial
//! record never authorizes a join or a second shutdown. Discard its telemetry token.

use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::privacy::LaunchRestrictions;
use crate::service::process::LastingCodexService;
use crate::service::record::{LastingServiceRecord, LockedServiceRecord, UnreadableServiceRecord};
use crate::service::supervisor::start::StartFailure;
use crate::service::supervisor::start::kept_records::{
    on_record, record_read_failed, remove_record, repin,
};

/// Returns a readable record or recovers a non-joinable service and starts its drain.
/// Fails if the record cannot be settled or the service cannot be asked to drain.
pub(super) async fn settle_record_read(
    locked: &Arc<LockedServiceRecord>,
    read: io::Result<Option<LastingServiceRecord>>,
) -> Result<Option<LastingServiceRecord>, StartFailure> {
    let unreadable = match read {
        Ok(record) => return Ok(record),
        Err(error) if UnreadableServiceRecord::is_cause_of(&error) => error,
        Err(error) => return Err(record_read_failed(error)),
    };
    let Some((lasting, _record)) =
        settle_unreadable_record(locked, &unreadable, Path::new("")).await?
    else {
        return Ok(None);
    };
    lasting
        .ask_to_drain(locked, None)
        .await
        .map_err(record_read_failed)?;
    on_record(locked, LockedServiceRecord::read)
        .await
        .map_err(record_read_failed)
}

/// Retains a recoverable process, suppresses joins and treats a missing drain marker as
/// uncertain delivery. Fails as a read, re-pin or record update does.
pub(super) async fn settle_unreadable_record(
    locked: &Arc<LockedServiceRecord>,
    unreadable: &io::Error,
    home_socket: &Path,
) -> Result<Option<(LastingCodexService, LastingServiceRecord)>, StartFailure> {
    tracing::warn!(
        record = %locked.file().path().display(),
        error = unreadable as &(dyn Error + 'static),
        "a kept Codex service record does not read, checking the former process"
    );
    let remnant = on_record(locked, LockedServiceRecord::read_remnant)
        .await
        .map_err(record_read_failed)?;
    let Some(process) = remnant.process else {
        remove_record(locked).await?;
        return Ok(None);
    };
    let Some(lasting) = repin(process.clone()).await? else {
        remove_record(locked).await?;
        return Ok(None);
    };
    let record = LastingServiceRecord {
        process,
        personal_home_key: None,
        restrictions: LaunchRestrictions::default(),
        sqlite: None,
        home_socket: remnant
            .home_socket
            .unwrap_or_else(|| home_socket.to_owned()),
        physical_socket: remnant.physical_socket,
        is_draining: remnant.is_draining.unwrap_or(true),
        is_replaced: true,
        telemetry: None,
    };
    let kept = record.clone();
    on_record(locked, move |locked| locked.write(&kept))
        .await
        .map_err(record_read_failed)?;
    Ok(Some((lasting, record)))
}
