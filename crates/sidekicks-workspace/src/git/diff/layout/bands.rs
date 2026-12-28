//! Pack adjacent whole hunks or a run of compatible blocks within one hunk.
//! One lookahead distinguishes a one-block hunk from a longer hunk. Pieces
//! keep their exact ordinals even when one line spans several block pages.

use sidekicks_contracts::git::local::pages::DiffBand;
use sidekicks_contracts::wire::integer::SafeInt;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{Block, Cursors, DIFF_BAND_BLOCKS, DiffError, LayoutIndex, WIDTH, positive};
use crate::git::diff::catalog::{BandCatalog, CatalogLink, CatalogWriter};
use crate::git::process::{GitRunner, GitSpool};

// A regular checkpoint or the first checkpoint of a single logical line.
struct Unit {
    start: usize,
    block: Block,
    count: usize,
}

impl Unit {
    fn extend_piece(&mut self, part: Block) -> Result<(), DiffError> {
        if part.hunk
            || self.block.column != Some(0)
            || part.file != self.block.file
            || part.start != self.block.start
            || part.count != self.block.count
        {
            return Err(DiffError::Incomplete);
        }
        self.count += 1;
        self.block.generated |= part.generated;
        self.block.unterminated = part.unterminated;
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
enum Kind {
    Whole,
    Removed,
    Added,
    Mixed,
}

struct Band {
    kind: Kind,
    first: Block,
    start: usize,
    hunk: usize,
    hunks: usize,
    gaps: usize,
    count: usize,
    end: Cursors,
    unified: usize,
    split: usize,
    generated: bool,
    unterminated: bool,
    pieces: Vec<SafeInt<1>>,
}

impl Band {
    fn accepts(&self, unit: &Unit, kind: &Kind) -> bool {
        let block = unit.block;
        // A type change may restart either cursor. Keep its two sections separate.
        self.first.file == block.file
            && self.count + unit.count <= DIFF_BAND_BLOCKS
            && self.kind == *kind
            && self.first.column.is_some() == block.column.is_some()
            && block.start.old >= self.end.old
            && block.start.new >= self.end.new
            && (!block.hunk || self.kind == Kind::Whole)
    }

    fn append(&mut self, unit: &Unit) {
        let block = unit.block;
        if block.hunk && self.count > 0 {
            self.hunks += 1;
            self.gaps += usize::from(block.start.new > self.end.new);
        }
        if block.column.is_some() {
            self.pieces.push(positive(unit.count));
        }
        self.count += unit.count;
        self.end = block.end();
        self.unified += block.lines;
        self.split += block.split;
        self.generated |= block.generated;
        self.unterminated = block.unterminated;
    }

    fn wire(self) -> DiffBand {
        DiffBand {
            file: SafeInt::from_usize(self.first.file),
            start: SafeInt::from_usize(self.start),
            count: positive(self.count),
            hunk: SafeInt::from_usize(self.hunk),
            hunks: positive(self.hunks),
            gaps: SafeInt::from_usize(self.gaps),
            old_start: positive(self.first.start.old),
            new_start: positive(self.first.start.new),
            old_end: positive(self.end.old),
            new_end: positive(self.end.new),
            unified: positive(self.unified),
            split: positive(self.split),
            pieces: self.pieces,
            generated: self.generated,
            unterminated: self.unterminated,
        }
    }
}

struct Groups {
    current: Option<Band>,
    output: CatalogWriter<DiffBand>,
    offsets: GitSpool,
    next_file: usize,
    files: usize,
}

impl Groups {
    async fn push(&mut self, unit: &Unit, last: bool) -> Result<(), DiffError> {
        let block = unit.block;
        let kind = if block.hunk && last && block.column.is_none() {
            Kind::Whole
        } else if block.count.new == 0 {
            Kind::Removed
        } else if block.count.old == 0 {
            Kind::Added
        } else {
            Kind::Mixed
        };
        if let Some(current) = &mut self.current
            && current.accepts(unit, &kind)
        {
            current.append(unit);
            return Ok(());
        }
        let hunk = self
            .current
            .as_ref()
            .filter(|band| band.first.file == block.file)
            .map_or(0, |band| {
                band.hunk + band.hunks - 1 + usize::from(block.hunk)
            });
        self.flush().await?;
        let mut next = Band {
            kind,
            first: block,
            start: unit.start,
            hunk,
            hunks: 1,
            gaps: 0,
            count: 0,
            end: block.start,
            unified: 0,
            split: 0,
            generated: false,
            unterminated: false,
            pieces: Vec::new(),
        };
        next.append(unit);
        self.current = Some(next);
        Ok(())
    }

    async fn through(&mut self, file: usize) -> Result<(), DiffError> {
        while self.next_file <= file {
            self.offsets.write_u64(self.output.count() as u64).await?;
            self.next_file += 1;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), DiffError> {
        if let Some(band) = self.current.take() {
            if band.first.file >= self.files || band.first.file + 1 < self.next_file {
                return Err(DiffError::Incomplete);
            }
            self.through(band.first.file).await?;
            self.output
                .push(&band.wire(), CatalogLink::Complete)
                .await?;
        }
        Ok(())
    }
}

impl LayoutIndex {
    /// Stream a compact directory of the sealed blocks into charged storage.
    /// Propagate scratch failures and reject inconsistent piece sequences.
    pub async fn bands(&self, git: &GitRunner, files: usize) -> Result<BandCatalog, DiffError> {
        let mut groups = Groups {
            current: None,
            output: CatalogWriter::new(git).await?,
            offsets: GitSpool::selection(git).await?,
            next_file: 0,
            files,
        };
        let mut reader = self.disk.clone().reader();
        let mut bytes = [0; WIDTH];
        let mut pending: Option<Unit> = None;
        for start in 0..self.disk.len() / WIDTH {
            reader.read_exact(&mut bytes).await?;
            let block = Block::decode(&bytes)?;
            if block.column.is_some_and(|column| column > 0) {
                pending
                    .as_mut()
                    .ok_or(DiffError::Incomplete)?
                    .extend_piece(block)?;
            } else if let Some(previous) = pending.replace(Unit {
                start,
                block,
                count: 1,
            }) {
                let last = block.hunk || previous.block.file != block.file;
                groups.push(&previous, last).await?;
            }
        }
        if let Some(unit) = pending {
            groups.push(&unit, true).await?;
        }
        groups.flush().await?;
        groups.through(files).await?;
        Ok(BandCatalog::new(
            groups.output.finish().await?,
            groups.offsets.finish().await?,
        ))
    }
}
