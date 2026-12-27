//! Install the registered drivers' packaged command sandbox fallbacks before a provider starts.
//! The distribution service does the same work on its own disk.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use sha2::{Digest as _, Sha256};
use sidekicks_platforms::sandbox_programs::SandboxProgram;
use sidekicks_platforms::{
    HeldFolder, RegularFileChange, RegularFileOpen, ReplacementMode, Spawner,
    check_private_run_folder, create_private_run_folder, file_facts_of, is_regular_write_stage,
    make_folder_link, open_regular_file, rename_replacing, replace_regular_file_while,
};
use sidekicks_std::file::version_folders::{remove_other_versions, temporary_file_name};
use sidekicks_std::file::{checked_file_digest, run_on_blocking_thread};
use sidekicks_store::data_folder::tools_folder;

use crate::provider_table::PROVIDER_REGISTRATIONS;

// Leave room for growth while bounding both decompression and startup reads of existing files.
const PROGRAM_LIMIT: u64 = 2 * 1024 * 1024;
const PROGRAM_MODE: u32 = 0o555;
const NOTICE_MODE: u32 = 0o444;

/// Supply each requested program independently. The provider reports whether its sandbox
/// can run, including when the installation failed but a system copy is available.
pub(crate) async fn supply(spawner: &Spawner, data: &Path) {
    let needs = PROVIDER_REGISTRATIONS
        .iter()
        .flat_map(|registration| registration.descriptor.command_sandbox_programs)
        .copied()
        .collect::<BTreeSet<_>>();
    let mut installed = Vec::new();
    for program in needs {
        let tools = tools_folder(data);
        match run_on_blocking_thread(move || install(&tools, program)).await {
            Ok(Some((root, version))) => {
                installed.push((program, root.join("current")));
                if let Err(error) = remove_other_versions(&root, &[version]).await {
                    tracing::warn!(
                        ?program,
                        error = &error as &(dyn Error + 'static),
                        "could not retire older sandbox programs"
                    );
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    ?program,
                    error = &error as &(dyn Error + 'static),
                    "could not supply a sandbox program"
                );
            }
        }
    }
    spawner.publish_sandbox_programs(installed);
}

fn install(tools: &Path, program: SandboxProgram) -> io::Result<Option<(PathBuf, &'static str)>> {
    let Some(package) = program.package()? else {
        return Ok(None);
    };
    let root = tools.join(program.name());
    let folder = root.join(package.version);
    for path in [tools, &root, &folder] {
        if check_private_run_folder(path).is_err() {
            create_private_run_folder(path)?;
        }
    }
    let selected = HeldFolder::open_stored(tools, &folder)?;
    // Only the pinned executable and notices may be found by name on PATH. A private
    // directory left by an interrupted atomic write never participates in lookup.
    for entry in fs::read_dir(&folder)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(is_regular_write_stage) && entry.file_type()?.is_dir() {
            continue;
        }
        if name != program.name() && !package.notices.iter().any(|(file, _)| name == *file) {
            return Err(io::Error::other(
                "unexpected entry in a sandbox program folder",
            ));
        }
    }
    for &(name, notice) in package.notices {
        ensure_file(
            &folder,
            name,
            NOTICE_MODE,
            &base16ct::lower::encode_string(&Sha256::digest(notice)),
            || Ok(notice.to_vec()),
        )?;
    }
    ensure_file(
        &folder,
        program.name(),
        PROGRAM_MODE,
        package.sha256,
        || {
            let mut bytes = Vec::new();
            GzDecoder::new(package.gzip)
                .take(PROGRAM_LIMIT + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        },
    )?;
    let current = root.join("current");
    let target = Path::new(package.version);
    selected.require_named_entry(&folder)?;
    let matches = match fs::read_link(&current) {
        Ok(path) => path == target,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
            ) =>
        {
            false
        }
        Err(error) => return Err(error),
    };
    if !matches {
        let temporary = root.join(temporary_file_name(".link").map_err(io::Error::other)?);
        make_folder_link(target, &temporary)?;
        if let Err(error) = rename_replacing(&temporary, &current) {
            if let Err(cleanup) = fs::remove_file(&temporary) {
                tracing::warn!(
                    error = &cleanup as &(dyn Error + 'static),
                    "could not remove a temporary sandbox link"
                );
            }
            return Err(error);
        }
    }
    selected.require_named_entry(&folder)?;
    Ok(Some((root, package.version)))
}

fn ensure_file(
    folder: &Path,
    name: &str,
    mode: u32,
    sha256: &str,
    unpack: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    let name = Path::new(name);
    let read = || -> io::Result<RegularFileChange> {
        match open_regular_file(folder, name)? {
            RegularFileOpen::Opened(file) => {
                let facts = file_facts_of(&file)?;
                if facts.link_count == 1
                    && facts.size <= PROGRAM_LIMIT
                    && checked_file_digest(&file, facts, mode)?.as_deref() == Some(sha256)
                {
                    return Ok(RegularFileChange::Skip);
                }
                Ok(RegularFileChange::Replace)
            }
            RegularFileOpen::Gone => Ok(RegularFileChange::Create),
            RegularFileOpen::Link | RegularFileOpen::SpecialFile => {
                Err(io::ErrorKind::InvalidData.into())
            }
        }
    };
    let change = read()?;
    if change == RegularFileChange::Skip {
        return Ok(());
    }
    let bytes = unpack()?;
    if bytes.len() as u64 > PROGRAM_LIMIT
        || base16ct::lower::encode_string(&Sha256::digest(&bytes)) != sha256
    {
        return Err(io::Error::other("sandbox program checksum mismatch"));
    }
    if !replace_regular_file_while(
        folder,
        name,
        ReplacementMode::Exact(mode),
        |file| file.write_all(&bytes),
        || Ok(change),
    )? || read()? != RegularFileChange::Skip
    {
        return Err(io::Error::other(
            "sandbox program changed during installation",
        ));
    }
    Ok(())
}
