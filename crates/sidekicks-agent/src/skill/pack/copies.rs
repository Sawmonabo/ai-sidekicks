//! Publish complete plugin trees under stable paths. A copy only reads the relative regular
//! files the list saw, so changing one to a link cannot smuggle another file into the pack.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path};

use serde_json::json;
use sidekicks_contracts::skill::SkillListEntry;
use sidekicks_platforms::{HeldFolder, file_facts_of, remove_tree};
use sidekicks_provider::driver::session_pack::{MARKETPLACE_PREFIX, SkillPack};

use crate::skill::folder::ENTRY;
use crate::skill::save::edited_entry;

#[derive(Debug, thiserror::Error)]
enum CopyError {
    #[error("the listed skill could not be copied")]
    Source(#[source] io::Error),
    #[error("the skill pack could not be written")]
    Publish(#[from] io::Error),
}

/// Previous installs can still be live in a private account home after the daemon restarts.
pub(super) fn installed_ids(root: &Path) -> io::Result<BTreeSet<String>> {
    fs::create_dir_all(root)?;
    let mut installed = BTreeSet::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name
            .to_str()
            .map(|name| {
                name.strip_prefix('.')
                    .and_then(|name| name.strip_suffix(".previous"))
                    .unwrap_or(name)
            })
            .filter(|name| name.starts_with(MARKETPLACE_PREFIX))
        else {
            continue;
        };
        if !entry.file_type()?.is_dir() {
            continue;
        }
        for plugin in fs::read_dir(entry.path().join("plugins"))? {
            let plugin = plugin?;
            if plugin.file_type()?.is_dir() {
                installed.insert(format!("{}@{name}", plugin.file_name().to_string_lossy()));
            }
        }
    }
    Ok(installed)
}

/// Keep the current tree on a publication failure. A missing or unsafe source
/// withdraws only its own grant and staging directory.
pub(super) fn publish(
    folder: &Path,
    pack: &mut SkillPack,
    entries: &[SkillListEntry],
    sigil: &str,
    mounted: Option<&Path>,
) -> io::Result<()> {
    let temporary = folder.with_file_name(format!(".{}.building", pack.name));
    let previous = folder.with_file_name(format!(".{}.previous", pack.name));
    if previous.try_exists()? {
        if folder.try_exists()? {
            remove_tree(&previous)?;
        } else {
            fs::rename(&previous, folder)?;
        }
    }
    if temporary.try_exists()? {
        remove_tree(&temporary)?;
    }
    fs::create_dir(&temporary)?;
    generate(&temporary, pack, entries, sigil, mounted)?;
    let replacing = folder.try_exists()?;
    if replacing {
        fs::rename(folder, &previous)?;
    }
    if let Err(error) = fs::rename(&temporary, folder) {
        if replacing {
            fs::rename(&previous, folder)?;
        }
        return Err(error);
    }
    if replacing {
        remove_tree(&previous)?;
    }
    Ok(())
}

fn generate(
    root: &Path,
    pack: &mut SkillPack,
    entries: &[SkillListEntry],
    sigil: &str,
    mounted: Option<&Path>,
) -> io::Result<()> {
    let mut sources = Vec::new();
    for plugin in pack.plugins.keys() {
        let folder = root.join("plugins").join(component(plugin)?);
        fs::create_dir_all(folder.join("skills"))?;
        for manifest in [".claude-plugin", ".codex-plugin"] {
            let directory = folder.join(manifest);
            fs::create_dir(&directory)?;
            fs::write(
                directory.join("plugin.json"),
                serde_json::to_vec(&json!({"name":plugin}))?,
            )?;
        }
        sources.push(json!({"name":plugin,"source":format!("./plugins/{plugin}")}));
    }
    let directory = root.join(".agents/plugins");
    fs::create_dir_all(&directory)?;
    fs::write(
        directory.join("marketplace.json"),
        serde_json::to_vec(&json!({"name":pack.name, "plugins":sources}))?,
    )?;
    let entries: HashMap<_, _> = entries
        .iter()
        .map(|entry| ((entry.place.as_ref(), entry.folder_path.as_str()), entry))
        .collect();
    let mut omitted = blake3::Hasher::new();
    let grants = std::mem::take(&mut pack.grants);
    let count = grants.len();
    for grant in grants {
        let Some(plugin) = &grant.plugin else {
            pack.grants.push(grant);
            continue;
        };
        let entry = entries[&(
            grant.source.place.as_ref(),
            grant.source.folder_path.as_str(),
        )];
        let name = grant
            .command
            .strip_prefix(sigil)
            .and_then(|command| command.strip_prefix(plugin))
            .and_then(|command| command.strip_prefix(':'))
            .expect("the call form carries the plugin name");
        let skills = root.join("plugins").join(plugin).join("skills");
        match copy_skill(entry, name, &skills, mounted) {
            Ok(()) => pack.grants.push(grant),
            Err(CopyError::Publish(error)) => return Err(error),
            Err(CopyError::Source(error)) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    skill = %entry.skill_id.text().as_str(),
                    "Omitting a skill that could not be copied"
                );
                serde_json::to_writer(&mut omitted, &grant)?;
            }
        }
    }
    if pack.grants.len() != count {
        // Neither a running session nor a provider installation may reuse a
        // revision that still grants the omitted skill.
        let missing = omitted.finalize();
        for revision in [&mut pack.plugin_revision, &mut pack.revision] {
            let mut hash = blake3::Hasher::new();
            hash.update(revision.as_bytes());
            hash.update(missing.as_bytes());
            *revision = hash.finalize().to_hex().to_string();
        }
    }
    Ok(())
}

fn component(name: &str) -> io::Result<&Path> {
    let path = Path::new(name);
    if matches!(path.components().next(),Some(Component::Normal(part)) if part == name) {
        Ok(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a pack member is not a folder name",
        ))
    }
}

fn copy_skill(
    skill: &SkillListEntry,
    name: &str,
    skills: &Path,
    mounted: Option<&Path>,
) -> Result<(), CopyError> {
    let folder = skills.join(component(name).map_err(CopyError::Source)?);
    if let Err(error) = fs::create_dir(&folder) {
        if matches!(
            error.kind(),
            io::ErrorKind::AlreadyExists | io::ErrorKind::InvalidFilename
        ) {
            return Err(CopyError::Source(error));
        }
        return Err(CopyError::Publish(error));
    }
    let result = copy_members(skill, name, &folder, mounted);
    if result.is_err() {
        remove_tree(&folder)?;
    }
    result
}

fn copy_members(
    skill: &SkillListEntry,
    name: &str,
    folder: &Path,
    mounted: Option<&Path>,
) -> Result<(), CopyError> {
    let changed = || CopyError::Source(io::Error::other("the listed skill changed"));
    let shared;
    let source = if let Some(mount) = mounted
        && skill.place.is_none()
    {
        let name = skill
            .folder_path
            .as_str()
            .rsplit(['/', '\\'])
            .next()
            .ok_or_else(changed)?;
        shared = mount
            .join("skills")
            .join(component(name).map_err(CopyError::Source)?);
        &shared
    } else {
        Path::new(skill.folder_path.as_str())
    };
    if !source.is_absolute() || !skill.files.iter().any(|file| file.path.as_str() == ENTRY) {
        return Err(changed());
    }
    // Select once through the whole absolute path. Every later read starts at
    // this handle, even if a directory above the skill is renamed or replaced.
    let volume = source.ancestors().last().ok_or_else(changed)?;
    let relative = source
        .strip_prefix(volume)
        .expect("the volume is an ancestor");
    let select = || {
        HeldFolder::open_beneath(volume, relative)
            .map_err(CopyError::Source)?
            .ok_or_else(changed)
    };
    let held = select()?;
    let mut buffer = vec![0; 64 * 1024];
    for file in &skill.files {
        let path = Path::new(file.path.as_str());
        let (mut input, facts) = held.open_regular_beneath(path).map_err(CopyError::Source)?;
        if facts.size != file.size.get() {
            return Err(changed());
        }
        let destination = folder.join(path);
        fs::create_dir_all(destination.parent().expect("a copied file has a parent"))?;
        let mut output = File::create_new(destination)?;
        let mut remaining = facts.size;
        if name != skill.name.as_str() && path == Path::new(ENTRY) {
            let (header, offset) = edited_entry(&mut input, Some(name), None, None)
                .map_err(|error| CopyError::Source(io::Error::other(error)))?;
            let offset = offset.expect("a header-only edit preserves the original body");
            remaining = remaining.checked_sub(offset).ok_or_else(changed)?;
            input
                .seek(SeekFrom::Start(offset))
                .map_err(CopyError::Source)?;
            output.write_all(header.as_bytes())?;
        }
        // Keep source read failures separate from failures writing the shared pack.
        while remaining > 0 {
            let count = usize::try_from(remaining.min(buffer.len() as u64))
                .expect("a chunk fits the copy buffer");
            input
                .read_exact(&mut buffer[..count])
                .map_err(CopyError::Source)?;
            output.write_all(&buffer[..count])?;
            remaining -= count as u64;
        }
        let permissions = input.metadata().map_err(CopyError::Source)?.permissions();
        if file_facts_of(&input).map_err(CopyError::Source)? != facts {
            return Err(changed());
        }
        output.set_permissions(permissions)?;
    }
    if select()?.identity().map_err(CopyError::Source)?
        != held.identity().map_err(CopyError::Source)?
    {
        return Err(changed());
    }
    Ok(())
}
