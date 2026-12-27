//! One session's matching log rows with every match counted, and the matched stretches of one
//! text, both by the index's own tokens so a row's count is the number of stretches marked in it.

use std::ops::Range;

use tantivy::TERMINATED;
use tantivy::schema::IndexRecordOption;

use crate::index::cursor::token::term_cursor;
use crate::index::cursor::{CursorPurpose, GatedCursors, PhraseCursor, RowMatch};
use crate::index::long_row::matches::long_row_match_counts;
use crate::index::phrase::{Phrase, query_phrases};
use crate::index::schema::{Owner, is_transcript_row, owner_term};
use crate::index::tokenizer::{EDGE_PLACES, TextToken, tokenize, tokenize_with_places};
use crate::index::version::IndexVersion;
use crate::index::{MatchRange, SearchQuery, SessionFind};

/// The session's live `event` rows matching every phrase, highest key first, each once with the number
/// of tokens `mark_matches` marks in it, a row longer than a page counted over its whole text.
/// Fails when Tantivy fails a read.
pub(crate) fn find_in_session(
    version: &IndexVersion,
    session_key: u64,
    query: &SearchQuery,
) -> tantivy::Result<SessionFind> {
    let phrases = query_phrases(query);
    let mut found: Vec<(u64, u32)> = Vec::new();
    if !phrases.is_empty() {
        // A row's count is its phrases' summed counts unless one token could be marked by two
        // phrases or a phrase spans tokens; then the marked positions are read and counted once.
        let purpose = if counts_need_positions(&phrases) {
            CursorPurpose::Mark
        } else {
            CursorPurpose::Score
        };
        let owner = owner_term(&version.fields, Owner::Session(session_key));
        for (ordinal, segment) in version.searcher.segment_readers().iter().enumerate() {
            let Some(mut rows) = term_cursor(segment, &owner, IndexRecordOption::Basic)? else {
                continue;
            };
            let asked = rows.cost();
            let mut gated = GatedCursors::new(segment, &version.fields, &phrases, purpose, asked)?;
            let columns = &version.segments[ordinal].columns;
            let alive = segment.alive_bitset();
            let mut marked = Vec::new();
            let mut doc = rows.doc();
            while doc != TERMINATED {
                // The phrases before the columns: most of a session's rows miss a typed word.
                match gated.at(doc)? {
                    RowMatch::Matches(cursors) => {
                        if alive.is_none_or(|alive| alive.is_alive(doc))
                            && is_transcript_row(columns.kind.get_val(doc))
                            && columns.piece.get_val(doc) == 0
                        {
                            let count = row_match_count(cursors, purpose, &mut marked);
                            found.push((columns.key.get_val(doc), count));
                        }
                    }
                    RowMatch::Misses => {}
                    RowMatch::NoRowMatches => break,
                }
                doc = rows.advance();
            }
        }
        found.extend(long_row_match_counts(version, &phrases, session_key)?);
    }
    found.sort_unstable_by_key(|(key, _)| std::cmp::Reverse(*key));
    let (row_keys, match_counts) = found.into_iter().unzip();
    Ok(SessionFind {
        row_keys,
        match_counts,
    })
}

/// Where the query's phrases match in `text`, in order: each token a phrase occurrence covers, in
/// UTF-16 code units, once however many phrases cover it.
pub fn mark_matches(text: &str, query: &SearchQuery) -> Vec<MatchRange> {
    let tokens = tokenize(text);
    let mut marked = vec![false; tokens.len()];
    for phrase in query_phrases(query) {
        for occurrence in occurrences(&tokens, &phrase) {
            marked[occurrence].fill(true);
        }
    }
    tokens
        .iter()
        .zip(marked)
        .filter(|(_, is_marked)| *is_marked)
        .map(|(token, _)| MatchRange {
            start: token.start,
            end: token.end,
        })
        .collect()
}

/// Checks every phrase against one row, retaining only the token places a page edge can span.
pub struct RowMatcher {
    missing: Vec<Phrase>,
    tail: Vec<TextToken>,
    tail_places: u32,
}

impl RowMatcher {
    /// Starts a row, or returns `None` if the query contains no searchable tokens.
    pub fn new(query: &SearchQuery) -> Option<Self> {
        let missing = query_phrases(query);
        (!missing.is_empty()).then_some(Self {
            missing,
            tail: Vec::new(),
            tail_places: 0,
        })
    }

    /// Takes the next page at a token boundary. Returns true once every phrase has matched.
    pub fn add_page(&mut self, text: &str) -> bool {
        let (tokens, places) = tokenize_with_places(text);
        let start = self.tail_places;
        self.tail.extend(tokens.into_iter().map(|mut token| {
            token.position += start;
            token
        }));
        self.missing
            .retain(|phrase| occurrences(&self.tail, phrase).next().is_none());
        if self.missing.is_empty() {
            return true;
        }
        // Dropped tokens still occupy places, including at either side of an edge.
        let end = start + places;
        let first = end.saturating_sub(EDGE_PLACES);
        self.tail.retain_mut(|token| {
            if token.position < first {
                return false;
            }
            token.position -= first;
            true
        });
        self.tail_places = end - first;
        false
    }
}

fn occurrences(tokens: &[TextToken], phrase: &Phrase) -> impl Iterator<Item = Range<usize>> {
    let width = phrase.parts.len();
    tokens
        .windows(width)
        .enumerate()
        .filter_map(move |(start, window)| {
            let occurs = window.iter().enumerate().all(|(offset, token)| {
                let position =
                    u32::try_from(offset).expect("a phrase has far fewer parts than 2^32");
                token.position == window[0].position + position
                    && phrase.part_matches(offset, &token.folded)
            });
            occurs.then_some(start..start + width)
        })
}

fn counts_need_positions(phrases: &[Phrase]) -> bool {
    phrases.iter().any(|phrase| phrase.parts.len() > 1)
        || phrases.iter().enumerate().any(|(index, phrase)| {
            phrases[index + 1..]
                .iter()
                .any(|other| phrase.can_share_a_token_with(other))
        })
}

fn row_match_count(
    cursors: &mut [PhraseCursor],
    purpose: CursorPurpose,
    marked: &mut Vec<u32>,
) -> u32 {
    if purpose == CursorPurpose::Score {
        return cursors.iter_mut().map(PhraseCursor::frequency).sum();
    }
    let mut every_marked: Vec<u32> = Vec::new();
    for cursor in cursors {
        cursor.marked_positions(marked);
        every_marked.extend_from_slice(marked);
    }
    every_marked.sort_unstable();
    every_marked.dedup();
    u32::try_from(every_marked.len()).expect("a row holds far fewer than 2^32 tokens")
}
