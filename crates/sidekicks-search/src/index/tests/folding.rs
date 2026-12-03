//! Case and diacritics fold away in the index and in the marks, while a mark that spells a sound
//! stays, and a typed word that splits into several tokens matches only where they sit next to
//! each other in order.

use crate::index::find::mark_matches;

use super::support::{FIRST_RANKED_SESSIONS, ScratchFolder, batch, event, open_index, query};

fn marks(text: &str, words: &[&str], last_word_is_prefix: bool) -> Vec<(u32, u32)> {
    mark_matches(text, &query(words, last_word_is_prefix))
        .into_iter()
        .map(|range| (range.start, range.end))
        .collect()
}

#[test]
fn folded_words_match_and_split_words_need_adjacent_tokens() {
    let folder = ScratchFolder::new("folding");
    let index = open_index(folder.path());
    let rows = vec![
        event(4, 1, "Ångström units"),
        event(12, 3, "Die Straße"),
        event(16, 4, "foo-bar baz"),
        event(20, 5, "foo baz bar"),
        event(24, 6, "bar foo"),
        event(28, 7, "A\u{30A}ngstro\u{308}m, decomposed"),
        event(32, 8, "काम पूरा"),
        event(36, 9, "x \u{16EA0}"),
    ];
    index.apply(&batch(1, rows)).expect("the batch applies");
    let sessions = |words: &[&str], last_word_is_prefix: bool| -> Vec<u64> {
        let query = query(words, last_word_is_prefix);
        let mut search = index
            .open_search(Vec::new(), FIRST_RANKED_SESSIONS, Some(&query))
            .expect("opens");
        search.sessions_at(0, 10).expect("ranks")
    };

    assert_eq!(sessions(&["angstrom"], false), vec![1, 7]);
    assert_eq!(sessions(&["ÅNGSTRÖM"], false), vec![1, 7]);
    assert_eq!(sessions(&["strasse"], false), vec![3]);
    assert_eq!(sessions(&["foo-bar"], false), vec![4]);
    assert_eq!(sessions(&["foo.b"], true), vec![4, 5]);
    // A Devanagari vowel sign is part of its word, not a diacritic.
    assert_eq!(sessions(&["काम"], false), vec![8]);
    assert_eq!(sessions(&["कम"], false), Vec::<u64>::new());
    // Beria Erfe's case pair entered Unicode in version 17 and spans two UTF-16 units.
    assert_eq!(sessions(&["\u{16EBB}"], false), vec![9]);
    let found = index
        .find_in_session(9, &query(&["\u{16EBB}"], false))
        .expect("finds the folded word");
    assert_eq!(found.row_keys, [36]);
    assert_eq!(found.match_counts, [1]);
    assert_eq!(marks("x \u{16EA0}", &["\u{16EBB}"], false), vec![(2, 4)]);

    assert_eq!(marks("Ångström units", &["angstrom"], false), vec![(0, 8)]);
    assert_eq!(
        marks("A\u{30A}ngstro\u{308}m units", &["ÅNGSTRÖM"], false),
        vec![(0, 10)]
    );
    assert_eq!(
        marks("x Straße 😀 straße", &["strasse"], false),
        vec![(2, 8), (12, 18)]
    );
    assert_eq!(
        marks("foo-bar baz foo bar", &["foo-bar"], false),
        vec![(0, 3), (4, 7), (12, 15), (16, 19)],
    );
    assert_eq!(marks("foo baz bar", &["foo-bar"], false), vec![]);
}
