//! A provider's new build in the attention projection: one entry per build the record of each
//! provider's builds lists of a provider a driver describes, composed when the whole projection is
//! read and stored nowhere else. It belongs to no session, never counts and is never decided, so no
//! channel carries it. The projection is the record's reader: each write to the record bumps the
//! machine's change count, and each recorded build raises the watch the retirement's timer follows.

use rusqlite::Connection;
use sidekicks_contracts::attention::provider_build::{
    AttentionProviderBuild, AttentionProviderBuildItem, ProviderBuildTrigger, WithheldBannerState,
};
use sidekicks_contracts::attention::{AttentionId, InformationalSeverity};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::ProviderVersion;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::build_record::{BuildRecordReaders, RecordedProviderBuild, listed_builds};
use sidekicks_provider::driver::{ProviderDescriptor, ProviderDescriptorLookup};
use sidekicks_store::database::statement::WriteStatement;

use crate::attention::changes::AttentionChanges;
use crate::attention::moment::hashed_moment_id;
use crate::attention::projection::{MACHINE_VERSION_BUMP_SQL, statement};
use crate::attention::read::AttentionReadError;

/// The same release on two commands has two independent actions. Use the storage
/// place so adding a Windows label leaves the native command's identity intact.
pub(crate) fn provider_build_moment_id(
    provider: &ProviderId,
    place: Option<&Place>,
    command_path: &str,
    version: &str,
) -> AttentionId {
    let key = serde_json::to_string(&(provider, place, command_path, version))
        .expect("the installation and version are text");
    hashed_moment_id("providerBuild:", &key)
}

/// The statements a write to the record of each provider's builds carries so the projection's
/// followers read it again: the bump of the machine's change count alone, since no session's
/// projection lists a build.
pub(crate) fn record_change_statements() -> Vec<WriteStatement> {
    vec![statement(&MACHINE_VERSION_BUMP_SQL, Vec::new())]
}

impl BuildRecordReaders for AttentionChanges {
    fn change_statements(&self) -> Vec<WriteStatement> {
        record_change_statements()
    }

    fn build_recorded(&self) {
        self.raise_recorded_builds();
    }
}

/// One entry per build the record lists of a provider `find_descriptor` finds, the newest recorded
/// first, each named by its descriptor; a build of a provider it does not find is left out; a
/// moved-to one still retires on its day, an only-available one stays. Fails when the read fails,
/// or when a listed version is one the wire cannot carry.
pub(crate) fn provider_build_items(
    reader: &Connection,
    find_descriptor: &ProviderDescriptorLookup,
) -> Result<Vec<AttentionProviderBuildItem>, AttentionReadError> {
    listed_builds(reader)?
        .into_iter()
        .filter_map(|build| {
            let descriptor = find_descriptor(build.provider.as_str())?;
            Some(provider_build_item(build, descriptor))
        })
        .collect()
}

fn provider_build_item(
    build: RecordedProviderBuild,
    descriptor: &ProviderDescriptor,
) -> Result<AttentionProviderBuildItem, AttentionReadError> {
    let unreadable = |member| {
        let provider = build.provider.as_str().to_owned();
        move |source| AttentionReadError::UnreadableProviderBuild {
            provider,
            member,
            source,
        }
    };
    let to_version = ProviderVersion::new(build.version.clone()).map_err(unreadable("build"))?;
    let from_version = build
        .from_version
        .clone()
        .map(ProviderVersion::new)
        .transpose()
        .map_err(unreadable("earlier build"))?;
    let state_word = match &from_version {
        Some(from_version) => format!(
            "updated · {} → {}",
            from_version.as_str(),
            to_version.as_str()
        ),
        None => format!("{} available", to_version.as_str()),
    };
    // Only a build the command moved to has notes to open; the address is the new build's.
    let release_notes_address = from_version
        .as_ref()
        .map(|_| descriptor.release_notes_for(&to_version));
    let id = provider_build_moment_id(
        &build.provider,
        build.place.as_ref(),
        &build.command_path,
        &build.version,
    );
    let place = build.place.or_else(sidekicks_workspace::wsl::native_place);
    let display_name = match &place {
        Some(Place::Wsl(guest)) => format!("{} · {}", descriptor.name, guest.distro.as_str()),
        Some(Place::Windows(_)) => format!("{} · Windows", descriptor.name),
        None => descriptor.name.to_owned(),
    };
    Ok(AttentionProviderBuildItem {
        id: id.clone(),
        moment_id: id,
        trigger: ProviderBuildTrigger::Value,
        severity: InformationalSeverity::Value,
        display_name: NonEmptyText::new(display_name).expect("a provider's name is not empty"),
        state_word: NonEmptyText::new(state_word).expect("a build's state word is not empty"),
        provider_build: AttentionProviderBuild {
            provider: build.provider,
            place,
            from_version,
            to_version,
            release_notes_address,
        },
        created_at: build.recorded_at,
        banner_state: WithheldBannerState::Value,
    })
}
