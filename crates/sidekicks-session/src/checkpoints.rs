//! A session's checkpoints: what each of its turns captured and copied, enough to put a checkout
//! back to a point. Every byte sits in files under the owner's capture folder; these tables hold
//! only names, hashes and paths. The copies themselves sit in one folder, each named for its
//! content's hash, and a file over 10 MiB is shadowed by a clone compared at each capture, in the
//! session's own folder on the file's volume when that is another volume.

use sidekicks_contracts::run::queue::UserMessageSentPayload;
use sidekicks_contracts::wire::text::NonEmptyText;

use crate::auto_title::first_words_after_before;

pub mod after_images;
pub mod command_windows;
pub mod copies;
pub mod distribution;
pub mod edits;
pub(crate) mod fork;
pub mod put_back;
pub mod resends;
pub mod restore_cuts;
pub mod schema;
pub mod shadows;
pub mod store;
pub mod sweep;
pub mod volume_folders;

/// The name shared by the inspector and the saved result of a restore.
pub fn snapshot_name(prompt: &UserMessageSentPayload) -> NonEmptyText {
    NonEmptyText::new(format!(
        "Before {}",
        first_words_after_before(prompt.message.as_str(), &prompt.first_words)
    ))
    .expect("a name that starts with `Before` is never empty")
}
