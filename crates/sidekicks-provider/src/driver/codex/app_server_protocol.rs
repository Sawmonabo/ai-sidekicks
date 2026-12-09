//! Codex's app-server protocol as this crate's build generates it from one Codex release's schema
//! bundle: the types the provider crate sends, with every type they reach, a constant for each
//! method and thread item type the protocol names, and the lists of its notification and server
//! request methods. What the provider crate receives is read by hand-written readers instead,
//! which ignore what a newer release adds.
#![expect(
    unreachable_pub,
    reason = "the generator writes `pub` items, which this private module keeps inside the driver"
)]
#![expect(
    dead_code,
    reason = "the generator writes every type a sent type reaches and a constant for every method \
              and item type, and the driver uses only some"
)]
#![expect(
    clippy::doc_markdown,
    clippy::enum_variant_names,
    reason = "the generator copies the schema's descriptions and names as Codex writes them"
)]
// Clippy reports these missing docs only when the test-support feature is on, and checks no docs
// in a test build.
#![cfg_attr(
    all(not(test), feature = "test-support"),
    expect(
        clippy::missing_docs_in_private_items,
        reason = "the file is generated from Codex's protocol schema and carries no docs"
    )
)]

include!(concat!(env!("OUT_DIR"), "/codex_app_server_protocol.rs"));
