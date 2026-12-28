//! The existing RPC lanes carry a small window of binary attachments. On any link
//! failure, the operation owner resolves the peer's status before trying again.

use std::ops::Range;

use futures::{StreamExt as _, stream};
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::wire::attachment::Bytes;

use super::inventory::{InventoryReader, Page};
use super::recovery::{positions, wire_range};
use super::{
    CancellationToken, HandlerError, Number, SessionTransferGaps, SessionTransferGapsResponse,
    SessionTransferId, SessionTransferInventory, SessionTransferSend, SessionTransferSendRequest,
    SessionTransfers, StoredTree, changed, check_cancel, files, internal, remote_error,
};
use crate::remote::relay::client::RemoteClient;

// At most 2 MiB in flight. The connection's own credit can further restrict each lane.
const WINDOW: usize = 4;

pub(in super::super) async fn send(
    service: &SessionTransfers,
    id: &SessionTransferId,
    root: &StoredTree,
    client: &RemoteClient,
    cancel: &CancellationToken,
) -> Result<(), HandlerError> {
    let mut reader = InventoryReader::open(service, *id).await?;
    let mut pages = 0;
    let mut verified = 0u64;
    while let Some(page) = reader.next(service).await? {
        check_cancel(cancel)?;
        // Preparation persisted the final page with the reservation, including on retry.
        if pages != 0 {
            service.authorize_send(id).await?;
            client
                .rpc
                .call_current::<SessionTransferInventory>(&page.inventory, cancel)
                .await
                .map_err(remote_error)?;
        }
        // Credit other pages until their own reconciliation proves a change.
        verified = verified
            .checked_add(page.verified_bytes)
            .ok_or_else(changed)?;
        pages += 1;
    }
    // Authenticate the complete inventory before opening any receiver file. Then
    // fill it from the beginning, avoiding a first write far beyond EOF.
    for number in 0..pages {
        check_cancel(cancel)?;
        let number = Number::new(number).ok_or_else(changed)?;
        let page = Page::load(service, *id, number, true)
            .await?
            .ok_or_else(changed)?;
        service.authorize_send(id).await?;
        let gaps = client
            .rpc
            .call_current::<SessionTransferGaps>(&page.key, cancel)
            .await
            .map_err(remote_error)?;
        let (mut present, batches) = repairs(&page, gaps)?;
        let other = verified
            .checked_sub(page.verified_bytes)
            .ok_or_else(changed)?;
        verified = other.checked_add(present).ok_or_else(changed)?;
        if present != page.verified_bytes {
            service
                .progress(id, verified, page.receipt(present)?)
                .await?;
        }
        let page = &page;
        let mut pending = stream::iter(batches)
            .map(|range| async move {
                check_cancel(cancel)?;
                let blocks = page.blocks()[range.clone()].to_vec();
                let root = root.clone();
                let stop = cancel.clone();
                let bytes =
                    tokio::task::spawn_blocking(move || files::read_batch(&root, &blocks, &stop))
                        .await
                        .map_err(internal)??;
                let count = bytes.len();
                let request = SessionTransferSendRequest {
                    page: page.key.clone(),
                    range: wire_range(range)?,
                    bytes: Bytes::new(bytes.into()).ok_or_else(changed)?,
                };
                service.authorize_send(id).await?;
                client
                    .rpc
                    .call_current_cancel_on_drop::<SessionTransferSend>(&request, cancel)
                    .await
                    .map_err(remote_error)?;
                Ok::<_, HandlerError>(count as u64)
            })
            .buffer_unordered(WINDOW);
        while let Some(sent) = pending.next().await {
            present += sent?;
            verified = other.checked_add(present).ok_or_else(changed)?;
            service
                .progress(id, verified, page.receipt(present)?)
                .await?;
        }
    }
    Ok(())
}

// Adapted from iroh-blobs LocalInfo::local_bytes, is_complete and fetch_sink.
// Only a disjoint difference can contribute new bytes to the page's progress.
fn repairs(
    page: &Page,
    gaps: SessionTransferGapsResponse,
) -> Result<(u64, Vec<Range<usize>>), HandlerError> {
    let mut lengths = Vec::with_capacity(page.blocks().len());
    let mut present = 0;
    for block in page.blocks() {
        let length = files::extent(block)?.map_or(0, |range| range.len);
        lengths.push(length);
        present += length as u64;
    }
    let mut batches = Vec::new();
    let mut through = 0;
    for gap in gaps.missing.into_vec() {
        let range = positions(gap, lengths.len())?;
        if range.start < through {
            return Err(changed());
        }
        through = range.end;
        let mut start = range.start;
        let mut size = 0;
        for index in range {
            let len = lengths[index];
            if len == 0 {
                return Err(changed());
            }
            if size + len > ARTIFACT_CHUNK_MAX_BYTES {
                batches.push(start..index);
                start = index;
                size = 0;
            }
            size += len;
            present -= len as u64;
        }
        batches.push(start..through);
    }
    Ok((present, batches))
}
