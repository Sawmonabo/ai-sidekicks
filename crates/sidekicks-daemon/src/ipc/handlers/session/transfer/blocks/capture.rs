//! Hash only the already frozen files. A bounded channel keeps SQLite backpressure
//! on the scanner without holding a writer transaction during disk reads.

use std::io;
use std::path::PathBuf;

use sidekicks_artifact::admission::transfer_inventory_space;
use sidekicks_artifact::payload_store::VerifiedChunks;
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use tokio::sync::mpsc;

use super::files::Payload;
use super::inventory::Page;
use super::{
    Block, CancellationToken, HandlerError, Inventory, Number, SessionTransferId, SessionTransfers,
    Sha256Hex, StoredTree, TRANSFER_PAGE_SIZE, changed, check_cancel, disk, files, internal,
    storage,
};

pub(in super::super) async fn capture(
    service: &SessionTransfers,
    id: &SessionTransferId,
    root: &StoredTree,
    files: Vec<PathBuf>,
    cancel: &CancellationToken,
) -> Result<(u64, Sha256Hex), HandlerError> {
    check_cancel(cancel)?;
    let (sender, mut pages) = mpsc::channel(1);
    let root = root.clone();
    let stop = cancel.clone();
    let scanner = tokio::task::spawn_blocking(move || scan(&root, files, &stop, sender));
    let result = async {
        let mut bytes = Number::ZERO;
        let mut number = Number::ZERO;
        let mut previous = None;
        while let Some(blocks) = pages.recv().await {
            check_cancel(cancel)?;
            let preceding_bytes = bytes;
            for block in &blocks {
                let length = files::extent(block)?.map_or(0, |range| range.len as u64);
                bytes = Number::new(bytes.get() + length).ok_or_else(changed)?;
            }
            let page = Page::new(Inventory {
                transfer_id: *id,
                number,
                preceding_bytes,
                previous,
                blocks: BoundedVec::new(blocks).ok_or_else(changed)?,
            })?;
            let _reservation = service
                .admission
                .reserve_transfer(transfer_inventory_space(1))
                .await
                .map_err(internal)?;
            service
                .writer
                .write(vec![page.insert()?])
                .await
                .map_err(internal)?;
            previous = Some(page.key.digest);
            number = Number::new(number.get() + 1).ok_or_else(changed)?;
        }
        Ok::<_, HandlerError>((bytes.get(), previous))
    }
    .await;
    drop(pages);
    let scanned = scanner.await.map_err(internal)?;
    let (bytes, last) = result?;
    scanned?;
    check_cancel(cancel)?;
    Ok((bytes, last.ok_or_else(changed)?))
}

fn scan(
    root: &StoredTree,
    files: Vec<PathBuf>,
    cancel: &CancellationToken,
    sender: mpsc::Sender<Vec<Block>>,
) -> Result<(), HandlerError> {
    if files.len() > super::MAX_LEAVES {
        return Err(changed());
    }
    let mut names = Vec::with_capacity(files.len());
    for file in files {
        check_cancel(cancel)?;
        let relative = file.strip_prefix(root.path()).map_err(internal)?;
        if !storage::allowed(relative) {
            return Err(changed());
        }
        let portable = relative
            .iter()
            .map(|part| part.to_str().ok_or_else(changed))
            .collect::<Result<Vec<_>, _>>()?
            .join("/");
        names.push(FreeFormText::new(portable).map_err(internal)?);
    }
    names.sort_unstable();
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(changed());
    }
    let mut blocks = Vec::with_capacity(TRANSFER_PAGE_SIZE);
    let mut remaining = super::MAX_LEAVES as u64;
    for payload in names {
        check_cancel(cancel)?;
        let selected = Payload::select(root, payload.as_str(), false)?;
        let (file, facts) = selected.read()?;
        let leaves = facts.size.div_ceil(ARTIFACT_CHUNK_MAX_BYTES as u64).max(1);
        remaining = remaining.checked_sub(leaves).ok_or_else(changed)?;
        let size = Number::new(facts.size).ok_or_else(changed)?;
        let mut index = Number::ZERO;
        let mut emit = |hash| {
            if blocks.len() == TRANSFER_PAGE_SIZE {
                publish(&sender, &mut blocks)?;
            }
            blocks.push(Block {
                payload: payload.clone(),
                size,
                index,
                digest: hex(hash),
                whole: None,
            });
            index = Number::new(index.get() + 1).ok_or(io::ErrorKind::InvalidData)?;
            Ok(())
        };
        let (_, whole) =
            VerifiedChunks::capture(file, facts.size, || cancel.is_cancelled(), &mut emit)
                .map_err(disk)?;
        if facts.size == 0 {
            emit(whole).map_err(disk)?;
        }
        blocks.last_mut().ok_or_else(changed)?.whole = Some(hex(whole));
        selected.flush_selection(facts)?;
    }
    if !blocks.is_empty() {
        publish(&sender, &mut blocks).map_err(disk)?;
    }
    root.flush_ancestry().map_err(disk)
}

fn publish(sender: &mpsc::Sender<Vec<Block>>, blocks: &mut Vec<Block>) -> io::Result<()> {
    sender
        .blocking_send(std::mem::take(blocks))
        .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))
}

fn hex(digest: [u8; 32]) -> Sha256Hex {
    Sha256Hex::new(base16ct::lower::encode_string(&digest)).expect("a SHA-256 is 64 hex digits")
}
