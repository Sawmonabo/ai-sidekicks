//! The Linux build embeds its own static executables. WSL uses this same Linux build.

use std::io;

use sha2::{Digest as _, Sha256};

use crate::sandbox_programs::{Package, SandboxProgram};

const PINS: &str = include_str!("../../../../tools/sandbox/programs/SHA256SUMS");
/// The notice accompanies every static program installed on this machine.
pub(super) const MUSL: (&str, &[u8]) = (
    "musl.COPYRIGHT",
    include_bytes!("../../../../vendor/musl/COPYRIGHT"),
);

macro_rules! packed {
    ($file:literal) => {{
        #[cfg(target_arch = "x86_64")]
        let bytes = include_bytes!(concat!("../../../../tools/sandbox/programs/x86_64/", $file));
        #[cfg(target_arch = "aarch64")]
        let bytes = include_bytes!(concat!(
            "../../../../tools/sandbox/programs/aarch64/",
            $file
        ));
        bytes
    }};
}

fn digest(name: &str) -> io::Result<&'static str> {
    let key = format!("{}/{name}", std::env::consts::ARCH);
    PINS.lines()
        .filter_map(|line| line.split_once("  "))
        .find_map(|(digest, path)| (path == key).then_some(digest))
        .ok_or_else(|| io::Error::other("missing sandbox program checksum"))
}

/// Only install the verified static image built for the daemon's host architecture.
pub(super) fn command_prefix() -> io::Result<&'static [u8]> {
    let bytes = packed!("prefix");
    if base16ct::lower::encode_string(&Sha256::digest(bytes)) != digest("prefix")? {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

/// Restriction enabled means the administrator's path-specific AppArmor profile is needed.
/// An absent switch is normal on kernels without this restriction.
pub(crate) fn package(program: SandboxProgram) -> io::Result<Option<Package>> {
    let sha256 = digest(program.name())?;
    Ok(Some(match program {
        SandboxProgram::Socat => Package {
            version: "1.8.1.3",
            gzip: packed!("socat.gz"),
            sha256,
            notices: &[
                (
                    "COPYING",
                    include_bytes!("../../../../vendor/socat/COPYING"),
                ),
                MUSL,
            ],
        },
        SandboxProgram::Bubblewrap => {
            match std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            {
                Ok(value) if value.trim() != "0" => return Ok(None),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            Package {
                version: "0.13.1",
                gzip: packed!("bwrap.gz"),
                sha256,
                notices: &[
                    (
                        "COPYING",
                        include_bytes!("../../../../vendor/bubblewrap/COPYING"),
                    ),
                    (
                        "libcap.License",
                        include_bytes!("../../../../vendor/libcap/License"),
                    ),
                    (
                        "libcap.Copyright",
                        include_bytes!("../../../../tools/sandbox/libcap-copyright.txt"),
                    ),
                    MUSL,
                ],
            }
        }
    }))
}
