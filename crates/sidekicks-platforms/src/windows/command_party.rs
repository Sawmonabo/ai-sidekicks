//! A restarted command party keeps its inherited console and streams. Its private key crosses the
//! start on one anonymous pipe read handle and is cleared from the bootstrap before the wait.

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
    FALSE, GetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    TRUE, WAIT_OBJECT_0,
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

const STANDARD_HANDLES: [STD_HANDLE; 3] = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];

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
/// the handle only. Returns on failure, otherwise exits with the restarted party's exit code.
pub fn restart_with_secret(
    program: &Path,
    arguments: &[OsString],
    secret_variable: &str,
    secret: SecretBox<[u8]>,
    monitor: Option<&OsStr>,
) -> io::Error {
    // A console Ctrl+C already reaches the restarted party in the same console. Keep the
    // bootstrap waiting so it relays the child's exit code, including a 32-bit code.
    // SAFETY: this reads the current process's console code page, or 0 without a console.
    let has_console = unsafe { GetConsoleCP() } != 0;
    // SAFETY: the handler observes only the event code and is not inherited by the child.
    if has_console && unsafe { SetConsoleCtrlHandler(Some(handle_ctrl_c), TRUE) } == FALSE {
        return io::Error::last_os_error();
    }
    let waited = start_and_wait(
        program,
        arguments,
        secret_variable,
        secret,
        monitor,
        has_console,
    );
    // SAFETY: the handler is the one installed above.
    if has_console && unsafe { SetConsoleCtrlHandler(Some(handle_ctrl_c), FALSE) } == FALSE {
        return io::Error::last_os_error();
    }
    match waited {
        Ok(status) => exit_with_child_status(status),
        Err(error) => error,
    }
}

unsafe extern "system" fn handle_ctrl_c(event: u32) -> i32 {
    i32::from(event == CTRL_C_EVENT)
}

fn start_and_wait(
    program: &Path,
    arguments: &[OsString],
    secret_variable: &str,
    secret: SecretBox<[u8]>,
    monitor: Option<&OsStr>,
    has_console: bool,
) -> io::Result<ExitStatus> {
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
    let process = {
        let pipe = private_pipe(secret)?;
        let mut variables: Vec<_> = std::env::vars_os().collect();
        variables.push((
            secret_variable.into(),
            pipe.as_raw_handle().addr().to_string().into(),
        ));
        let environment = compose_environment_block(&variables)?;
        let [input, output, errors] = {
            let [input, output, errors] = STANDARD_HANDLES;
            [
                duplicate_standard(input)?,
                duplicate_standard(output)?,
                duplicate_standard(errors)?,
            ]
        };
        let streams = [input.as_handle(), output.as_handle(), errors.as_handle()];
        let inherited = [pipe.as_handle(), streams[0], streams[1], streams[2]];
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
    // SAFETY: this call waits on the live handle of the restarted process.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    read_exit_code(process.as_handle()).map(ExitStatus::from_raw)
}

/// Reads a key already buffered in the inherited anonymous pipe and closes it. Rejects standard
/// handles, missing or non-inherited handles, and messages outside the bounded handoff.
pub fn take_inherited_secret(descriptor: &OsStr) -> io::Result<SecretBox<[u8]>> {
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
    // owns it in this process. Clear inheritance before returning the key to the caller.
    let reader = File::from(unsafe { OwnedHandle::from_raw_handle(raw) });
    // SAFETY: the reader is open and the call only clears its inherit flag.
    if unsafe { SetHandleInformation(raw, HANDLE_FLAG_INHERIT, 0) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    let mut available = 0;
    // SAFETY: no data buffer is requested. The call writes the live size variable.
    if unsafe {
        PeekNamedPipe(
            raw,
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
    (&reader).read_exact(secret.expose_secret_mut())?;
    Ok(secret)
}

fn private_pipe(secret: SecretBox<[u8]>) -> io::Result<OwnedHandle> {
    if !(1..=SECRET_LIMIT).contains(&secret.expose_secret().len()) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid command party key length",
        ));
    }
    // CreatePipe opens both ends of one local, one-way instance. Restrict those opens to the
    // owner and retain its read end exclusively; only that end can receive the buffered key.
    let descriptor = UserOnlyDescriptor::from_sddl("D:P(A;;FRFW;;;OW)")?;
    let security = security_attributes(&descriptor);
    let (mut reader, mut writer) = (ptr::null_mut(), ptr::null_mut());
    let capacity = u32::try_from(SECRET_LIMIT).expect("the secret bound fits a u32");
    // SAFETY: the attributes and both output pointers stay live across this call.
    if unsafe { CreatePipe(&raw mut reader, &raw mut writer, &security, capacity) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe returned two new handles that no object owns yet.
    let (reader, mut writer) = unsafe {
        (
            OwnedHandle::from_raw_handle(reader),
            File::from(OwnedHandle::from_raw_handle(writer)),
        )
    };
    writer.write_all(secret.expose_secret())?;
    drop(secret);
    drop(writer);
    duplicate_inheritable(reader.as_handle())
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

    use windows_sys::Win32::Storage::FileSystem::WRITE_DAC;
    use windows_sys::Win32::System::Threading::{
        PROCESS_CREATE_PROCESS, PROCESS_DUP_HANDLE, PROCESS_VM_READ, PROCESS_VM_WRITE,
    };

    use super::*;
    use crate::pin_process_for_inspection;
    use crate::windows::pinned_process::open_process;
    use crate::windows::process_start::read_process_arguments;

    const PIPE_VARIABLE: &str = "SIDEKICKS_TEST_COMMAND_PARTY_PIPE";
    const PROBE: &[u8] = b"arbitrary local pipe fixture";
    const EXIT_CODE: u32 = 0xc000_0023;

    #[test]
    #[ignore = "run only as the child of the inherited pipe test"]
    fn protected_party_process() {
        if let Some(descriptor) = std::env::var_os(PIPE_VARIABLE) {
            assert_eq!(
                take_inherited_secret(&descriptor)
                    .expect("the pipe was inherited")
                    .expose_secret(),
                PROBE
            );
            assert!(
                std::env::vars_os().all(|(_, value)| value.as_encoded_bytes() != PROBE),
                "the fixture bytes are not an environment variable"
            );
            assert!(
                take_inherited_secret(&descriptor).is_err(),
                "the key handle is closed"
            );
            #[expect(
                clippy::print_stdout,
                reason = "the parent waits for the child process id"
            )]
            {
                println!("party ready {}", std::process::id());
            }
            io::stdout()
                .flush()
                .expect("the starting notice was flushed");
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
        );
        panic!("the bootstrap failed to restart: {error}");
    }

    #[test]
    fn passes_a_private_pipe_to_the_child_and_preserves_its_exit() {
        let mut bootstrap = Command::new(std::env::current_exe().expect("the owned test program"))
            .args([
                "--exact",
                "windows::command_party::tests::protected_party_process",
                "--ignored",
                "--nocapture",
            ])
            .env_remove(PIPE_VARIABLE)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the bootstrap starts");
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
            let denied = [
                PROCESS_CREATE_PROCESS,
                PROCESS_DUP_HANDLE,
                PROCESS_VM_READ,
                PROCESS_VM_WRITE,
                WRITE_DAC,
            ]
            .map(|access| {
                open_process(child, access)
                    .is_err_and(|error| error.kind() == ErrorKind::PermissionDenied)
            });
            (arguments, denied)
        });
        drop(bootstrap.stdin.take());
        let status = bootstrap
            .wait()
            .expect("the bootstrap exits with the child");
        let (arguments, denied) = inspection.expect("the restarted child held the key");
        let arguments = arguments.expect("the child's arguments are readable");
        assert!(
            arguments
                .iter()
                .all(|argument| !argument.contains("arbitrary local pipe fixture"))
        );
        assert_eq!(denied, [true; 5]);
        assert_eq!(status.code().map(i32::cast_unsigned), Some(EXIT_CODE));
    }
}
