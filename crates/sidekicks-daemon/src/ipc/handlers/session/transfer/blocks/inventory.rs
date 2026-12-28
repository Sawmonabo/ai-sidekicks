//! A digest chain and adjacent positions prove the same complete selection on both ends.

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::stored_column::{safe_int_column, text_column};

use super::{
    Block, CancellationToken, EmptyPayload, HandlerError, Inventory, Number, SessionTransferId,
    SessionTransferPage, SessionTransfers, Sha256Hex, StoredTree, TRANSFER_PAGE_SIZE, changed,
    check_cancel, digest, files, internal, recovery, statement,
};

pub(super) struct Page {
    pub(super) inventory: Inventory,
    pub(super) key: SessionTransferPage,
    pub(super) verified: i64,
    pub(super) verified_bytes: u64,
}

impl Page {
    pub(super) fn new(inventory: Inventory) -> Result<Self, HandlerError> {
        let end = inventory
            .number
            .get()
            .checked_mul(TRANSFER_PAGE_SIZE as u64)
            .and_then(|start| start.checked_add(inventory.blocks.as_slice().len() as u64));
        if end.is_none_or(|end| end > super::MAX_LEAVES as u64) {
            return Err(changed());
        }
        let key = SessionTransferPage {
            transfer_id: inventory.transfer_id,
            number: inventory.number,
            digest: digest(&inventory)?,
        };
        Ok(Self {
            inventory,
            key,
            verified: 0,
            verified_bytes: 0,
        })
    }

    pub(super) fn insert(&self) -> Result<WriteStatement, HandlerError> {
        let encoded = serde_json::to_string(&self.inventory).map_err(internal)?;
        Ok(statement(
            "INSERT INTO session_transfer_blocks(transfer_id,number,digest,inventory)
             VALUES(?,?,?,?)",
            vec![
                self.key.transfer_id.to_string().into(),
                i64::from(self.key.number).into(),
                self.key.digest.as_str().to_owned().into(),
                encoded.into(),
            ],
        ))
    }

    pub(super) fn receipt(&self, bytes: u64) -> Result<WriteStatement, HandlerError> {
        let bytes = Number::new(bytes).ok_or_else(changed)?;
        Ok(statement(
            "UPDATE session_transfer_blocks SET verified=?,verified_bytes=?
             WHERE transfer_id=? AND number=? AND digest=?",
            vec![
                self.verified.into(),
                i64::from(bytes).into(),
                self.key.transfer_id.to_string().into(),
                i64::from(self.key.number).into(),
                self.key.digest.as_str().to_owned().into(),
            ],
        ))
    }

    pub(super) async fn load(
        service: &SessionTransfers,
        id: SessionTransferId,
        number: Number,
        require_complete: bool,
    ) -> Result<Option<Self>, HandlerError> {
        let row = service
            .read(move |db| {
                Ok(db
                    .query_row(
                        "SELECT inventory,digest,verified,verified_bytes
                         FROM session_transfer_blocks
                         WHERE transfer_id=?1 AND number=?2 AND
                         (NOT ?3 OR EXISTS(SELECT 1 FROM session_transfer_blocks
                                            WHERE transfer_id=?1 AND number=0))",
                        (id.to_string(), i64::from(number), require_complete),
                        |row| {
                            Ok((
                                text_column(row, 0, |s| serde_json::from_str::<Inventory>(&s))?,
                                row.get::<_, String>(1)?,
                                row.get::<_, i64>(2)?,
                                safe_int_column::<0>(row, 3)?.get(),
                            ))
                        },
                    )
                    .optional()?)
            })
            .await?;
        let Some((inventory, expected, verified, bytes)) = row else {
            return Ok(None);
        };
        let mut page = Self::new(inventory)?;
        if page.key.transfer_id != id
            || page.key.number != number
            || page.key.digest.as_str() != expected
        {
            return Err(changed());
        }
        page.verified = verified;
        page.verified_bytes = bytes;
        Ok(Some(page))
    }

    pub(super) async fn selected(
        service: &SessionTransfers,
        key: &SessionTransferPage,
    ) -> Result<Self, HandlerError> {
        // Page zero is admitted last. Until then even a valid suffix cannot reserve
        // a sparse file or touch a payload.
        Self::load(service, key.transfer_id, key.number, true)
            .await?
            .filter(|page| page.key.digest == key.digest)
            .ok_or_else(changed)
    }

    pub(super) fn blocks(&self) -> &[Block] {
        self.inventory.blocks.as_slice()
    }

    fn validate(&self, next: &Expected) -> Result<(), HandlerError> {
        let inventory = &self.inventory;
        let preceding = inventory.number.get() * TRANSFER_PAGE_SIZE as u64;
        if self.key.digest != next.digest
            || (preceding == 0) != inventory.previous.is_none()
            || inventory.preceding_bytes.get() > preceding * ARTIFACT_CHUNK_MAX_BYTES as u64
            || self.blocks()[0].index.get() > preceding
            || (next.first.is_some() && self.blocks().len() != TRANSFER_PAGE_SIZE)
        {
            return Err(changed());
        }
        let mut bytes = inventory.preceding_bytes.get();
        for (position, block) in self.blocks().iter().enumerate() {
            files::relative(block.payload.as_str())?;
            let range = files::extent(block)?;
            if range.as_ref().is_some_and(|range| range.offset > bytes) {
                return Err(changed());
            }
            let length = range.as_ref().map_or(0, |range| range.len as u64);
            bytes = bytes.checked_add(length).ok_or_else(changed)?;
            let last = range
                .as_ref()
                .is_none_or(|range| range.offset + length == block.size.get());
            if last != block.whole.is_some() {
                return Err(changed());
            }
            let following = self.blocks().get(position + 1).or(next.first.as_ref());
            let ordered = if last {
                following.is_none_or(|after| {
                    after.index == Number::ZERO && after.payload > block.payload
                })
            } else {
                following.is_some_and(|after| {
                    after.payload == block.payload
                        && after.size == block.size
                        && after.index.get() == block.index.get() + 1
                })
            };
            if !ordered {
                return Err(changed());
            }
        }
        if bytes != next.bytes {
            return Err(changed());
        }
        Ok(())
    }

    fn previous(&self) -> Option<Expected> {
        Some(Expected {
            digest: self.inventory.previous.clone()?,
            bytes: self.inventory.preceding_bytes.get(),
            first: Some(self.blocks()[0].clone()),
        })
    }
}

struct Expected {
    digest: Sha256Hex,
    bytes: u64,
    first: Option<Block>,
}

async fn reservation(
    service: &SessionTransfers,
    id: SessionTransferId,
) -> Result<Expected, HandlerError> {
    let (hash, bytes) = service
        .read(move |db| {
            Ok(db.query_row(
                "SELECT inventory_digest,total FROM session_transfers WHERE id=?",
                [id.to_string()],
                |row| Ok((row.get::<_, String>(0)?, safe_int_column::<0>(row, 1)?)),
            )?)
        })
        .await?;
    Ok(Expected {
        digest: Sha256Hex::new(hash).ok_or_else(changed)?,
        bytes: bytes.get(),
        first: None,
    })
}

/// Checked together before allocating space. Save the exact page alongside the operation.
pub(in super::super) struct Reservation {
    pub(in super::super) digest: Sha256Hex,
    pub(in super::super) pages: u64,
    pub(in super::super) insert: WriteStatement,
}

pub(in super::super) fn reserve(
    id: SessionTransferId,
    inventory: Inventory,
    total: Number,
) -> Result<Reservation, HandlerError> {
    if inventory.transfer_id != id {
        return Err(changed());
    }
    let page = Page::new(inventory)?;
    let expected = Expected {
        digest: page.key.digest.clone(),
        bytes: total.get(),
        first: None,
    };
    page.validate(&expected)?;
    Ok(Reservation {
        digest: expected.digest,
        pages: page.key.number.get() + 1,
        insert: page.insert()?,
    })
}

pub(in super::super) async fn final_page(
    service: &SessionTransfers,
    id: SessionTransferId,
) -> Result<Inventory, HandlerError> {
    let mut reader = InventoryReader::open(service, id).await?;
    Ok(reader.next(service).await?.ok_or_else(changed)?.inventory)
}

pub(super) async fn admit(
    service: &SessionTransfers,
    _root: StoredTree,
    inventory: Inventory,
    cancel: CancellationToken,
) -> Result<EmptyPayload, HandlerError> {
    check_cancel(&cancel)?;
    let id = inventory.transfer_id;
    let page = Page::new(inventory)?;
    if let Some(existing) = Page::load(service, id, page.key.number, false).await? {
        if existing.key.digest != page.key.digest {
            return Err(changed());
        }
        return Ok(EmptyPayload {});
    }
    let number = Number::new(page.key.number.get() + 1).ok_or_else(changed)?;
    // Preparation already committed the final page. A missing successor can never
    // extend the admitted inventory or spend another operation's reservation.
    let expected = Page::load(service, id, number, false)
        .await?
        .and_then(|next| next.previous())
        .ok_or_else(changed)?;
    page.validate(&expected)?;
    check_cancel(&cancel)?;
    service
        .writer
        .write(vec![page.insert()?])
        .await
        .map_err(internal)?;
    Ok(EmptyPayload {})
}

/// One page held at a time, starting from the digest in the accepted reservation.
pub(super) struct InventoryReader {
    id: SessionTransferId,
    number: Number,
    expected: Option<Expected>,
}

impl InventoryReader {
    pub(super) async fn open(
        service: &SessionTransfers,
        id: SessionTransferId,
    ) -> Result<Self, HandlerError> {
        let number = service
            .read(move |db| {
                Ok(db
                    .query_row(
                        "SELECT number FROM session_transfer_blocks WHERE transfer_id=?
                         ORDER BY number DESC LIMIT 1",
                        [id.to_string()],
                        |row| safe_int_column(row, 0),
                    )
                    .optional()?)
            })
            .await?
            .ok_or_else(changed)?;
        Ok(Self {
            id,
            number,
            expected: Some(reservation(service, id).await?),
        })
    }

    pub(super) async fn next(
        &mut self,
        service: &SessionTransfers,
    ) -> Result<Option<Page>, HandlerError> {
        let Some(expected) = self.expected.take() else {
            return Ok(None);
        };
        let page = Page::load(service, self.id, self.number, true)
            .await?
            .ok_or_else(changed)?;
        page.validate(&expected)?;
        self.expected = page.previous();
        self.number = Number::new(self.number.get().saturating_sub(1)).ok_or_else(changed)?;
        Ok(Some(page))
    }
}

pub(in super::super) async fn verify(
    service: &SessionTransfers,
    id: &SessionTransferId,
    root: &StoredTree,
    cancel: &CancellationToken,
) -> Result<(), HandlerError> {
    check_cancel(cancel)?;
    let mut reader = InventoryReader::open(service, *id).await?;
    while let Some(page) = reader.next(service).await? {
        check_cancel(&service.stop)?;
        check_cancel(cancel)?;
        if page.verified != ((1u64 << page.blocks().len()) - 1).cast_signed() {
            // A lost receipt must not discard an intact write. A real gap returns
            // the operation to delivery without retiring the rest of the capture.
            let gaps =
                recovery::gaps(service, root.clone(), page.key.clone(), cancel.clone()).await?;
            if !gaps.missing.as_slice().is_empty() {
                return Err(internal(std::io::Error::from(
                    std::io::ErrorKind::UnexpectedEof,
                )));
            }
        }
        let root = root.clone();
        let stop = cancel.clone();
        tokio::task::spawn_blocking(move || files::verify(&root, page.blocks(), &stop))
            .await
            .map_err(internal)??;
    }
    Ok(())
}

pub(in super::super) fn clear(id: &SessionTransferId) -> WriteStatement {
    let mut delete = statement(
        "DELETE FROM session_transfer_blocks WHERE transfer_id=?",
        vec![id.to_string().into()],
    );
    delete.expected_row_count = None;
    delete
}
