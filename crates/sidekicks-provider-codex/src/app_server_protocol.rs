//! Codex's app-server protocol as this crate's build generates it from one Codex release's schema
//! bundle: the types the driver sends, with every type they reach, a constant for each method and
//! thread item type the protocol names, and the lists of its notification and server request
//! methods. What the driver receives is read by hand-written readers instead, which ignore what a
//! newer release adds.
#![expect(
    unreachable_pub,
    reason = "the generator writes `pub` items, which this private module keeps inside the crate"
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
// The module sits at the crate root, so clippy checks its crate-visible items in every build but a
// test build, where it checks no docs.
#![cfg_attr(
    not(test),
    expect(
        clippy::missing_docs_in_private_items,
        reason = "the file is generated from Codex's protocol schema and carries no docs"
    )
)]

include!(concat!(env!("OUT_DIR"), "/codex_app_server_protocol.rs"));
