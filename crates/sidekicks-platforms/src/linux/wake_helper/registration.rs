//! Fixed system files shared by the service's read-only checks and the helper's
//! administrator operations. The socket unit is the registration for one user.

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::Path;

pub(super) const PROGRAM: &str = "/usr/lib/ai-sidekicks/sidekicks-wake-helper";
pub(super) const SOCKET: &str = "/run/sidekicks-wake-helper.sock";
pub(super) const UNITS: &str = "/etc/systemd/system";
pub(super) const SOCKET_UNIT: &str = "sidekicks-wake-helper.socket";
pub(super) const SERVICE: &str = "sidekicks-wake-helper@.service";
pub(super) const TIMER: &str = "sidekicks-wake-alarm@.timer";
pub(super) const TARGET: &str = "sidekicks-wake-alarm.target";
pub(super) const WANTS: &str = "/etc/systemd/system/sockets.target.wants";
pub(super) const LIST: &str = "list";
pub(super) const READY: u8 = 1;
pub(super) const COMMIT: u8 = 2;
pub(super) const ABORT: u8 = 3;

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "the system wake helper installation is not protected",
    )
}

// Only fixed absolute system paths reach these checks. A protected component cannot
// be exchanged by an ordinary user while the following component is inspected.
fn protected(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = path.symlink_metadata()?;
    if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err(denied());
    }
    Ok(metadata)
}

pub(super) fn directory(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        directory(parent)?;
    }
    if !protected(path)?.is_dir() {
        return Err(denied());
    }
    Ok(())
}

fn regular(path: &Path) -> io::Result<fs::Metadata> {
    directory(path.parent().ok_or_else(denied)?)?;
    let metadata = protected(path)?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(denied());
    }
    Ok(metadata)
}

pub(super) fn executable(program: &str) -> io::Result<()> {
    if regular(Path::new(program))?.mode() & 0o111 == 0 {
        return Err(denied());
    }
    Ok(())
}

// Inspect a bounded regular file only after proving its entire path.
fn read(name: &str) -> io::Result<Option<String>> {
    let path = Path::new(UNITS).join(name);
    match regular(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
        Ok(metadata) if metadata.len() > 4096 => Err(denied()),
        Ok(_) => fs::read_to_string(path).map(Some),
    }
}

pub(super) fn owner() -> io::Result<Option<u32>> {
    let Some(unit) = read(SOCKET_UNIT)? else {
        // No owner means no authority to adopt or discard these objects.
        for name in [SERVICE, TIMER, TARGET] {
            if read(name)?.is_some() {
                return Err(denied());
            }
        }
        if enabled()? || listening(0)? {
            return Err(denied());
        }
        return Ok(None);
    };
    let uid = unit
        .lines()
        .find_map(|line| line.strip_prefix("SocketUser="))
        .and_then(|word| word.parse().ok())
        .filter(|uid| *uid != 0)
        .ok_or_else(denied)?;
    if unit != socket_unit(uid) {
        return Err(denied());
    }
    Ok(Some(uid))
}

pub(super) fn matches_unit(name: &str, expected: &str) -> io::Result<bool> {
    match read(name)? {
        Some(found) if found != expected => Err(denied()),
        found => Ok(found.is_some()),
    }
}

pub(super) fn enabled() -> io::Result<bool> {
    let folder = Path::new(WANTS);
    let target = match directory(folder).and_then(|()| folder.join(SOCKET_UNIT).read_link()) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if target != Path::new(UNITS).join(SOCKET_UNIT) {
        return Err(denied());
    }
    Ok(true)
}

pub(super) fn listening(uid: u32) -> io::Result<bool> {
    directory(Path::new("/run"))?;
    let metadata = match Path::new(SOCKET).symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    if !metadata.file_type().is_socket()
        || metadata.uid() != uid
        || metadata.mode() & 0o777 != 0o600
    {
        return Err(denied());
    }
    Ok(true)
}

fn socket_unit(uid: u32) -> String {
    format!(
        "[Socket]
ListenStream={SOCKET}
SocketUser={uid}
SocketMode=0600
Accept=yes
MaxConnections=4
TriggerLimitBurst=256
RemoveOnStop=yes
"
    )
}

// Install the owner first, remove it last. Even after an interrupted operation
// another user cannot inherit the first user's remaining alarms.
pub(super) fn units(uid: u32) -> [(&'static str, String); 4] {
    [
        (SOCKET_UNIT, socket_unit(uid)),
        (
            SERVICE,
            format!(
                "[Service]
ExecStart={PROGRAM} serve
StandardInput=socket
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=full
ProtectHome=yes
RestrictAddressFamilies=AF_UNIX
RuntimeMaxSec=10s
"
            ),
        ),
        (
            TIMER,
            format!(
                "[Timer]
OnCalendar=@%i
AccuracySec=1s
WakeSystem=yes
RemainAfterElapse=no
Unit={TARGET}
"
            ),
        ),
        (
            TARGET,
            "[Unit]
Description=AI Sidekicks wake alarm
StopWhenUnneeded=yes
"
            .to_owned(),
        ),
    ]
}
