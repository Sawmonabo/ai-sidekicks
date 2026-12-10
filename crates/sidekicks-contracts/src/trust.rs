//! The account's trust as every machine checks it, the control plane included: a statement's
//! canonical bytes and hash, and the checks that decide whether a signed statement and the key
//! that signed it are trusted.

pub mod canonical;
pub mod chain;
pub mod passkey;
pub mod signature;
