//! The release of the Agent SDK a Claude Code version pairs with, chosen from the registry's record
//! of the SDK's releases, with the SHA-512 its tarball is checked by.

use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reqwest::Url;
use semver::Version;
use serde::Deserialize;
use serde_json::value::RawValue;

use super::AgentSdkFetchError;

// The integrity member this check reads.
const SHA512_MEMBER_PREFIX: &str = "sha512-";

/// The release a Claude Code version pairs with: its tarball and the digest it must have.
pub(super) struct AgentSdkRelease {
    /// The tarball's address, at the record's origin.
    pub(super) tarball_url: Url,
    /// The tarball's SHA-512.
    pub(super) digest: [u8; 64],
}

// The record's releases, each kept only for its Claude Code and its `dist`, which is parsed only
// for the chosen release, so one malformed release does not fail the record.
#[derive(Deserialize)]
struct PackageRecord {
    versions: HashMap<String, ReleaseRecord>,
}

#[derive(Deserialize)]
struct ReleaseRecord {
    #[serde(rename = "claudeCodeVersion")]
    claude_code_version: Option<serde_json::Value>,
    dist: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct ReleaseDist {
    tarball: String,
    integrity: Option<String>,
}

/// The release whose `claudeCodeVersion` is `claude_code_version`, the highest SDK version among
/// several, with its tarball's address, which must have `record_url`'s origin, and its SHA-512.
/// Fails as the record does not parse, names no such release, or the release carries no SHA-512
/// or a tarball at another origin.
pub(super) fn choose_release(
    record: &[u8],
    claude_code_version: &Version,
    record_url: &Url,
) -> Result<AgentSdkRelease, AgentSdkFetchError> {
    let record: PackageRecord =
        serde_json::from_slice(record).map_err(AgentSdkFetchError::RecordParse)?;
    let paired = record
        .versions
        .into_iter()
        .filter_map(|(sdk_version, release)| {
            let named = Version::parse(release.claude_code_version.as_ref()?.as_str()?).ok()?;
            let sdk_version = Version::parse(&sdk_version).ok()?;
            (named == *claude_code_version).then_some((sdk_version, release.dist))
        })
        .max_by(|(left, _), (right, _)| left.cmp(right));
    let Some((_sdk_version, dist)) = paired else {
        return Err(AgentSdkFetchError::NoPairedRelease {
            claude_code_version: claude_code_version.clone(),
        });
    };
    let dist = dist.ok_or(AgentSdkFetchError::Integrity)?;
    let dist: ReleaseDist =
        serde_json::from_str(dist.get()).map_err(AgentSdkFetchError::RecordParse)?;
    let digest = dist
        .integrity
        .as_deref()
        .and_then(sha512_digest)
        .ok_or(AgentSdkFetchError::Integrity)?;
    let tarball_url = Url::parse(&dist.tarball)
        .ok()
        .filter(|tarball_url| tarball_url.origin() == record_url.origin())
        .ok_or(AgentSdkFetchError::ForeignTarball)?;
    Ok(AgentSdkRelease {
        tarball_url,
        digest,
    })
}

// The SHA-512 of a Subresource Integrity string: its first `sha512-` member, anything after a
// `?` dropped, decoded to exactly 64 bytes.
fn sha512_digest(integrity: &str) -> Option<[u8; 64]> {
    let member = integrity
        .split_whitespace()
        .find_map(|member| member.strip_prefix(SHA512_MEMBER_PREFIX))?;
    let encoded = member
        .split_once('?')
        .map_or(member, |(encoded, _)| encoded);
    STANDARD.decode(encoded).ok()?.try_into().ok()
}
