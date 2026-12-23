//! A row longer than a page is one document per page, one edge document per page boundary and a
//! terminal document under its one key: it is found once, counted and scored as the same text in
//! one document once its terminal document lands and not at all before, and its documents are
//! replaced together; a page never ends inside a word.

use crate::index::collector::{PreparedQuery, row_scores};
use crate::index::phrase::query_phrases;
use crate::index::{
    IndexBatch, IndexRow, IndexRowKind, LongRowDocument, LongRowDocuments, SearchIndex,
    SearchQuery, find_page_end, mark_matches,
};

use super::support::{
    FIRST_RANKED_SESSIONS, ScratchFolder, batch, event, live_counts, open_index, query,
};

const SESSION: u64 = 1;
const ROW_KEY: u64 = 4;

// A row is visible only after its last document commits, and a replacement removes all its pages.
#[test]
fn a_paged_row_searches_as_one_row_then_leaves_no_old_pages() {
    let pages = ["words before alpha ", "beta words after"];
    let queries = [
        query(&["alpha-beta", "beta", "words"], false),
        query(&["before", "after"], false),
    ];
    let mut documents = long_row(&pages);
    let terminal = documents
        .pop()
        .expect("a row's documents end with its terminal document");
    let paged_folder = ScratchFolder::new("paged");
    let paged = open_index(paged_folder.path());
    paged
        .apply(&IndexBatch {
            long_row_documents: documents,
            ..batch(1, other_rows())
        })
        .expect("the paged row's pages apply");
    let whole_folder = ScratchFolder::new("whole");
    let whole = open_index(whole_folder.path());
    whole
        .apply(&batch(1, other_rows()))
        .expect("the other rows apply");

    for words in &queries {
        assert_eq!(search(&paged, words), search(&whole, words));
        assert_eq!(
            live_counts(&paged.current_version(), words),
            live_counts(&whole.current_version(), words)
        );
        assert_eq!(scores(&paged, words), scores(&whole, words));
    }

    paged
        .apply(&IndexBatch {
            long_row_documents: vec![terminal],
            continued_key: Some(ROW_KEY),
            ..batch(2, Vec::new())
        })
        .expect("the paged row's terminal document applies");
    let text = pages.concat();
    whole
        .apply(&batch(2, vec![event(ROW_KEY, SESSION, &text)]))
        .expect("the whole row applies");

    for words in &queries {
        assert_eq!(search(&paged, words), (vec![SESSION], vec![vec![ROW_KEY]]));
        let found = paged
            .find_in_session(SESSION, words)
            .expect("the find reads");
        assert_eq!(found.row_keys, [ROW_KEY]);
        assert_eq!(
            found.match_counts,
            [u32::try_from(mark_matches(&text, words).len()).expect("a short text's marks")]
        );
        assert_eq!(
            live_counts(&paged.current_version(), words),
            live_counts(&whole.current_version(), words)
        );
        assert_eq!(scores(&paged, words), scores(&whole, words));
    }

    let shrunk = vec![event(ROW_KEY, SESSION, "delta words")];
    paged
        .apply(&batch(3, shrunk.clone()))
        .expect("the shrunk row applies");
    whole
        .apply(&batch(3, shrunk))
        .expect("the whole row shrinks");

    for word in ["alpha-beta", "alpha", "beta", "after", "words", "delta"] {
        let words = query(&[word], false);
        assert_eq!(search(&paged, &words), search(&whole, &words));
        assert_eq!(
            live_counts(&paged.current_version(), &words),
            live_counts(&whole.current_version(), &words)
        );
    }
    assert_eq!(
        paged
            .find_in_session(SESSION, &query(&["words"], false))
            .expect("the find reads")
            .match_counts,
        [1]
    );
}

// Killed by ending a page at the text's end whatever it ends inside, which cuts a word in two.
#[test]
fn a_page_ends_before_the_word_it_would_cut() {
    assert_eq!(find_page_end("one two thr"), "one two ".len());
    assert_eq!(find_page_end("one two "), "one two ".len());
    assert_eq!(find_page_end("unbroken"), "unbroken".len());
}

// Rows of other sessions holding the query's words, so N, each phrase's n and the average length
// are ones a miscount would change.
fn other_rows() -> Vec<IndexRow> {
    vec![
        event(8, 2, "words before deploy"),
        event(12, 2, "alpha and beta apart"),
        event(16, 3, "rollback words words"),
        event(20, 3, "beta words"),
    ]
}

// The row at `ROW_KEY` as its documents, its pages in order.
fn long_row(pages: &[&str]) -> Vec<LongRowDocument> {
    let mut long_row = LongRowDocuments::new(ROW_KEY, IndexRowKind::Event, SESSION, false);
    let mut documents = Vec::new();
    for page in pages {
        long_row.add_page(page, &mut |document| documents.push(document));
    }
    long_row.finish(&mut |document| documents.push(document));
    documents
}

// The sessions `words` ranks and each one's hit rows, through a held search as the daemon reads it.
fn search(index: &SearchIndex, words: &SearchQuery) -> (Vec<u64>, Vec<Vec<u64>>) {
    let mut search = index
        .open_search(Vec::new(), FIRST_RANKED_SESSIONS, Some(words))
        .expect("the search opens");
    let sessions = search.sessions_at(0, 10).expect("the sessions rank");
    let hits = search.hits_of(&sessions).expect("the hits read");
    (sessions, hits)
}

// Every matching row's score by key, as the collector scores it; none when a word matches no row.
fn scores(index: &SearchIndex, words: &SearchQuery) -> Vec<(u64, u64)> {
    let version = index.current_version();
    let Some(prepared) =
        PreparedQuery::prepare(&version, query_phrases(words)).expect("the query prepares")
    else {
        return Vec::new();
    };
    let mut scores: Vec<(u64, u64)> = row_scores(&version, &prepared)
        .expect("the rows score")
        .into_iter()
        .map(|(key, score)| (key, score.to_bits()))
        .collect();
    scores.sort_unstable();
    scores
}
