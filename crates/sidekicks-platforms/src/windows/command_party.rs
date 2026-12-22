//! A restarted command party keeps its inherited console and streams. Its private key crosses the
//! start on one anonymous pipe read handle and is cleared from the bootstrap before the wait.
//! A terminal wrapper can return its command's status on a separate pipe while it still owns
//! the console and relays input and output for the command's surviving descendants.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::windows::io::{
    AsHandle as _, AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle, RawHandle,
};
use std::os::windows::process::ExitStatusExt as _;
use std::path::Path;
use std::process::ExitStatus;
use std::ptr;

use secrecy::{ExposeSecret as _, ExposeSecretMut as _, SecretBox};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, FALSE, GetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    SetHandleInformation, TRUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, SetKernelObjectSecurity,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
use windows_sys::Win32::System::Console::{
    CTRL_C_EVENT, GetConsoleCP, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetCurrentThread, INFINITE, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    WaitForSingleObject,
};

use crate::windows::child_command::exit_with_child_status;
use crate::windows::error_codes::win32_code;
use crate::windows::null_device::NULL_DEVICE_PATH;
use crate::windows::pinned_process::{current_process, read_exit_code};
use crate::windows::process_start::attributes::AttributeList;
use crate::windows::process_start::environment::compose_environment_block;
use crate::windows::process_start::handles::duplicate_inheritable;
use crate::windows::process_start::launch::{
    ProcessLaunch, compose_checked_command_line, launch_extended_process,
};
use crate::windows::process_user::{UserOnlyDescriptor, read_user_sid_text};
use crate::windows::wide_text::wide_text;

// Key transport is not a stream: the full message fits in this much anonymous pipe storage.
const SECRET_LIMIT: usize = 256;

// An inherited handle number, removed when the protected wrapper claims it.
const PARTY_EXIT_VARIABLE: &str = "SIDEKICKS_COMMAND_PARTY_EXIT_HANDLE";

const STANDARD_HANDLES: [STD_HANDLE; 3] = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];

/// The protected terminal wrapper's single report to its bootstrap about the command's exit.
pub(crate) struct CommandPartyExitReporter(File);

/// The Windows account that must be able to verify the command party's process identity.
pub fn command_party_monitor() -> io::Result<Option<OsString>> {
    read_user_sid_text().map(|sid| Some(OsString::from(sid)))
}

/// Restricts new process and primary thread opens before the bootstrap generates the key.
/// The monitor can still read image, arguments, ancestry and exit through its process handle.
pub fn protect_command_party(monitor: Option<&OsStr>) -> io::Result<()> {
    let process = process_access(monitor)?;
    let thread = thread_access()?;
    // SAFETY: the pseudo-handles name the calling process and thread, and the descriptors live
    // across the calls.
    let process_set = unsafe {
        SetKernelObjectSecurity(
            current_process().as_raw_handle(),
            DACL_SECURITY_INFORMATION,
            process.as_raw(),
        )
    };
    if process_set == FALSE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the current thread's pseudo-handle stays valid and the descriptor is live.
    if unsafe {
        SetKernelObjectSecurity(
            GetCurrentThread(),
            DACL_SECURITY_INFORMATION,
            thread.as_raw(),
        )
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Starts `program` with `arguments` (including its name), the private key on a single pipe
/// handle, and a security descriptor restricting new opens from creation. The variable names
/// the handle only. With `report_exit_early`, lets the restarted party report the command
/// leader's full exit code while it still serves the console. Otherwise uses the restarted
/// party's own exit code. Returns only on failure.
pub fn restart_with_secret(
    program: &Path,
    arguments: &[OsString],
    secret_variable: &str,
    secret: SecretBox<[u8]>,
    monitor: Option<&OsStr>,
    report_exit_early: bool,
) -> io::Error {
    // A console Ctrl+C already reaches the restarted party in the same console. Keep the
    // bootstrap waiting so it relays the child's exit code, including a 32-bit code.
    // SAFETY: this reads the current process's console code page, or 0 without a console.
    let has_console = unsafe { GetConsoleCP() } != 0;
    // SAFETY: the handler observes only the event code and is not inherited by the child.
    if has_console && unsafe { SetConsoleCtrlHandler(Some(handle_ctrl_c), TRUE) } == FALSE {
        return io::Error::last_os_error();
    }
    let started = start_protected_party(
        program,
        arguments,
        secret_variable,
        secret,
        monitor,
        has_console,
        report_exit_early,
    );
    match started {
        Ok((process, early_exit)) => {
            let status = wait_for_party(&process, early_exit);
            drop(process);
            exit_with_child_status(status)
        }
        Err(error) => {
            // SAFETY: the handler is the one installed above.
            if has_console && unsafe { SetConsoleCtrlHandler(Some(handle_ctrl_c), FALSE) } == FALSE
            {
                report_bootstrap_error(&io::Error::last_os_error());
            }
            error
        }
    }
}

/// Claims the private exit writer when this wrapper has one, clearing its inheritance before
/// any other program can start. Fails when the advertised pipe cannot be claimed.
pub(crate) fn take_command_party_exit_reporter() -> io::Result<Option<CommandPartyExitReporter>> {
    take_inherited_pipe(PARTY_EXIT_VARIABLE).map(|pipe| pipe.map(CommandPartyExitReporter))
}

/// Removes the variable naming an inherited anonymous pipe, reads its buffered key and closes it.
/// Rejects missing, standard or non-inherited handles, and messages outside the bounded handoff.
pub fn take_inherited_secret(variable: &str) -> io::Result<SecretBox<[u8]>> {
    let mut reader = take_inherited_pipe(variable)?
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "no party secret named"))?;
    let mut available = 0;
    // SAFETY: no data buffer is requested. The call writes the live size variable.
    if unsafe {
        PeekNamedPipe(
            reader.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            &raw mut available,
            ptr::null_mut(),
        )
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    let available = usize::try_from(available).expect("a u32 fits a usize");
    if !(1..=SECRET_LIMIT).contains(&available) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid command party key length",
        ));
    }
    let mut secret = SecretBox::new(vec![0_u8; available].into_boxed_slice());
    // The bootstrap buffers the entire message and closes its writer before the child starts.
    reader.read_exact(secret.expose_secret_mut())?;
    Ok(secret)
}

impl CommandPartyExitReporter {
    /// Reports the complete exit code, then closes the pipe. Fails with the write's error.
    pub(crate) fn report(mut self, status: ExitStatus) -> io::Result<()> {
        let code = status
            .code()
            .expect("a Windows exit always carries its code");
        self.0.write_all(&code.cast_unsigned().to_le_bytes())
    }
}

unsafe extern "system" fn handle_ctrl_c(event: u32) -> i32 {
    i32::from(event == CTRL_C_EVENT)
}

fn start_protected_party(
    program: &Path,
    arguments: &[OsString],
    secret_variable: &str,
    secret: SecretBox<[u8]>,
    monitor: Option<&OsStr>,
    has_console: bool,
    report_exit_early: bool,
) -> io::Result<(OwnedHandle, Option<File>)> {
    let (name, words) = arguments
        .split_first()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "no command party program name"))?;
    let process_descriptor = process_access(monitor)?;
    let thread_descriptor = thread_access()?;
    let process_security = security_attributes(&process_descriptor);
    let thread_security = security_attributes(&thread_descriptor);
    let mut program = wide_text(program.as_os_str())?;
    program.push(0);
    let mut command_line =
        compose_checked_command_line(name, words.iter().map(OsString::as_os_str))?;
    let exit_pipe = report_exit_early.then(exit_pipe).transpose()?;
    let process = {
        let pipe = private_pipe(secret)?;
        let mut variables: Vec<_> = std::env::vars_os().collect();
        variables.retain(|(name, _)| {
            !name.eq_ignore_ascii_case(OsStr::new(PARTY_EXIT_VARIABLE))
                && !name.eq_ignore_ascii_case(OsStr::new(secret_variable))
        });
        variables.push((
            secret_variable.into(),
            pipe.as_raw_handle().addr().to_string().into(),
        ));
        if let Some((_, writer)) = &exit_pipe {
            variables.push((
                PARTY_EXIT_VARIABLE.into(),
                writer.as_raw_handle().addr().to_string().into(),
            ));
        }
        let environment = compose_environment_block(&variables)?;
        let [input, output, errors] = duplicate_standard_handles()?;
        let streams = [input.as_handle(), output.as_handle(), errors.as_handle()];
        let mut inherited = Vec::with_capacity(5);
        inherited.extend([pipe.as_handle(), streams[0], streams[1], streams[2]]);
        if let Some((_, writer)) = &exit_pipe {
            inherited.push(writer.as_handle());
        }
        let mut attributes = AttributeList::new(1)?;
        attributes.update(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &inherited)?;
        // SAFETY: the process and thread descriptors stay live through the launch.
        unsafe {
            launch_extended_process(
                ProcessLaunch {
                    program: &program,
                    command_line: &mut command_line,
                    environment: Some(&environment),
                    working_folder: None,
                    process_security: Some(&process_security),
                    thread_security: Some(&thread_security),
                },
                &attributes,
                if has_console { 0 } else { CREATE_NO_WINDOW },
                Some(streams),
            )
        }?
        .process
    };
    Ok((process, exit_pipe.map(|(reader, _)| reader)))
}

fn wait_for_party(process: &OwnedHandle, early_exit: Option<File>) -> ExitStatus {
    if let Some(reader) = early_exit {
        match early_status(reader) {
            Ok(Some(status)) => return status,
            Ok(None) => {}
            Err(error) => report_bootstrap_error(&error),
        }
    }
    // SAFETY: this call waits on the live handle of the restarted process.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        report_bootstrap_error(&io::Error::last_os_error());
        return ExitStatus::from_raw(126);
    }
    match read_exit_code(process.as_handle()) {
        Ok(code) => ExitStatus::from_raw(code),
        Err(error) => {
            report_bootstrap_error(&error);
            ExitStatus::from_raw(126)
        }
    }
}

fn report_bootstrap_error(error: &io::Error) {
    drop(writeln!(
        io::stderr().lock(),
        "sidekicks command party could not relay its exit: {error}"
    ));
}

// Only the protected child keeps a writer. With no report, the child's exit closes the pipe
// and the bootstrap reports the child's actual status.
fn early_status(mut reader: File) -> io::Result<Option<ExitStatus>> {
    let mut status = [0_u8; size_of::<u32>()];
    match reader.read_exact(&mut status) {
        Ok(()) => Ok(Some(ExitStatus::from_raw(u32::from_le_bytes(status)))),
        Err(error)
            if error.kind() == ErrorKind::UnexpectedEof
                || win32_code(&error) == Some(ERROR_BROKEN_PIPE) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn take_inherited_pipe(variable: &str) -> io::Result<Option<File>> {
    let Some(descriptor) = std::env::var_os(variable) else {
        return Ok(None);
    };
    // SAFETY: Windows process environment reads and writes are thread-safe. The private selector
    // is removed before this process starts any other program.
    unsafe { std::env::remove_var(variable) };
    let raw: RawHandle = descriptor
        .to_str()
        .and_then(|text| text.parse::<usize>().ok())
        .filter(|number| *number != 0 && *number <= isize::MAX.cast_unsigned())
        .map_or(ptr::null_mut(), ptr::with_exposed_provenance_mut);
    let mut flags = 0;
    // SAFETY: these APIs validate the supplied integer as a handle. It is not used as a pointer.
    let is_pipe = unsafe {
        !raw.is_null()
            && STANDARD_HANDLES
                .iter()
                .all(|standard| raw != GetStdHandle(*standard))
            && GetHandleInformation(raw, &raw mut flags) != FALSE
            && flags & HANDLE_FLAG_INHERIT != 0
            && GetFileType(raw) == FILE_TYPE_PIPE
    };
    if !is_pipe {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "no inherited command party pipe",
        ));
    }
    // SAFETY: the selected handle is an inherited, non-standard pipe handle. No Rust object
    // owns it in this process. Clear inheritance before returning the pipe.
    let file = File::from(unsafe { OwnedHandle::from_raw_handle(raw) });
    // SAFETY: the file is open and the call only clears its inherit flag.
    if unsafe { SetHandleInformation(raw, HANDLE_FLAG_INHERIT, 0) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(file))
}

fn private_pipe(secret: SecretBox<[u8]>) -> io::Result<OwnedHandle> {
    if !(1..=SECRET_LIMIT).contains(&secret.expose_secret().len()) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid command party key length",
        ));
    }
    let (reader, writer) = create_private_pipe(SECRET_LIMIT)?;
    let mut writer = File::from(writer);
    writer.write_all(secret.expose_secret())?;
    drop(secret);
    drop(writer);
    duplicate_inheritable(reader.as_handle())
}

fn exit_pipe() -> io::Result<(File, OwnedHandle)> {
    let (reader, writer) = create_private_pipe(size_of::<u32>())?;
    Ok((
        File::from(reader),
        duplicate_inheritable(writer.as_handle())?,
    ))
}

fn create_private_pipe(capacity: usize) -> io::Result<(OwnedHandle, OwnedHandle)> {
    // CreatePipe opens both ends of one local, one-way instance. Restrict those opens to its
    // owner and hand over only the designated end.
    let descriptor = UserOnlyDescriptor::from_sddl("D:P(A;;FRFW;;;OW)")?;
    let security = security_attributes(&descriptor);
    let (mut reader, mut writer) = (ptr::null_mut(), ptr::null_mut());
    let capacity = u32::try_from(capacity).expect("the private pipe's capacity fits a u32");
    // SAFETY: the descriptor, its attributes and both output locations stay live across the call.
    let created = unsafe {
        CreatePipe(
            &raw mut reader,
            &raw mut writer,
            &raw const security,
            capacity,
        )
    };
    if created == FALSE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe returned two new handles that no object owns yet.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(reader),
            OwnedHandle::from_raw_handle(writer),
        )
    })
}

/// Duplicates the inherited standard streams for a child's explicit handle list.
pub(super) fn duplicate_standard_handles() -> io::Result<[OwnedHandle; 3]> {
    let [input, output, errors] = STANDARD_HANDLES;
    Ok([
        duplicate_standard(input)?,
        duplicate_standard(output)?,
        duplicate_standard(errors)?,
    ])
}

fn duplicate_standard(stream: STD_HANDLE) -> io::Result<OwnedHandle> {
    // SAFETY: the returned handle belongs to this process. We do not close the original.
    let raw = unsafe { GetStdHandle(stream) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        let null = OpenOptions::new()
            .read(true)
            .write(true)
            .open(NULL_DEVICE_PATH)?;
        return duplicate_inheritable(null.as_handle());
    }
    // SAFETY: only the bootstrap reads these handles, and no code closes or changes them here.
    duplicate_inheritable(unsafe { BorrowedHandle::borrow_raw(raw) })
}

fn process_access(monitor: Option<&OsStr>) -> io::Result<UserOnlyDescriptor> {
    let sid = monitor
        .and_then(OsStr::to_str)
        .and_then(|text| text.strip_prefix("S-1-").map(|numbers| (text, numbers)))
        .filter(|(_, numbers)| {
            numbers.split('-').all(|number| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
        .map(|(sid, _)| sid)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "no command party monitor SID"))?;
    // SYNCHRONIZE and PROCESS_QUERY_LIMITED_INFORMATION for the daemon and the party owner's
    // console observer. Owner rights suppress the owner's implicit WRITE_DAC.
    UserOnlyDescriptor::from_sddl(&format!("D:P(A;;0x00101000;;;{sid})(A;;0x00121000;;;OW)"))
}

fn thread_access() -> io::Result<UserOnlyDescriptor> {
    UserOnlyDescriptor::from_sddl("D:P(A;;RC;;;OW)")
}

fn security_attributes(descriptor: &UserOnlyDescriptor) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).expect("attributes fit a u32"),
        lpSecurityDescriptor: descriptor.as_raw(),
        bInheritHandle: FALSE,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader};
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use rstest::rstest;
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows_sys::Win32::Security::{
        CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, ImpersonateLoggedOnUser, RevertToSelf,
        TOKEN_DUPLICATE, TOKEN_QUERY,
    };
    use windows_sys::Win32::Storage::FileSystem::WRITE_DAC;
    use windows_sys::Win32::System::Threading::{
        OpenProcessToken, PROCESS_CREATE_PROCESS, PROCESS_DUP_HANDLE, PROCESS_VM_READ,
        PROCESS_VM_WRITE,
    };

    use super::*;
    use crate::pin_process_for_inspection;
    use crate::windows::pinned_process::open_process;
    use crate::windows::process_start::read_process_arguments;

    const PIPE_VARIABLE: &str = "SIDEKICKS_TEST_COMMAND_PARTY_PIPE";
    const EXIT_PIPE_VARIABLE: &str = "SIDEKICKS_TEST_COMMAND_PARTY_EXIT_PIPE";
    const REPORT_EARLY_VARIABLE: &str = "SIDEKICKS_TEST_COMMAND_PARTY_REPORT_EARLY";
    const PROBE: &[u8] = b"arbitrary local pipe fixture";
    const EXIT_CODE: u32 = 0x1_0023;
    const EARLY_EXIT_CODE: u32 = 0x1_0024;

    // The hosted runner may have SeDebugPrivilege. Strip privileges from a copy of the test
    // account's own token so the probe exercises the access list.
    fn unprivileged_test_token() -> io::Result<OwnedHandle> {
        let mut source = ptr::null_mut();
        // SAFETY: the current process and token output location are valid.
        if unsafe {
            OpenProcessToken(
                current_process().as_raw_handle(),
                TOKEN_DUPLICATE | TOKEN_QUERY,
                &raw mut source,
            )
        } == FALSE
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the system returned a new token handle owned by this test.
        let source = unsafe { OwnedHandle::from_raw_handle(source) };
        let mut restricted = ptr::null_mut();
        // SAFETY: the token and output location are live. Empty lists have null pointers.
        if unsafe {
            CreateRestrictedToken(
                source.as_raw_handle(),
                DISABLE_MAX_PRIVILEGE,
                0,
                ptr::null(),
                0,
                ptr::null(),
                0,
                ptr::null(),
                &raw mut restricted,
            )
        } == FALSE
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the system returned a new token handle owned by this test.
        Ok(unsafe { OwnedHandle::from_raw_handle(restricted) })
    }

    #[test]
    #[ignore = "run only as the child of the inherited pipe test"]
    fn protected_party_process() {
        if let Some(descriptor) = std::env::var_os(PIPE_VARIABLE) {
            assert_eq!(
                take_inherited_secret(PIPE_VARIABLE)
                    .expect("the pipe was inherited")
                    .expose_secret(),
                PROBE
            );
            assert!(
                std::env::vars_os().all(|(_, value)| value.as_encoded_bytes() != PROBE),
                "the fixture bytes are not an environment variable"
            );
            assert!(std::env::var_os(PIPE_VARIABLE).is_none());
            let mut flags = 0;
            let previous = descriptor.to_str().unwrap().parse::<usize>().unwrap();
            // SAFETY: the remembered number is queried as a handle, never as a pointer.
            let queried = unsafe {
                GetHandleInformation(ptr::with_exposed_provenance_mut(previous), &raw mut flags)
            };
            assert_eq!(queried, FALSE, "the key handle is closed");
            let reporter = take_command_party_exit_reporter().expect("the exit pipe is claimed");
            assert_eq!(
                reporter.is_some(),
                std::env::var_os(EXIT_PIPE_VARIABLE).is_some()
            );
            assert!(std::env::var_os(PARTY_EXIT_VARIABLE).is_none());
            println!("party ready {}", std::process::id());
            io::stdout()
                .flush()
                .expect("the starting notice was flushed");
            if std::env::var_os(REPORT_EARLY_VARIABLE).is_some() {
                io::stdin()
                    .read_line(&mut String::new())
                    .expect("the parent requests an exit report");
                reporter
                    .expect("the exit pipe was inherited")
                    .report(ExitStatus::from_raw(EARLY_EXIT_CODE))
                    .expect("the leader's status is sent");
            } else {
                drop(reporter);
            }
            io::stdin()
                .read_line(&mut String::new())
                .expect("the parent closes the pipe");
            exit_with_child_status(ExitStatus::from_raw(EXIT_CODE));
        }
        let program = std::env::current_exe().expect("the owned test program");
        let arguments = std::env::args_os().collect::<Vec<_>>();
        let monitor = command_party_monitor().expect("the user is known");
        protect_command_party(monitor.as_deref()).expect("the bootstrap is protected");
        let error = restart_with_secret(
            &program,
            &arguments,
            PIPE_VARIABLE,
            SecretBox::new(PROBE.into()),
            monitor.as_deref(),
            std::env::var_os(EXIT_PIPE_VARIABLE).is_some(),
        );
        panic!("the bootstrap failed to restart: {error}");
    }

    #[rstest]
    #[case::without_exit_pipe(false, false, EXIT_CODE)]
    #[case::child_exit_when_no_report(true, false, EXIT_CODE)]
    #[case::leader_exit_while_party_remains(true, true, EARLY_EXIT_CODE)]
    fn passes_a_private_pipe_to_the_child_and_preserves_exit(
        #[case] use_exit_pipe: bool,
        #[case] report_early: bool,
        #[case] expected_exit: u32,
    ) {
        let mut command = Command::new(std::env::current_exe().expect("the owned test program"));
        command
            .args([
                "--exact",
                "windows::command_party::tests::protected_party_process",
                "--ignored",
                "--nocapture",
            ])
            .env_remove(PIPE_VARIABLE)
            .env_remove(EXIT_PIPE_VARIABLE)
            .env_remove(REPORT_EARLY_VARIABLE)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if use_exit_pipe {
            command.env(EXIT_PIPE_VARIABLE, "1");
        }
        if report_early {
            command.env(REPORT_EARLY_VARIABLE, "1");
        }
        let mut bootstrap = command.spawn().expect("the bootstrap starts");
        let bootstrap_process = pin_process_for_inspection(bootstrap.id())
            .expect("inspect the bootstrap")
            .expect("the bootstrap is live");
        let mut input = bootstrap.stdin.take();
        let output = BufReader::new(bootstrap.stdout.take().expect("the private output pipe"));
        let mut lines = output.lines();
        let child = lines.find_map(|line| {
            let line = line.expect("read the owned child output");
            let (_, id) = line.split_once("party ready ")?;
            id.trim().parse::<u32>().ok()
        });
        let inspection = child.map(|child| {
            let pinned = pin_process_for_inspection(child)
                .expect("the monitor may inspect the child")
                .expect("the child is live");
            let arguments = read_process_arguments(&pinned).expect("read the child arguments");
            let token = unprivileged_test_token().expect("copy the test token without privileges");
            // SAFETY: the restricted token comes from this test's own primary token and stays
            // live through the call. This thread reverts the impersonation after the checks.
            let impersonated = unsafe { ImpersonateLoggedOnUser(token.as_raw_handle()) };
            assert_ne!(
                impersonated,
                FALSE,
                "use the unprivileged test token: {}",
                io::Error::last_os_error()
            );
            let denied = [bootstrap.id(), child].map(|id| {
                [
                    PROCESS_CREATE_PROCESS,
                    PROCESS_DUP_HANDLE,
                    PROCESS_VM_READ,
                    PROCESS_VM_WRITE,
                    WRITE_DAC,
                ]
                .map(|access| {
                    open_process(id, access)
                        .map(drop)
                        .map_err(|error| error.raw_os_error())
                })
            });
            let can_query = pin_process_for_inspection(child);
            // SAFETY: only this test thread is impersonating the test token.
            let reverted = unsafe { RevertToSelf() };
            assert_ne!(reverted, FALSE, "restore the test thread's token");
            assert!(
                can_query
                    .expect("the monitor's inspection works without privileges")
                    .is_some()
            );
            (pinned, arguments, denied)
        });
        if report_early {
            writeln!(input.as_mut().expect("the input pipe"), "report")
                .expect("request the early report");
        } else {
            drop(input.take());
        }
        let bootstrap_exited = bootstrap_process
            .wait_for_exit(Duration::from_secs(5))
            .expect("wait for the launcher");
        let (child, arguments, denied) = inspection.expect("the restarted child held the key");
        let child_running = !child
            .wait_for_exit(Duration::ZERO)
            .expect("poll the protected child");
        drop(input);
        assert!(
            bootstrap_exited,
            "the bootstrap did not report the selected exit"
        );
        assert_eq!(child_running, report_early);
        assert!(
            child
                .wait_for_exit(Duration::from_secs(5))
                .expect("wait after closing the pipe")
        );
        let status = bootstrap.wait().expect("the bootstrap exit was reported");
        let arguments = arguments.expect("the child's arguments are readable");
        assert!(
            arguments
                .iter()
                .all(|argument| !argument.contains("arbitrary local pipe fixture"))
        );
        assert_eq!(
            denied,
            [[Err(Some(ERROR_ACCESS_DENIED.cast_signed())); 5]; 2]
        );
        assert_eq!(status.code().map(i32::cast_unsigned), Some(expected_exit));
    }
}
