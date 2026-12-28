//! Check the embedded outgoing mail server directory against its upstream release.

use std::error::Error;
use std::fs;

use sha3::{Digest, Sha3_256};

/// Crate-relative path to the mail server directory embedded for email digests.
const SERVICES: &str = "vendor/nodemailer/services.json";
/// Upstream release named when the directory fails verification.
const RELEASE: &str = "nodemailer 11.1.0";
/// Expected lowercase hexadecimal digest of the unmodified upstream file.
const SHA3_256: &str = "b2a74c33762ec01d04382e71ac090e3ad5cb19e655ce65b0441fa8c3049de0a3";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed={SERVICES}");
    let hash = base16ct::lower::encode_string(&Sha3_256::digest(fs::read(SERVICES)?));
    if hash != SHA3_256 {
        return Err(format!("{SERVICES} hashes to {hash}. {RELEASE} requires {SHA3_256}").into());
    }
    Ok(())
}
