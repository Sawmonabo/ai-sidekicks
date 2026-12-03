//! An unreadable commit payload sends the daemon to rebuild the index.

use std::fs;

use crate::index::{SearchIndex, SearchIndexError};

use super::support::{ScratchFolder, TEST_OPTIONS, batch, event, open_index};

#[test]
fn an_unreadable_commit_payload_fails_the_open_as_unreadable() {
    let folder = ScratchFolder::new("unreadable-payload");
    {
        let index = open_index(folder.path());
        index
            .apply(&batch(1, vec![event(4, 1, "words")]))
            .expect("the row applies");
        index.close().expect("the index closes");
    }
    let meta_path = folder.path().join("meta.json");
    let mut meta: serde_json::Value =
        serde_json::from_slice(&fs::read(&meta_path).expect("meta.json reads")).expect("parses");
    meta["payload"] = serde_json::Value::from("not a payload");
    fs::write(&meta_path, meta.to_string()).expect("meta.json writes");
    let opened = SearchIndex::open(folder.path(), TEST_OPTIONS);
    assert!(
        matches!(opened, Err(SearchIndexError::Unreadable(_))),
        "the open fails as unreadable"
    );
}
