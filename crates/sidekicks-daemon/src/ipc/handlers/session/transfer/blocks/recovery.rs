//! Recheck every requested position independently, even after an earlier short read.
//! The recovery algorithms and their MIT notices are described in the daemon's NOTICE.

use std::fs::File;
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::ops::Range;

use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::wire::integer::BoundedInt;
use sidekicks_contracts::wire::list::BoundedVec;

use super::files::Payload;
use super::inventory::Page;
use super::{
    Block, CancellationToken, EmptyPayload, HandlerError, SessionTransferGapsResponse,
    SessionTransferPage, SessionTransferRange, SessionTransferSendRequest, SessionTransfers,
    StoredTree, changed, check_cancel, disk, files, internal, statement,
};

pub(super) async fn gaps(
    service: &SessionTransfers,
    root: StoredTree,
    key: SessionTransferPage,
    cancel: CancellationToken,
) -> Result<SessionTransferGapsResponse, HandlerError> {
    let page = Page::selected(service, &key).await?;
    let page = tokio::task::spawn_blocking(move || reconcile(&root, page, &cancel))
        .await
        .map_err(internal)??;
    record(service, &page).await?;
    let missing = missing(&page)?;
    Ok(SessionTransferGapsResponse {
        missing: BoundedVec::new(missing).ok_or_else(changed)?,
    })
}

// Adapted from bao-tree's valid_ranges and yield_if_valid. This inventory already
// authenticates each leaf, so no outboard tree or prefix assumption is needed.
fn reconcile(
    root: &StoredTree,
    mut page: Page,
    cancel: &CancellationToken,
) -> Result<Page, HandlerError> {
    let mut buffer = vec![0; ARTIFACT_CHUNK_MAX_BYTES];
    let mut verified = 0;
    let mut index = 0;
    for group in page
        .blocks()
        .chunk_by(|left, right| left.payload == right.payload)
    {
        check_cancel(cancel)?;
        let payload = Payload::select(root, group[0].payload.as_str(), true)?;
        let file = payload.staged()?;
        let size = group[0].size.get();
        if file.metadata().map_err(disk)?.len() > size {
            file.set_len(size).map_err(disk)?;
        }
        for block in group {
            check_cancel(cancel)?;
            if valid(&file, block, &mut buffer)? {
                verified |= 1i64 << index;
            }
            index += 1;
        }
        // This also makes a prior write durable when its receipt was lost.
        payload.flush_staged(&file)?;
    }
    // Include a payload directory that might have been created by an interrupted call.
    root.flush_ancestry().map_err(disk)?;
    page.verified = verified;
    Ok(page)
}

fn valid(file: &File, block: &Block, buffer: &mut [u8]) -> Result<bool, HandlerError> {
    let Some(range) = files::extent(block)? else {
        return Ok(true);
    };
    let bytes = &mut buffer[..range.len];
    match sidekicks_platforms::read_exact_at(file, bytes, range.offset) {
        Ok(()) => Ok(files::matches(&range, block, bytes)),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(disk(error)),
    }
}

// Adapted from iroh-blobs LocalInfo::missing. Subtract verified positions from
// this one requested page and coalesce adjacent holes.
fn missing(page: &Page) -> Result<Vec<SessionTransferRange>, HandlerError> {
    let mut gaps = Vec::new();
    let mut start = None;
    for index in 0..=page.blocks().len() {
        if index < page.blocks().len() && page.verified & (1i64 << index) == 0 {
            start.get_or_insert(index);
        } else if let Some(first) = start.take() {
            gaps.push(wire_range(first..index)?);
        }
    }
    Ok(gaps)
}

pub(super) fn wire_range(range: Range<usize>) -> Result<SessionTransferRange, HandlerError> {
    Ok(SessionTransferRange {
        start: BoundedInt::new(i64::try_from(range.start).map_err(internal)?)
            .ok_or_else(changed)?,
        end: BoundedInt::new(i64::try_from(range.end).map_err(internal)?).ok_or_else(changed)?,
    })
}

pub(super) fn positions(
    range: SessionTransferRange,
    count: usize,
) -> Result<Range<usize>, HandlerError> {
    let start = usize::try_from(range.start.get()).map_err(internal)?;
    let end = usize::try_from(range.end.get()).map_err(internal)?;
    if start >= end || end > count {
        return Err(changed());
    }
    Ok(start..end)
}

pub(super) async fn receive(
    service: &SessionTransfers,
    root: StoredTree,
    request: SessionTransferSendRequest,
    cancel: CancellationToken,
) -> Result<EmptyPayload, HandlerError> {
    let mut page = Page::selected(service, &request.page).await?;
    let positions = positions(request.range, page.blocks().len())?;
    let page = tokio::task::spawn_blocking(move || {
        let mut bytes = request.bytes.as_bytes();
        let mut parts = Vec::new();
        for index in positions {
            let block = &page.blocks()[index];
            let range = files::extent(block)?.ok_or_else(changed)?;
            let (part, rest) = bytes.split_at_checked(range.len).ok_or_else(changed)?;
            if !files::matches(&range, block, part) {
                return Err(changed());
            }
            parts.push((index, range.offset, part));
            bytes = rest;
        }
        if !bytes.is_empty() {
            return Err(changed());
        }
        let mut buffer = vec![0; ARTIFACT_CHUNK_MAX_BYTES];
        for (index, offset, part) in parts {
            check_cancel(&cancel)?;
            let block = &page.blocks()[index];
            let payload = Payload::select(&root, block.payload.as_str(), true)?;
            let mut file = payload.staged()?;
            if !valid(&file, block, &mut buffer)? {
                file.seek(SeekFrom::Start(offset)).map_err(disk)?;
                file.write_all(part).map_err(disk)?;
            }
            payload.flush_staged(&file)?;
            page.verified |= 1i64 << index;
        }
        root.flush_ancestry().map_err(disk)?;
        Ok::<_, HandlerError>(page)
    })
    .await
    .map_err(internal)??;
    record(service, &page).await?;
    Ok(EmptyPayload {})
}

async fn record(service: &SessionTransfers, page: &Page) -> Result<(), HandlerError> {
    let mut bytes = 0;
    for (index, block) in page.blocks().iter().enumerate() {
        if page.verified & (1i64 << index) != 0 {
            bytes += files::extent(block)?.map_or(0, |range| range.len as u64);
        }
    }
    // Damage can restore a missing range. Reclaim its reservation before acknowledging
    // the new gaps, and publish both counters together with the durable positions.
    let _reservation = if bytes < page.verified_bytes {
        Some(
            service
                .admission
                .reserve_transfer(page.verified_bytes - bytes)
                .await
                .map_err(internal)?,
        )
    } else {
        None
    };
    let delta = i64::try_from(bytes).map_err(internal)?
        - i64::try_from(page.verified_bytes).map_err(internal)?;
    service
        .writer
        .write(vec![
            page.receipt(bytes)?,
            statement(
                "UPDATE session_transfers SET verified=verified+?
             WHERE id=? AND incoming=1 AND phase IN ('sending','checking')",
                vec![delta.into(), page.key.transfer_id.to_string().into()],
            ),
        ])
        .await
        .map_err(internal)?;
    Ok(())
}
