//! Publish complete plugin trees under stable paths. A copy only reads the relative regular
//! files the list saw, so changing one to a link cannot smuggle another file into the pack.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path};

use serde_json::json;
use sidekicks_contracts::skill::SkillListEntry;
use sidekicks_platforms::{RegularFileOpen, open_regular_file, remove_tree};
use sidekicks_provider::driver::session_pack::{MARKETPLACE_PREFIX, SkillPack};
use sidekicks_std::yaml::{FrontMatterEdit, edit_front_matter, split_front_matter};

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

/// Keeps the current tree on any copy failure. Only daemon-owned staging paths are removed.
pub(super) fn publish(
    folder: &Path,
    pack: &SkillPack,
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
    pack: &SkillPack,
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
        .map(|entry| (entry.folder_path.as_str(), entry))
        .collect();
    for grant in &pack.grants {
        let Some(plugin) = &grant.plugin else {
            continue;
        };
        let entry = entries[grant.source.folder_path.as_str()];
        let name = grant
            .command
            .strip_prefix(sigil)
            .and_then(|command| command.strip_prefix(plugin))
            .and_then(|command| command.strip_prefix(':'))
            .expect("the call form carries the plugin name");
        let directory = root
            .join("plugins")
            .join(plugin)
            .join("skills")
            .join(component(name)?);
        fs::create_dir(&directory)?;
        copy_skill(entry, name, &directory, mounted)?;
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
    folder: &Path,
    mounted: Option<&Path>,
) -> io::Result<()> {
    let shared;
    let source = if let Some(mount) = mounted
        && skill.place.is_none()
    {
        let name = skill
            .folder_path
            .as_str()
            .rsplit(['/', '\\'])
            .next()
            .ok_or_else(|| io::Error::other("A shared skill has no folder name"))?;
        shared = mount.join("skills").join(component(name)?);
        &shared
    } else {
        Path::new(skill.folder_path.as_str())
    };
    for file in &skill.files {
        let path = Path::new(file.path.as_str());
        let RegularFileOpen::Opened(mut input) = open_regular_file(source, path)? else {
            return Err(io::Error::other(format!(
                "the skill file {} changed before copying",
                path.display()
            )));
        };
        let destination = folder.join(path);
        fs::create_dir_all(destination.parent().expect("a copied file has a parent"))?;
        let mut output = File::create_new(destination)?;
        if name != skill.name.as_str() && path == Path::new("SKILL.md") {
            let mut text = String::new();
            input.read_to_string(&mut text)?;
            if split_front_matter(&text)
                .map_err(io::Error::other)?
                .is_none()
            {
                text.insert_str(0, "---\n---\n");
            }
            let edit = FrontMatterEdit::Set {
                key: "name",
                value: json!(name),
            };
            let rewritten = edit_front_matter(&text, &[edit], None).map_err(io::Error::other)?;
            output.write_all(rewritten.as_bytes())?;
        } else {
            io::copy(&mut input, &mut output)?;
        }
        output.set_permissions(input.metadata()?.permissions())?;
    }
    Ok(())
}
