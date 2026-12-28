//! The only privileged Linux operations. An administrator registers one user or
//! removes that registration. At all other times systemd hands over one connection.
//! The manager stores the alarms. No caller supplies a command, path or unit text.

#[path = "manager.rs"]
mod manager;
#[path = "registration.rs"]
mod registration;

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, SystemTime};

use nix::unistd::Uid;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::runtime::{Builder, Runtime};

use self::manager::Manager;
use self::registration::{
    ABORT, COMMIT, LIST, PROGRAM, READY, SOCKET, SOCKET_UNIT, UNITS, WANTS, directory, enabled,
    executable, listening, matches_unit, owner, units,
};
use crate::bookings::{PowerEvents, WAKE_LEAD, WakeBookings};

const EXCHANGE: Duration = Duration::from_secs(4);

/// Run one request or registration change. Refuse an untrusted executable or caller.
pub(super) fn run() -> io::Result<()> {
    if !Uid::current().is_root() || !Uid::effective().is_root() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    executable(PROGRAM)?;
    let installed = fs::metadata(PROGRAM)?;
    let running = fs::metadata("/proc/self/exe")?;
    if (installed.dev(), installed.ino()) != (running.dev(), running.ino()) {
        return Err(io::Error::other("run the system package's wake helper"));
    }
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let mut args = std::env::args_os().skip(1);
    let action = args.next();
    if args.next().is_some() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    match action.as_deref().and_then(|arg| arg.to_str()) {
        Some("serve") => serve(&runtime),
        Some("install") => administer(&runtime, true),
        Some("remove") => administer(&runtime, false),
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}

// One lock spans inventory, admission and the manager's final job result. An
// administrator cannot reassign the socket in the middle of an admitted call.
fn acquire() -> io::Result<File> {
    directory(Path::new("/run"))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open("/run/sidekicks-wake-helper.lock")?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    file.try_lock()?;
    Ok(file)
}

fn administer(runtime: &Runtime, install: bool) -> io::Result<()> {
    let uid = std::env::var("PKEXEC_UID")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|uid| *uid != 0 && *uid != u32::MAX)
        .ok_or(io::ErrorKind::PermissionDenied)?;
    let _exclusive = acquire()?;
    directory(Path::new(UNITS))?;
    let registered = owner()?;
    if registered.is_some_and(|other| other != uid) {
        return Err(io::Error::other(
            "another user has registered the wake helper",
        ));
    }
    let files = units(uid);
    let mut present = Vec::new();
    for (name, contents) in &files {
        if matches_unit(name, contents)? {
            present.push(*name);
        }
    }
    let linked = enabled()?;
    if registered.is_none() && !install {
        return Ok(());
    }
    runtime.block_on(async {
        let manager = tokio::time::timeout(EXCHANGE, Manager::open())
            .await?
            .map_err(io::Error::other)?;
        if install {
            let mut change = Installation::default();
            let result = tokio::time::timeout(
                Duration::from_secs(60),
                change.prepare(&manager, uid, &present, linked),
            )
            .await
            .map_err(io::Error::from)
            .and_then(|result| result);
            if !matches!(result, Ok(true)) {
                change.restore(&manager).await?;
            }
            return result.map(|_| ());
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            // Catch any booking made between the service's last cancel and this prompt.
            for at in manager.alarms().await.map_err(io::Error::other)? {
                manager.change(at, false).await.map_err(io::Error::other)?;
            }
            manager.socket(false).await.map_err(io::Error::other)?;
            if linked {
                fs::remove_file(Path::new(WANTS).join(SOCKET_UNIT))?;
            }
            for name in present.into_iter().rev() {
                fs::remove_file(Path::new(UNITS).join(name))?;
            }
            manager.reload().await.map_err(io::Error::other)
        })
        .await?
    })
}

// Only these newly published entries can be undone. Keep the registration lock
// while checking activation and waiting for the service's durable decision.
#[derive(Default)]
struct Installation {
    added: Vec<(&'static str, File)>,
    link: Option<File>,
    activated: bool,
}

impl Installation {
    async fn prepare(
        &mut self,
        manager: &Manager,
        uid: u32,
        present: &[&str],
        linked: bool,
    ) -> io::Result<bool> {
        let mut decision = tokio::net::unix::pipe::Receiver::from_owned_fd(
            io::stdin().as_fd().try_clone_to_owned()?,
        )?;
        let active =
            present.contains(&SOCKET_UNIT) && registration_call(manager.listening()).await?;
        for (name, contents) in units(uid) {
            if !present.contains(&name) {
                let mut file = tempfile::NamedTempFile::new_in(UNITS)?;
                file.write_all(contents.as_bytes())?;
                file.as_file()
                    .set_permissions(fs::Permissions::from_mode(0o644))?;
                file.as_file().sync_all()?;
                self.added
                    .push((name, file.persist_noclobber(Path::new(UNITS).join(name))?));
            }
        }
        if !linked {
            if !Path::new(WANTS).try_exists()? {
                fs::create_dir(WANTS)?;
            }
            directory(Path::new(WANTS))?;
            // On Linux a hard link to a symlink names the symlink itself. Open
            // that inode in private first, then publish without replacing an entry.
            let stage = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(WANTS)?;
            let staged = stage.path().join(SOCKET_UNIT);
            symlink(Path::new(UNITS).join(SOCKET_UNIT), &staged)?;
            let held = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
                .open(&staged)?;
            fs::hard_link(&staged, Path::new(WANTS).join(SOCKET_UNIT))?;
            self.link = Some(held);
            stage.close()?;
        }
        registration_call(manager.reload()).await?;
        if !active {
            self.activated = true;
            registration_call(manager.socket(true)).await?;
        }
        if !listening(uid)? {
            return Err(io::Error::other("the registered wake socket is missing"));
        }
        let mut ready = io::stdout();
        ready.write_all(&[READY])?;
        ready.flush()?;
        match decision.read_u8().await? {
            COMMIT => Ok(true),
            ABORT => Ok(false),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        }
    }

    async fn restore(self, manager: &Manager) -> io::Result<()> {
        // A stalled manager or a displaced entry must not prevent any other
        // cleanup. Each manager call has its own bound, independent of file removal.
        let mut failures = Vec::new();
        let mut record = |step: &str, result: io::Result<()>| {
            if let Err(error) = result {
                failures.push(format!("Could not {step} ({error})"));
            }
        };
        if self.activated {
            record(
                "stop socket",
                registration_call(manager.socket(false)).await,
            );
        }
        if let Some(link) = &self.link {
            record(
                "remove boot link",
                remove_added(&Path::new(WANTS).join(SOCKET_UNIT), link),
            );
        }
        if !self.added.is_empty() || self.link.is_some() {
            for (name, file) in self.added.into_iter().rev() {
                record(
                    &format!("remove {name}"),
                    remove_added(&Path::new(UNITS).join(name), &file),
                );
            }
            record(
                "reload system units",
                registration_call(manager.reload()).await,
            );
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(failures.join(". ")))
        }
    }
}

async fn registration_call<T>(call: impl Future<Output = zbus::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(Duration::from_secs(15), call)
        .await?
        .map_err(io::Error::other)
}

fn remove_added(path: &Path, file: &File) -> io::Result<()> {
    let expected = file.metadata()?;
    let found = path.symlink_metadata()?;
    if (expected.dev(), expected.ino()) != (found.dev(), found.ino()) {
        return Err(io::Error::other("the wake registration changed"));
    }
    fs::remove_file(path)
}

fn serve(runtime: &Runtime) -> io::Result<()> {
    let mut stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    if stream.local_addr()?.as_pathname() != Some(Path::new(SOCKET)) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_nonblocking(true)?;
    let (uid, request) = runtime.block_on(async {
        let reader = tokio::net::UnixStream::from_std(stream.try_clone()?)?;
        let uid = reader.peer_cred()?.uid();
        if owner()? != Some(uid) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut line = String::new();
        let mut bounded = BufReader::new(reader.take(64));
        tokio::time::timeout(EXCHANGE, bounded.read_line(&mut line)).await??;
        if !line.ends_with('\n') {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok::<_, io::Error>((uid, line))
    })?;
    // Read-only inventory also proves activation while the administrator
    // holds the registration lock. No timer changes are admitted until commit.
    let listing = request.trim_end_matches(['\r', '\n']) == LIST;
    let _exclusive = if listing { None } else { Some(acquire()?) };
    if owner()? != Some(uid) || !enabled()? || !listening(uid)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    for (name, contents) in units(uid) {
        if !matches_unit(name, &contents)? {
            return Err(io::Error::other("incomplete wake service registration"));
        }
    }
    let (manager, alarms) = runtime
        .block_on(async {
            tokio::time::timeout(EXCHANGE, async {
                let manager = Manager::open().await?;
                let alarms = manager.alarms().await?;
                Ok::<_, zbus::Error>((manager, alarms))
            })
            .await
        })?
        .map_err(io::Error::other)?;
    if listing {
        let mut answer = LIST.to_owned();
        for at in alarms {
            let asked = at
                .checked_add(WAKE_LEAD.as_secs().cast_signed())
                .ok_or(io::ErrorKind::InvalidData)?;
            write!(answer, " {asked}").expect("writing an integer to a string cannot fail");
        }
        return writeln!(stream, "{answer}");
    }
    let events = Alarms {
        runtime,
        manager,
        booked: alarms,
    };
    let reply = WakeBookings::new(events).answer(&request, SystemTime::now());
    // A failed manager call may have crossed the admission boundary before
    // its reply was lost. Leave the service's cancellation evidence intact.
    if matches!(reply, crate::WakeReply::Failed(_)) {
        return Err(io::Error::other(
            "the manager could not confirm the wake change",
        ));
    }
    writeln!(stream, "{reply}")
}

struct Alarms<'a> {
    runtime: &'a Runtime,
    manager: Manager,
    booked: Vec<i64>,
}

impl Alarms<'_> {
    fn change(&self, wake_at: i64, start: bool) -> Result<(), i32> {
        // The shared booking protocol carries only a native failure code.
        match self.runtime.block_on(async {
            tokio::time::timeout(EXCHANGE, self.manager.change(wake_at, start)).await
        }) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(libc::EIO),
            Err(_) => Err(libc::ETIMEDOUT),
        }
    }
}

impl PowerEvents for Alarms<'_> {
    fn schedule_wake(&mut self, wake_at: i64) -> Result<(), i32> {
        self.change(wake_at, true)
    }

    fn cancel_wake(&mut self, wake_at: i64) -> Result<(), i32> {
        self.change(wake_at, false)
    }

    fn booked_wakes(&self) -> Vec<i64> {
        self.booked.clone()
    }
}
