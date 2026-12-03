//! Hands the daemon's build script, on macOS, the `Info.plist` the daemon's program embeds, so a
//! login agent or command-line daemon with no app behind it shows the Local Network alert in the
//! product's words. The plist is a macOS fact, so it is named here and the daemon forwards it.
//! On GNU Windows, links the Universal CRT import the crash handler needs.

use std::env;
use std::error::Error;
use std::path::PathBuf;
use std::process::Command;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=build.rs");
    match env::var("CARGO_CFG_TARGET_OS")?.as_str() {
        "macos" => {
            let info_plist =
                PathBuf::from(env::var("CARGO_MANIFEST_DIR")?).join("daemon-info.plist");
            println!("cargo::metadata=info_plist={}", info_plist.display());
        }
        "windows"
            if env::var_os("CARGO_FEATURE_CRASH_HANDLER").is_some()
                && env::var("CARGO_CFG_TARGET_ENV")? == "gnu" =>
        {
            link_windows_crash_handler()?;
        }
        _ => {}
    }
    Ok(())
}

/// Links the crash handler's single UCRT import without changing the rest of the daemon's CRT.
fn link_windows_crash_handler() -> Result<(), Box<dyn Error>> {
    let definition = "src/windows/crash_handler.def";
    println!("cargo::rerun-if-changed={definition}");
    println!("cargo::rerun-if-env-changed=DLLTOOL");

    let architecture = env::var("CARGO_CFG_TARGET_ARCH")?;
    let machine = match architecture.as_str() {
        "x86" => "i386",
        "x86_64" => "i386:x86-64",
        "aarch64" => "arm64",
        _ => return Err(format!("unexpected GNU Windows architecture {architecture}").into()),
    };
    let target = env::var("TARGET")?;
    let dlltool = env::var_os("DLLTOOL").unwrap_or_else(|| {
        if target.ends_with("-gnullvm") {
            "llvm-dlltool".into()
        } else if env::var("HOST").is_ok_and(|host| host == target) {
            "dlltool".into()
        } else {
            let architecture = if architecture == "x86" {
                "i686"
            } else {
                &architecture
            };
            format!("{architecture}-w64-mingw32-dlltool").into()
        }
    });
    let output = PathBuf::from(env::var_os("OUT_DIR").ok_or("Cargo did not set OUT_DIR")?);
    let library = output.join("libsidekicks_crash_handler.dll.a");
    let status = Command::new(&dlltool)
        .args(["-m", machine, "-d", definition, "-l"])
        .arg(library)
        .status()?;
    if !status.success() {
        return Err(format!(
            "{} could not create the crash handler import: {status}",
            dlltool.display()
        )
        .into());
    }

    // The import archive travels as a dynamic link dependency so it follows the Rust archives
    // that reference its symbol. Other CRT imports keep their normal link order.
    println!("cargo::rustc-link-search=native={}", output.display());
    println!("cargo::rustc-link-lib=dylib=sidekicks_crash_handler");
    Ok(())
}
