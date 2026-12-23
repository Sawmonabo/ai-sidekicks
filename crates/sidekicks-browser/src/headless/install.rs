//! Pin the bytes of each official HTTPS download. The first retrieval trusts its publisher.
//! Every installation verifies that exact digest before opening the archive.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use sha2::{Digest, Sha256};
use sidekicks_platforms::{headless_browser_distribution, volume_free_bytes};
use sidekicks_std::outbound_http::outbound_client_builder;
use tokio::io::AsyncWriteExt;

use crate::cdp::Result;

pub(super) const VERSION: &str = "156.0.8078.4";

struct Build {
    platform: &'static str,
    bytes: u64,
    md5: &'static str,
    sha256: &'static str,
}

const BUILDS: &[Build] = &[
    Build {
        platform: "linux64",
        bytes: 125_797_539,
        md5: "dD2se6+Z6qcuIhM16pZvBw==",
        sha256: "c3e50596aef52c58f8fda3c6b3411c33d34c88b177b3ed1c2243359fd3b8ba20",
    },
    Build {
        platform: "linux-arm64",
        bytes: 125_711_061,
        md5: "Y7JjEbYwKEdpZANoezVM1Q==",
        sha256: "81ab9d4d3c301dc5fdfb6c541b9e6632b16fc819a6a854460f40a76fe2b2c476",
    },
    Build {
        platform: "mac-arm64",
        bytes: 103_778_487,
        md5: "DlFzouaq+2z7axsdckdo9w==",
        sha256: "94e4337b70cbc5638f0935fbc46b9f242bc7416f657e3fbe924baf348404b53d",
    },
    Build {
        platform: "mac-x64",
        bytes: 109_130_614,
        md5: "2vblUheITDgX4Tt+CgtAGQ==",
        sha256: "8a9e4a32ba5b1a796f8b16d01896e355cf6662544d9743296394fd999d782331",
    },
    Build {
        platform: "win64",
        bytes: 123_826_519,
        md5: "rT33sBjoEAhkmSHMEEwqdA==",
        sha256: "5af4c82cf4b351ec4bad4c71dcf938af14fccea8a0eb0d5c2a7b49ccc922698c",
    },
    Build {
        platform: "win32",
        bytes: 118_995_069,
        md5: "LQ3VxhLS3OOXT4PvrXMhbQ==",
        sha256: "ece13c20d22e1ac9d09ffaee898c98af9018a7bebcf28dd655f0026d9f792f88",
    },
];

pub(super) fn program(folder: &Path) -> PathBuf {
    folder.join(VERSION).join(headless_browser_distribution().1)
}

pub(super) async fn fetch(folder: &Path) -> Result<PathBuf> {
    let program = program(folder);
    if tokio::fs::try_exists(&program).await? {
        return Ok(program);
    }
    let (platform, executable) = headless_browser_distribution();
    let build = BUILDS
        .iter()
        .find(|build| build.platform == platform)
        .ok_or("No background browser is available for this computer.")?;
    let stem = format!("chrome-headless-shell-{platform}");
    let url = format!(
        "https://storage.googleapis.com/chrome-for-testing-public/{VERSION}/{platform}/{stem}.zip"
    );
    tokio::fs::create_dir_all(folder).await?;
    let target = folder.to_path_buf();
    let scratch = tokio::task::spawn_blocking(move || -> Result<_> {
        if volume_free_bytes(&target)? < build.bytes * 6 {
            return Err("There isn't enough free space to install the background browser.".into());
        }
        Ok(tempfile::tempdir_in(target)?)
    })
    .await??;
    let response = outbound_client_builder(1)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(180))
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?;
    let expected = format!("md5={}", build.md5);
    if response
        .headers()
        .get_all("x-goog-hash")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|part| part.starts_with("md5=") && part != expected)
    {
        return Err("The browser download has changed.".into());
    }
    let archive = scratch.path().join("browser.zip");
    let mut file = tokio::fs::File::create(&archive).await?;
    let mut stream = response.bytes_stream();
    let mut hash = Sha256::new();
    let mut written = 0;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk?;
        written += bytes.len() as u64;
        if written > build.bytes {
            return Err("The browser download is too large.".into());
        }
        hash.update(&bytes);
        file.write_all(&bytes).await?;
    }
    file.flush().await?;
    drop(file);
    if written != build.bytes || base16ct::lower::encode_string(&hash.finalize()) != build.sha256 {
        return Err("The browser download failed its integrity check.".into());
    }
    let destination = folder.join(VERSION);
    tokio::task::spawn_blocking(move || -> Result<_> {
        let mut archive = zip::ZipArchive::new(std::fs::File::open(archive)?)?;
        archive.extract(scratch.path())?;
        let installed = scratch.path().join(stem);
        if !installed.join(executable).is_file() {
            return Err("The browser program is missing.".into());
        }
        std::fs::rename(installed, destination)?;
        Ok(program)
    })
    .await?
}
