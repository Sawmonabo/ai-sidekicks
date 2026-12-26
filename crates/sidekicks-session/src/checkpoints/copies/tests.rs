use std::ffi::OsString;
use std::fs;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{is_superuser, make_unreadable};
use sidekicks_store::data_folder::removal::RemovalRoot;

use super::{CopyStore, FileCopyError};

// Kills an error mapped to `Gone`.
#[test]
fn an_unreadable_file_is_an_error_never_an_absence() {
    if is_superuser() {
        return;
    }
    let owner = tempfile::tempdir().expect("an owner folder");
    let source = owner.path().join("source");
    fs::write(&source, b"abc").expect("the source is written");
    let _unreadable = make_unreadable(&source).expect("the source is made unreadable");
    let session = SessionId::try_from(mint_uuid_v7()).expect("a session id");
    let root = RemovalRoot::open(owner.path()).expect("the data folder is held");
    let store = CopyStore::open(root, session).expect("the copies folder opens");

    let failure = store
        .keep_relative(owner.path(), std::path::Path::new("source"), || Ok(()))
        .expect_err("an unreadable file is no absence");
    assert!(matches!(failure, FileCopyError::Io(_)), "{failure:?}");
    assert!(copy_names(&store).is_empty(), "nothing is copied");
}

// The names in the store's copies folder, in order.
fn copy_names(store: &CopyStore) -> Vec<OsString> {
    let mut names: Vec<OsString> = fs::read_dir(&store.folder)
        .expect("the copies folder lists")
        .map(|entry| entry.expect("an entry reads").file_name())
        .collect();
    names.sort();
    names
}
