//! Fetches the pinned uv release into the daemon's tools folder. A digest is verified before
//! opening the archive, and only a complete unpacked directory ever takes the release's name.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use reqwest::redirect::Policy;
use sidekicks_contracts::platform::Arch;
use sidekicks_platforms::{IS_MUSL_BUILD, PerSystem, RUNNING_ARCH};
use sidekicks_std::outbound_http::download::{ExpectedDigest, download_checked};
use sidekicks_std::outbound_http::outbound_client_builder;
use sidekicks_store::data_folder::tools_folder;

use super::CodePackages;
use crate::engine::ports::PortError;

const VERSION: &str = "0.13.16";
const RELEASES: &str = "https://github.com/astral-sh/uv/releases/download";
const ARCHIVE_CAP: u64 = 128 * 1024 * 1024;

struct Asset {
    arch: Arch,
    musl: bool,
    target: &'static str,
    sha256: &'static str,
}

const RELEASE: PerSystem<&[Asset]> = PerSystem {
    macos: &[],
    linux: &[
        Asset {
            arch: Arch::X64,
            musl: false,
            target: "x86_64-unknown-linux-gnu.tar.gz",
            sha256: "26978cb79bfc8ce241cbe9d991003bd83a261c4e585d54c8a02901ee4783f806",
        },
        Asset {
            arch: Arch::Arm64,
            musl: false,
            target: "aarch64-unknown-linux-gnu.tar.gz",
            sha256: "749fd234af76f25cbcce0d2d2e9be86e3c0d66fbfe41d8154f29f29b9face1fe",
        },
        Asset {
            arch: Arch::X64,
            musl: true,
            target: "x86_64-unknown-linux-musl.tar.gz",
            sha256: "c8fea3319e17287db480499fc84d24047001f5d556415e119101efefa16b1121",
        },
        Asset {
            arch: Arch::Arm64,
            musl: true,
            target: "aarch64-unknown-linux-musl.tar.gz",
            sha256: "c77507dc9736990c165d85d770dd71429145adbca18e26e08a0576d095521511",
        },
    ],
    windows: &[
        Asset {
            arch: Arch::X64,
            musl: false,
            target: "x86_64-pc-windows-msvc.zip",
            sha256: "340717c4fb84fe07e4ffe8fa44c2108626992f7a0c8607dfe780ff7cb915c351",
        },
        Asset {
            arch: Arch::Arm64,
            musl: false,
            target: "aarch64-pc-windows-msvc.zip",
            sha256: "9d09bd370f43ddaeca5cafab8e4df35388ddd4997a93313c2e7bcb567f7af2c6",
        },
    ],
};

impl CodePackages {
    /// Ensures uv is installed under the Python cache lock. Fails on a refused download, an
    /// invalid archive or a filesystem error.
    pub(super) async fn uv(&self) -> Result<PathBuf, PortError> {
        let asset = RELEASE
            .native()
            .iter()
            .find(|asset| asset.arch == RUNNING_ARCH && asset.musl == IS_MUSL_BUILD)
            .ok_or("uv has no pinned release for this build")?;
        let root = tools_folder(self.data_folder.path()).join("uv");
        let version = root.join(VERSION);
        let is_zip = Path::new(asset.target)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"));
        let name = if is_zip { "uv.exe" } else { "uv" };
        let program = version.join(name);
        if tokio::fs::try_exists(&program).await? {
            return Ok(program);
        }
        tokio::fs::create_dir_all(&root).await?;
        let scratch = tempfile::tempdir_in(&root)?;
        let archive = scratch.path().join("archive");
        let mut digest = [0; 32];
        base16ct::lower::decode(asset.sha256, &mut digest).expect("the release pins are SHA-256");
        let url = format!("{RELEASES}/{VERSION}/uv-{}", asset.target);
        let client = outbound_client_builder(1)
            .https_only(true)
            .redirect(Policy::limited(5))
            .read_timeout(Duration::from_mins(1))
            .build()?;
        download_checked(
            &client,
            &url,
            &ExpectedDigest::Sha256(digest),
            ARCHIVE_CAP,
            &archive,
        )
        .await?;
        tokio::task::spawn_blocking(move || {
            let file = File::open(archive)?;
            let extracted = if is_zip {
                let directory = scratch.path().join("release");
                zip::ZipArchive::new(file)?.extract(&directory)?;
                directory
            } else {
                tar::Archive::new(GzDecoder::new(file)).unpack(scratch.path())?;
                let target = asset.target.trim_end_matches(".tar.gz");
                scratch.path().join(format!("uv-{target}"))
            };
            if !std::fs::symlink_metadata(extracted.join(name))?.is_file() {
                return Err("uv's release contains no executable".into());
            }
            std::fs::rename(extracted, version)?;
            scratch.close()?;
            Ok::<_, PortError>(program)
        })
        .await?
    }
}
