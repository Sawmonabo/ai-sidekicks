//! All operating-system code behind one interface the other crates call: the interface's shared
//! types, a module per platform supplying the running system's implementation (`macos`, `linux`,
//! `windows`, and `posix` for what the first two share), the `memory` module, which reads the
//! installed memory on every system, the `path` module, which reads a path by either system's rules
//! on every system, and the `wsl` module for distribution paths and the local channels to
//! Linux processes.
#![expect(
    unsafe_code,
    reason = "mapping an exclusive temporary file snapshot, the terminal's window size, \
              queued-byte counts (`FIONREAD`, on Linux on the \
              program's side `TIOCGPTPEER` opens), signal request (`TIOCSIG`), console, console \
              input count (`GetNumberOfConsoleInputEvents`) and library-search calls, the shell \
              start's signal and console-handler calls, the parent check a Linux `Command` child \
              runs in `pre_exec`, a Linux lasting child's `setsid` and `prctl` in `pre_exec`, a \
              lasting child's and a session child's `posix_spawn` on macOS and a terminal's on \
              macOS and Linux (its attributes, file actions and reap), the `shell` mode's \
              `TIOCSCTTY`, a Linux session child's `setsid` in `pre_exec`, the stop of a \
              pinned process (Linux's `pidfd_send_signal`, macOS's exit filter, descendant list \
              and audit-token signal, Windows' `OpenProcess`, `GetProcessTimes`, \
              `WaitForSingleObject`, `TerminateProcess` and its job's open, check and end), a \
              lasting child's start on Windows (`CreateProcessW` with its attribute list, its \
              job's creation and access list, the handles it inherits and the wait for its exit), \
              the user-namespace check's and the scratch volume's `unshare` and map writes, the \
              scratch volume's `mount`, the boot id's `sysctl`, the \
              Windows host-name, free-room, volume-root (`GetVolumePathNameW`, `GetDriveTypeW`) \
              and file-information calls, Linux directory handles (`name_to_handle_at`), \
              Linux file and directory ACL reads (`fgetxattr`), \
              non-replacing renames on Linux (`renameat2`) and \
              macOS (`renameatx_np`), file moves and removal on Windows (`MoveFileExW`, \
              `SetFileInformationByHandle`), reading and assigning a Windows junction on held \
              handles (`DeviceIoControl`), the opening \
              of an address (macOS's \
              `LSOpenCFURLRef`, Windows' `CoInitializeEx`, `ShellExecuteExW` and \
              `CoUninitialize`), the read of whether a browser reaches its person (macOS's \
              `SessionGetInfo`, Windows' `GetProcessWindowStation` and \
              `GetUserObjectInformationW`), the caller \
              reads (Linux's peer process descriptor and `pidfd_open`, macOS's audit token, \
              checked process reads and responsible-process reads), macOS's code-signature checks, \
              the start as its own responsible process (its thread count, its program's path, its \
              marker's removal from the environment and the disclaiming exec), the socket pair a \
              shell's start is confirmed over, macOS's `proc_pid_rusage`, which a process's peak \
              memory and the measurement tests' footprint share, Windows' `OpenProcess` and \
              `K32GetProcessMemoryInfo`, the calling thread's processor time (`GetThreadTimes`), \
              the available-memory reads (macOS's `mach_host_self` and \
              `host_statistics64`, Windows' `GlobalMemoryStatusEx`), macOS's process list \
              (`proc_listpids`) and process start read (`sysctl` of `KERN_PROCARGS2`), its \
              descriptor path read (`fcntl` of `F_GETPATH`), an inherited bootstrap pipe's \
              secure duplication (`fcntl`, `from_raw_fd`), a command \
              wrapper's read of its standard input's window size (`TIOCGWINSZ`), a released \
              terminal's wait for its program (`waitid`, and its exit event's registration), \
              mimalloc's `mi_collect`, tree-sitter's `set_allocator`, and the power notifications \
              and wall-clock timers of macOS and Windows, NWPathMonitor on macOS and \
              GetBestRoute2 on Windows are C interfaces, and tokio's watch of \
              the Linux timer's, the terminal poller's and macOS's folder and file watch queue's \
              descriptors trusts each to stay open while it watches, and the Windows Ctrl-C \
              ending's `ExitProcess`, the user's locale reads (Windows' `GetLocaleInfoEx`, macOS's \
              `CFDateFormatterCreateDateFormatFromTemplate`), a process's user read from its token \
              (`OpenProcess`, `OpenProcessToken`, `GetTokenInformation`, `EqualSid`, \
              `ConvertSidToStringSidW`), the named pipe's server read \
              (`GetNamedPipeServerProcessId`), a Windows AF_UNIX socket's peer read (`WSAIoctl` of \
              `SIO_AF_UNIX_GETPEERPID`) and the mark that lets `async-io` drive it (`IoSafe`), the \
              Windows TCP table (`GetExtendedTcpTable`), its exclusive address (`setsockopt` of \
              `SO_EXCLUSIVEADDRUSE`), the \
              run folder's owner and access list (`GetSecurityInfo`, `GetAce`, `IsWellKnownSid`), \
              Windows' path reads of an open file or folder (`GetFinalPathNameByHandleW`), \
              macOS's trash read (`NSFileManager`'s \
              `getRelationship:ofDirectory:inDomain:toItemAtURL:error:`) and Windows' Recycle Bin \
              listing (`CoInitializeEx`, `SHGetKnownFolderItem`, its items' enumeration and \
              file-system names, `CoTaskMemFree`, `CoUninitialize`), macOS's volume reads \
              (`statfs`'s mount point and `getattrlist`'s volume UUID), access list removal \
              (`filesec_init`, `filesec_set_property`, `fchmodx_np`, `filesec_free`) and access \
              list read (`acl_get_fd_np`, `acl_get_entry` and its entry reads, `acl_free`, \
              `mbr_uid_to_uuid`), the Windows user folder's \
              make with its security descriptor (`CreateDirectoryW`) and its hidden mark \
              (`SetFileInformationByHandle`), \
              a Windows child's output read at its exit (`CancelIoEx`, `PeekNamedPipe`), the \
              daemon's process containment (Windows' kill-on-close job through `CreateJobObjectW`, \
              `SetInformationJobObject` and `AssignProcessToJobObject`, and Linux's `poll` of its \
              cgroup's events), the start confirmation's peer checks (`SO_PEERCRED`, and on \
              Windows `GetNamedPipeClientProcessId`), the Windows stop request's hidden window \
              (`RegisterClassExW`, `CreateWindowExW` and its message loop), the service mutex, \
              Task Scheduler and toast history, Windows' binary \
              standard streams (`_setmode`), macOS's input-wait reads (`proc_pidinfo`'s thread and \
              work-loop lists and BSD information, `proc_pidfdinfo`, `proc_piddynkqueueinfo`), the \
              Linux input-wait test's page mapping (`mmap`, `munmap`) and macOS's user temp folder \
              (`confstr`) and the wake helper's power-event calls (`IOPMSchedulePowerEvent`, \
              `IOPMCancelScheduledPowerEvent`), its cast of the queue's listing \
              (`IOPMCopyScheduledPowerEvents`), its socket peer read (`getpeereid`) and its login \
              items read (`statusForLegacyURL`), and the pipe child's start (macOS's descriptor \
              move above its placements, Windows' `CreateProcessW` with its handle list and its \
              pipes' security attributes), macOS's listening-socket records and working-folder \
              read (`proc_pidfdinfo`, `proc_pidinfo`), and Windows' private terminal input \
              (`ReadConsoleW`, `FlushConsoleInputBuffer`) are C interfaces too"
)]

mod address_opening;
mod atomic_write;
mod base_environment;
mod bash_start;
mod c_string_array;
mod caller_process;
mod child_command;
mod child_tree;
mod clone_refusal;
mod code_signature;
mod credential_store;
mod desktop_banners;
mod entry_identity;
mod environment_value_limits;
mod executable_search;
mod file_facts;
mod file_snapshot;
mod file_watch;
#[cfg(any(test, feature = "test-support"))]
mod footprint;
#[cfg(any(test, feature = "test-support"))]
pub mod hang_up;
mod held_file;
mod held_folder;
mod hidden_entry;
mod input_wait;
mod installed_browser;
mod keep_awake;
mod lasting_child;
#[cfg(target_os = "linux")]
mod linux;
mod listening_socket;
mod machine_name;
#[cfg(target_os = "macos")]
mod macos;
mod managed_preference;
mod memory;
mod network_route;
mod network_watch;
mod own_root;
mod path;
mod pinned_process;
mod pipe_child;
mod pipe_reader;
#[cfg(unix)]
mod posix;
mod powershell_literal;
mod process;
mod program_install_folders;
mod program_link;
mod program_start;
mod recreate_link;
mod regular_file_open;
mod regular_write;
mod relayed_terminal;
mod run_folder;
mod running_program;
pub mod sandbox_programs;
#[cfg(any(test, feature = "test-support"))]
mod scratch_volume;
pub mod service;
mod service_registration;
mod session_child;
mod shell_folder_start;
mod shell_line_command;
mod shell_start;
mod sign_in_move;
mod socket;
mod spawner;
#[cfg(any(test, feature = "test-support"))]
mod stand_in_keychain;
#[cfg(any(test, feature = "test-support"))]
mod stand_in_program;
mod standard_streams;
#[cfg(any(test, feature = "test-support"))]
mod stop_refusing_child;
mod system_error;
mod system_folder;
mod system_locale;
mod terminal;
#[cfg(any(test, feature = "test-support"))]
mod test_program;
mod tool_memory_cap;
#[cfg(not(target_os = "linux"))]
mod user_namespace;
mod volume;
mod wake_helper;
mod wake_watch;
mod wall_clock;
mod watch;
mod windowless_app;
#[cfg(target_os = "windows")]
mod windows;
pub mod wsl;

pub use address_opening::{NO_BROWSER_OPENER, can_open_browser, can_open_browser_here};
pub use atomic_write::{
    AtomicWriteError, ConditionalWrite, LeftoverSweep, MAX_ATOMIC_FILE_NAME_BYTES,
    PublishedAddress, RunFile, RunFilePublication, atomic_write_target_of, create_file_atomically,
    remove_atomic_write_leftovers, replace_file_atomically, replace_file_atomically_without_flush,
    write_file_atomically_while,
};
pub use base_environment::{
    BaseEnvironmentSource, LoginEnvironment, LoginEnvironmentSender, base_environment_source,
};
pub use bash_start::{BashStart, BashStartInput, start_bash};
pub use c_string_array::null_terminated_pointers;
#[cfg(not(target_os = "macos"))]
pub use caller_process::read_responsible_process;
pub use caller_process::{ParentProcess, ResponsibleProcess, unix_domain_listener_process};
#[cfg(not(target_os = "linux"))]
pub use child_command::leave_daemon_scope;
pub use child_command::{
    ChildEnd, ChildExit, exit_code_from_status, prepare_windowless_command, read_child_exit,
};
pub use child_tree::{
    ChildTree, ChildTreeOutput, ChildTreeOutputError, ask_child_tree_to_stop, end_child_tree,
    read_bounded_to_end, read_stderr_left_at_exit, read_stdout_left_at_exit, start_child_tree,
};
pub use clone_refusal::CloneRefusal;
#[cfg(not(target_os = "macos"))]
pub use code_signature::DesktopClientRequirement;
pub use code_signature::{CodeSignatureError, SignatureCheck};
#[cfg(any(test, feature = "test-support"))]
pub use credential_store::blocking::BlockingCredentialStore;
pub use credential_store::seal::{CredentialSeal, SealFailure, SealHeader, SealKey};
pub use credential_store::{
    CredentialStore, CredentialStoreError, KEYCHAIN_CALL_TIMEOUT, SecretStoreOffer, StoreAccount,
    StoreOpener, secret_store_offer,
};
pub use entry_identity::{DirectoryIdentity, EntryIdentity, IdentifiedEntry, NotAnEntryIdentity};
pub use environment_value_limits::EnvironmentValueLimits;
pub use executable_search::{
    find_executables, is_native_command_path, is_path_command, user_programs_folder,
    visit_command_links,
};
pub use file_facts::{FILE_CHANGE_TIMES_MAY_MISS_WRITES, FileFacts, retain_file_attributes};
pub use file_snapshot::MappedFileSnapshot;
pub use file_watch::{
    DOES_WATCH_OUTLIVE_TREE_MOVE, WATCHES_TREES, file_change_clock_now, inotify_watch_ceiling,
};
#[cfg(any(test, feature = "test-support"))]
pub use footprint::ProcessFootprint;
pub use held_file::{HeldTemporary, PrivateFileLock, is_held};
pub use held_folder::{HeldFolder, HeldFolderPlace};
pub use hidden_entry::is_hidden_entry;
#[cfg(any(test, feature = "test-support"))]
pub use input_wait::SELECT_READER_SCRIPT;
pub use input_wait::{
    FIRST_FULL_INPUT_WAIT_GAP, FULL_INPUT_WAIT_WINDOW, FULL_INPUT_WAITS_PER_WINDOW, InputTerminal,
    InputWaitReading, cheap_input_check_delay,
};
pub use installed_browser::{
    BrowserLaunchIssue, browser_launch_issue, browser_uses_editing_commands,
    find_installed_browser, headless_browser_distribution,
};
pub use keep_awake::{KeepAwakeHold, KeepAwakePurpose, KeepAwakeRefused};
pub use lasting_child::{LastingChild, LastingCommand};
#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
pub use linux::SHELL_FOLDER_PROBES;
#[cfg(target_os = "linux")]
pub use linux::address_opening::open_address;
#[cfg(target_os = "linux")]
pub use linux::caller_process::{read_peer_process, read_program_path};
#[cfg(target_os = "linux")]
pub use linux::descriptor_path::read_descriptor_path;
#[cfg(target_os = "linux")]
pub use linux::input_wait::{may_wait_for_input, read_input_wait};
#[cfg(target_os = "linux")]
pub use linux::listening_sockets::read_listening_sockets;
#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
pub use linux::memory::process_footprint;
#[cfg(target_os = "linux")]
pub use linux::memory::{
    available_memory, read_process_peak_bytes, turn_off_transparent_huge_pages,
};
#[cfg(target_os = "linux")]
pub use linux::mount_info::find_process_mount;
#[cfg(target_os = "linux")]
pub use linux::pinned_process::{PinnedProcess, pin_child_process, pin_running_process};
#[cfg(target_os = "linux")]
pub use linux::pipe_child::start_pipe_child;
#[cfg(target_os = "linux")]
pub use linux::power_source::PowerSourceWatch;
#[cfg(target_os = "linux")]
pub use linux::process_start::read_process_start;
#[cfg(target_os = "linux")]
pub use linux::processes::{list_user_process_ids, read_process_working_folder};
#[cfg(target_os = "linux")]
pub use linux::read_command_argument_limit;
#[cfg(target_os = "linux")]
pub use linux::read_environment_value_limits;
#[cfg(target_os = "linux")]
pub(crate) use linux::running_program::is_program_path_marked_replaced;
#[cfg(target_os = "linux")]
pub use linux::session_child::{SessionChild, start_session_child};
#[cfg(target_os = "linux")]
pub use linux::user_namespace::can_create_user_namespace;
#[cfg(target_os = "linux")]
pub use linux::user_scope::leave_daemon_scope;
#[cfg(target_os = "linux")]
pub use linux::volume::read_volume;
#[cfg(target_os = "linux")]
pub use linux::wake_helper::{WakeHelper, WakeRegistration, wake_helper};
#[cfg(target_os = "linux")]
pub use linux::windowless_app::launch_app_windowless;
#[cfg(target_os = "linux")]
pub use linux::{SHOULD_MEMORY_MAP_READS, machine_name, windows_drive_mounts};
#[cfg(target_os = "linux")]
pub use linux::{wake_watch::WakeWatch, wall_clock_timer::WallClockTimer};
pub use listening_socket::{ListeningSocket, bind_localhost};
pub use machine_name::MachineNameError;
#[cfg(all(target_os = "macos", any(test, feature = "test-support")))]
pub use macos::SHELL_FOLDER_PROBES;
#[cfg(target_os = "macos")]
pub use macos::address_opening::open_address;
#[cfg(target_os = "macos")]
pub use macos::caller_process::{read_peer_process, read_program_path, read_responsible_process};
#[cfg(target_os = "macos")]
pub use macos::code_signature::DesktopClientRequirement;
#[cfg(target_os = "macos")]
pub use macos::descriptor_path::read_descriptor_path;
#[cfg(target_os = "macos")]
pub use macos::input_wait::{may_wait_for_input, read_input_wait};
#[cfg(target_os = "macos")]
pub use macos::listening_sockets::read_listening_sockets;
#[cfg(target_os = "macos")]
pub use macos::managed_preference::read_managed_preference;
#[cfg(all(target_os = "macos", any(test, feature = "test-support")))]
pub use macos::memory::process_footprint;
#[cfg(target_os = "macos")]
pub use macos::memory::{
    available_memory, read_process_peak_bytes, turn_off_transparent_huge_pages,
};
#[cfg(target_os = "macos")]
pub(crate) use macos::network_watch::NetworkEvents;
#[cfg(target_os = "macos")]
pub use macos::pinned_process::{PinnedProcess, pin_child_process, pin_running_process};
#[cfg(target_os = "macos")]
pub use macos::pipe_child::start_pipe_child;
#[cfg(target_os = "macos")]
pub use macos::power_source::PowerSourceWatch;
#[cfg(target_os = "macos")]
pub use macos::process_start::read_process_start;
#[cfg(target_os = "macos")]
pub use macos::processes::{list_user_process_ids, read_process_working_folder};
#[cfg(target_os = "macos")]
pub use macos::read_command_argument_limit;
#[cfg(target_os = "macos")]
pub use macos::read_environment_value_limits;
#[cfg(target_os = "macos")]
pub use macos::responsibility::become_own_root;
#[cfg(target_os = "macos")]
pub use macos::service_registration::{
    LoginAgentSelection, ServiceRegistration, service_registration,
};
#[cfg(target_os = "macos")]
pub use macos::session_child::{SessionChild, start_session_child};
#[cfg(target_os = "macos")]
pub use macos::sign_in_move::{SignInMove, SignInTransfer, sign_in_move};
#[cfg(target_os = "macos")]
pub use macos::volume::read_volume;
#[cfg(target_os = "macos")]
pub use macos::wake_helper::{
    WAKE_HELPER_SOCKET_PATH,
    program::{PowerEvents, SystemPowerEvents, WakeBookings, answer_wake_connection},
};
#[cfg(target_os = "macos")]
pub use macos::wake_helper::{WakeHelper, wake_helper};
#[cfg(target_os = "macos")]
pub use macos::windowless_app::launch_app_windowless;
#[cfg(target_os = "macos")]
pub use macos::{SHOULD_MEMORY_MAP_READS, machine_name, windows_drive_mounts};
#[cfg(target_os = "macos")]
pub use macos::{wake_watch::WakeWatch, wall_clock_timer::WallClockTimer};
#[cfg(not(target_os = "macos"))]
pub use managed_preference::read_managed_preference;
pub use memory::physical_memory;
#[cfg(not(target_os = "macos"))]
pub(crate) use network_route::NetworkEvents;
pub use network_route::{has_network_route, is_no_route, wait_for_network_address};
pub use network_watch::{NetworkAddress, NetworkPathStatus, NetworkReading, NetworkWatch};
pub use own_root::OwnRootError;
#[cfg(not(target_os = "macos"))]
pub use own_root::become_own_root;
#[cfg(any(test, feature = "test-support"))]
pub use own_root::run_test_as_own_root;
pub use path::program_output::path_from_program_output;
pub use path::relative::relative_path;
pub use path::resolution::{resolve_path, resolve_path_against};
pub use path::rules::{COMMAND_TERMINAL_END_OF_INPUT, PathRules, ShellWordRefused};
pub use pinned_process::{ProcessRecord, SurvivorsEnd, UnendedProcess};
pub use pipe_child::{PipeChild, PipeChildProcess, PipeChildReader, PipeChildWriter};
pub use pipe_reader::async_pipe_reader;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use posix::allocator::{
    GLOBAL_ALLOCATOR, GlobalAllocator, collect_freed_memory, install_tree_sitter_allocator,
};
#[cfg(unix)]
pub use posix::askpass::askpass_listener;
#[cfg(unix)]
pub use posix::child_command::spawn_lasting_child as spawn_isolated_lasting_child;
#[cfg(unix)]
pub use posix::child_command::{
    CAN_LINK_A_SOCKET, CAN_SIGNAL_A_STOP, ask_child_to_stop, is_native_spawn_refusal,
    lasting_child_asked_end, prepare_child_command, spawn_lasting_child, wrap_child_command,
    wrap_group_child_command, wrap_leading_child_command,
};
#[cfg(unix)]
pub use posix::clone_refusal::read_clone_refusal;
#[cfg(unix)]
pub use posix::command_wrapper::{
    EXECUTOR_STOPS_RELAYED_COMMAND_TREE, ShellConsole, USES_COMMAND_GROUPS,
    WRAPS_RELAYED_LOGIN_SHELLS_AS_NON_LOGIN, blocking_terminal_master, command_party_monitor,
    end_as_child_ended, end_by_stop_signal, exec_command, handle_wrapper_signals, name_program,
    protect_command_party, restart_with_secret, run_command_console_helper, run_foreground_job,
    signal_command_group, start_in_own_group, stop_signal_number, take_inherited_secret,
};
#[cfg(unix)]
pub use posix::ctrl_c::{CtrlCListener, ctrl_c, end_as_ctrl_c, wait_through_ctrl_c};
#[cfg(unix)]
pub use posix::current_user::{current_user_id, current_user_name};
#[cfg(unix)]
pub use posix::disk::{
    flush_file, flush_folder, flush_open_file, is_on_network_file_system, read_exact_at,
    sqlite_temporary_folder, volume_free_bytes,
};
#[cfg(unix)]
pub use posix::entry_identity::{entry_identity, open_file_identity};
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::error_codes::is_illegal_byte_sequence;
#[cfg(unix)]
pub use posix::error_codes::{
    is_exclusive_file_rename_unsupported, is_hard_link_unsupported, is_held_file_error,
    is_link_loop, is_link_refusal, is_out_of_open_files, is_resource_busy,
};
#[cfg(unix)]
pub use posix::file_facts::{
    allocated_file_bytes, entry_changed_at, file_facts, file_facts_of, file_mode_from_metadata,
    file_mode_of,
};
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::file_system::DOES_HELD_FILE_REFUSE_RENAME;
#[cfg(unix)]
pub use posix::file_system::is_folder_beneath;
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::file_system::{
    CAN_OPEN_INSIDE_UNREADABLE_FOLDER, UnreadableEntry, UnremovableFile, UnwritableEntry,
    is_superuser, make_unreadable, make_unwritable,
};
#[cfg(unix)]
pub use posix::file_system::{
    create_new_file, file_mode, has_file_mode, make_file_link, make_folder_link, open_regular_file,
    remove_link, remove_regular_file, remove_tree, rename_replacing, rename_without_replacing,
};
#[cfg(unix)]
pub use posix::hidden_input::HiddenInput;
#[cfg(unix)]
pub use posix::login_shell::{
    PRIVATE_HOME_VARIABLES, isolated_service_environment, login_shell, name_as_login_shell,
};
#[cfg(unix)]
pub use posix::loopback_listener::{NEEDS_LOOPBACK_HOLDER_PROBE, bind_loopback_listener};
#[cfg(unix)]
pub use posix::null_device::NULL_DEVICE_PATH;
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::os_text::non_unicode_name;
#[cfg(unix)]
pub use posix::os_text::{os_text_bytes, os_text_stable_bytes};
#[cfg(unix)]
pub use posix::private_folder::{
    create_missing_private_folders, create_new_private_folder, create_private_folder,
};
#[cfg(unix)]
pub use posix::process::exit::wait_for_exit;
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::process::inspection::this_process;
#[cfg(unix)]
pub use posix::process::inspection::{
    pin_live_process, pin_process_for_inspection, read_parent_process, read_process_arguments,
};
#[cfg(unix)]
pub use posix::real_path::real_path;
#[cfg(unix)]
pub use posix::relayed_terminal::run_relayed_terminal;
#[cfg(unix)]
pub use posix::run_folder::{
    RUN_FOLDER_FILE_MODE, check_private_run_folder, create_private_run_folder, daemon_run_folder,
    session_runtime_folder,
};
#[cfg(unix)]
pub use posix::secret_pipe::{SecretPipe, secret_pipe};
#[cfg(unix)]
pub use posix::shell_folder_start::shell_folder_start;
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::shell_start::{
    DOES_PARENT_DEATH_FOLLOW_STARTING_THREAD, DOES_POSIX_SHELL_LACK_BUILTIN,
    run_shell_start_stand_in,
};
#[cfg(unix)]
pub use posix::shell_start::{
    LOGIN_SHELL_ARGUMENTS, POSIX_SHELL, default_shell, default_shell as default_terminal_shell,
    run_shell_start, shell_integration_arguments, suppress_shell_profile,
};
#[cfg(unix)]
pub use posix::shell_start_confirmation::{ShellLaunchWriter, ShellStartConfirmation};
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::terminal::inner::CAN_START_AN_INNER_TERMINAL;
#[cfg(unix)]
pub use posix::terminal::inner::start_inner_terminal;
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::terminal::pty::run_terminal_taking_stand_in;
#[cfg(unix)]
pub use posix::terminal::pty::{Pty, start_terminal};
pub use relayed_terminal::{
    RelayedInputWait, RelayedTerminalCommand, RelayedTerminalObserver, RelayedTerminalReading,
    RelayedTerminalStop, TerminalWrapperRestart,
};
// On Unix only the account dial requires the listener to share our effective UID.
#[cfg(unix)]
pub use posix::socket::connection::{
    UnixDomainStream, connect_account_socket, connect_unix_domain_socket,
    connect_unix_domain_socket as connect_socket,
};
#[cfg(unix)]
pub use posix::socket::link::{read_socket_link, remove_socket_link, replace_socket_link};
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::socket::listener::CAN_BIND_A_SOCKET_LISTENER;
#[cfg(unix)]
pub use posix::socket::listener::bind_socket_listener;
#[cfg(unix)]
pub use posix::socket::path::{
    check_socket_path, check_socket_path as check_unix_domain_socket_path, local_socket_address,
    read_socket_path_entry, read_socket_path_entry as read_unix_domain_socket_path_entry,
    short_socket_folder, short_socket_parent,
};
#[cfg(unix)]
pub use posix::stop_request::{BackupRequest, StopRequest};
#[cfg(unix)]
pub use posix::system_locale::{system_hour_field, system_locale};
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::terminal::DOES_TERMINAL_OUTLIVE_ITS_LEADER;
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::terminal::test_programs::{
    abnormal_exit, echoing_line_reader, input_recorder, interruptible_sleeper, key_stopped_printer,
    launch_printer, waiting_printer,
};
#[cfg(unix)]
pub use posix::terminal::{
    DOES_CONSOLE_COUNT_WAITING_INPUT, DOES_PAUSED_READ_HOLD_INPUT, TerminalWatch, child_process_id,
    end_process_tree, read_console, read_console_waiting_input, read_terminal_master,
    release_terminal, restrict_library_search, run_console_helper, run_terminal_loop,
    send_console_break, send_signal, terminal_ending_route, terminal_signal_route,
    write_console_waiting_input,
};
#[cfg(unix)]
pub use posix::thread_cpu_time::thread_cpu_time;
#[cfg(all(unix, any(test, feature = "test-support")))]
pub use posix::uptime::uptime_line;
#[cfg(unix)]
pub(crate) use posix::volume_folder::create_user_folder_in;
#[cfg(unix)]
pub use posix::volume_folder::is_owned_by_user;
#[cfg(unix)]
pub use posix::xdg_data_folders::XDG_DEFAULT_DATA_FOLDERS;
pub use powershell_literal::quote_powershell_literal;
pub use process::claim::ProcessClaim;
#[cfg(any(test, feature = "test-support"))]
pub use process::containment::CAN_TAKE_IN_ORPHANS;
#[cfg(feature = "crash-handler")]
pub use process::containment::attach_monitor_handler;
pub use process::containment::{
    ShellContainment, TakenInOrphans, contain_daemon_descendants, end_leftover_shell_containments,
    reap_taken_in_orphans_except, stable_working_folder, take_in_orphans,
};
pub use process::identity::{pin_identified_process, process_identity};
pub use process::start::{ProcessStart, VerifiedHelperArguments, read_verified_helper_arguments};
pub use process::tree::{ProcessChildren, ProcessTable, ProcessUsage, end_processes};
pub use program_install_folders::{ProgramFolder, program_install_folders};
pub use program_link::{ProgramLinkError, link_program};
pub use program_start::{ProgramStart, program_start};
pub use recreate_link::recreate_link;
pub use regular_file_open::{RegularFileOpen, ReplacementMode, check_isolated_file, is_path_gone};
pub use regular_write::{
    CopyAccess, RegularFileChange, StageSelection, is_regular_write_stage,
    is_regular_write_stage_path, replace_regular_file_while,
};
pub use run_folder::{
    DaemonInstance, DaemonRunFolder, ISOLATED_HOME_OPTION, ISOLATED_SERVICE_MODE,
    IsolatedDaemonHome, ManualStopSource, RunFolderRefused, askpass_socket_path,
};
#[cfg(not(target_os = "linux"))]
pub(crate) use running_program::replaced_mark::is_program_path_marked_replaced;
pub use running_program::{
    IS_MUSL_BUILD, RUNNING_ARCH, RunningProgramPath, read_running_program_path,
};
#[cfg(any(test, feature = "test-support"))]
pub use scratch_volume::{ScratchVolume, scratch_volume};
#[cfg(not(target_os = "macos"))]
pub use service_registration::{LoginAgentSelection, ServiceRegistration, service_registration};
pub use service_registration::{
    LoginService, ServiceInstall, ServiceOwner, ServiceRegistrationError,
    SystemServiceInstallError, SystemServiceKickstart, SystemServiceOwner, SystemServiceState,
};
pub use session_child::SessionCommand;
#[cfg(any(test, feature = "test-support"))]
pub use shell_folder_start::ShellFolderProbe;
pub use shell_folder_start::ShellFolderStart;
pub use shell_line_command::{
    FALLBACK_LINE_SHELLS, LINE_SHELL_PROGRAMS, LineShellProgram, ULTIMATE_FALLBACK_LINE_SHELL,
    command_from_argv, command_shell, shell_line_argv, shell_line_command,
};
pub use shell_start::{DOES_SHELL_MODE_KEEP_ITS_FOLDER, SHELL_START_CONFIRMATION};
pub use shell_start::{ShellLaunchFailure, ShellStart, ShellStartError, shell_prompt_folder};
pub use sign_in_move::{CopyLeftCause, KeychainItemRefusal, KeychainSignIn, SignInMoveError};
#[cfg(not(target_os = "macos"))]
pub use sign_in_move::{SignInMove, SignInTransfer, sign_in_move};
pub use socket::connection::{PinnedUnixDomainStream, found_no_listener};
pub use socket::path::{LocalSocketAddress, SocketPathEntry, SocketPathRefused};
pub use socket::{LocalSocketListener, LocalSocketListenerExt, LocalSocketStream};
pub use spawner::Spawner;
#[cfg(any(test, feature = "test-support"))]
pub use stand_in_keychain::{StandInKeychain, run_keychain_tool_stand_in};
#[cfg(any(test, feature = "test-support"))]
pub use stand_in_program::{
    StandInAnswer, StandInHold, StandInProgram, read_recorded_arguments, write_stand_in_program,
};
pub use standard_streams::set_binary_standard_streams;
#[cfg(any(test, feature = "test-support"))]
pub use stop_refusing_child::StopRefusingChild;
pub use system_error::system_error_text;
pub use system_folder::{
    LinuxSystemFolder, MacosSystemFolder, PerSystem, SystemFolder, SystemFolders,
    WindowsSystemFolder,
};
#[cfg(windows)]
pub use windows::listening_sockets::read_listening_sockets;
// The hour cycle an `HourField` names.
#[cfg(not(target_os = "linux"))]
pub use desktop_banners::DesktopBanners;
pub use desktop_banners::{DesktopBanner, NotificationServer, posted_banners};
pub use icu_locale_core::preferences::extensions::unicode::keywords::HourCycle;
#[cfg(target_os = "linux")]
pub use linux::desktop_banners::DesktopBanners;
pub use system_locale::{HourField, LocaleCategory};
#[cfg(any(test, feature = "test-support"))]
pub use terminal::{AbnormalExit, TestProgram};
pub use terminal::{
    CONSOLE_WAITING_INPUT_ARGUMENT, ConsoleReading, HELPER_PROGRAM_TIME_LIMIT, InnerTerminal,
    ProcessTreeEnd, TerminalDevice, TerminalInputRefusal, TerminalMasterReading, TerminalSignal,
    TerminalSignalRoute, TerminalStart, TerminalWake, TerminalWaker,
};
#[cfg(any(test, feature = "test-support"))]
pub use test_program::{harness_test_name, pass_through_start, terminal_taking_start};
pub use tool_memory_cap::{ToolMemoryCap, limit_tool_memory, tool_memory_cap_enforceable};
#[cfg(not(target_os = "linux"))]
pub use user_namespace::can_create_user_namespace;
#[cfg(not(target_os = "linux"))]
pub use volume::find_process_mount;
pub use volume::{
    NotAVolumeId, Volume, VolumeId, VolumeIdentity, check_mount_path, check_no_nested_mounts,
    contains_location, create_volume_folder, is_volume_user_folder_name, read_volume_identity,
    volume_user_folder_name,
};
#[cfg(not(target_os = "linux"))]
pub use wake_helper::WakeRegistration;
#[cfg(target_os = "macos")]
use wake_helper::message::seconds_since_1970;
pub use wake_helper::message::{UnknownWakeMessage, WakeRefusal, WakeReply, WakeRequest};
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub use wake_helper::{WakeHelper, wake_helper};
pub use wake_helper::{WakeHelperError, WakeHelperStatus};
pub use wake_watch::WakeWatchError;
pub use wall_clock::{WakeTimer, WallClock, WallClockWait};
pub use watch::{FileAppendWatch, FolderArrivalWait, FolderArrivalWatch};
pub use windowless_app::WindowlessLaunch;
#[cfg(target_os = "windows")]
pub use windows::address_opening::open_address;
#[cfg(target_os = "windows")]
pub use windows::allocator::{
    GLOBAL_ALLOCATOR, GlobalAllocator, collect_freed_memory, install_tree_sitter_allocator,
};
#[cfg(target_os = "windows")]
pub use windows::askpass::askpass_listener;
#[cfg(target_os = "windows")]
pub use windows::caller_process::{
    pin_live_process, pin_process_for_inspection, read_parent_process, read_peer_process,
    read_program_path,
};
#[cfg(target_os = "windows")]
pub use windows::child_command::{
    CAN_LINK_A_SOCKET, CAN_SIGNAL_A_STOP, ask_child_to_stop, is_native_spawn_refusal,
    lasting_child_asked_end, prepare_child_command, wrap_child_command, wrap_group_child_command,
    wrap_leading_child_command,
};
#[cfg(target_os = "windows")]
pub use windows::clone_refusal::{CloneVolumeReadFailure, read_clone_refusal};
#[cfg(target_os = "windows")]
pub use windows::command_argument_limit::read_command_argument_limit;
#[cfg(target_os = "windows")]
pub use windows::command_party::{
    command_party_monitor, protect_command_party, restart_with_secret, take_inherited_secret,
};
#[cfg(target_os = "windows")]
pub use windows::command_wait::{
    EXECUTOR_STOPS_RELAYED_COMMAND_TREE, ShellConsole, USES_COMMAND_GROUPS,
    WRAPS_RELAYED_LOGIN_SHELLS_AS_NON_LOGIN, run_command_console_helper, run_relayed_terminal,
};
#[cfg(target_os = "windows")]
pub use windows::command_wrapper::{
    HiddenInput, blocking_terminal_master, end_as_child_ended, end_by_stop_signal, exec_command,
    handle_wrapper_signals, name_program, run_foreground_job, signal_command_group,
    start_in_own_group, stop_signal_number, wait_for_exit,
};
#[cfg(target_os = "windows")]
pub use windows::ctrl_c::{CtrlCListener, ctrl_c, end_as_ctrl_c, wait_through_ctrl_c};
#[cfg(target_os = "windows")]
pub use windows::current_user::{current_user_id, current_user_name};
#[cfg(target_os = "windows")]
pub use windows::descriptor_path::read_descriptor_path;
#[cfg(target_os = "windows")]
pub use windows::disk::{
    FlushFailure, SHOULD_MEMORY_MAP_READS, flush_file, flush_folder, flush_open_file,
    is_on_network_file_system, read_exact_at, sqlite_temporary_folder, volume_free_bytes,
    windows_drive_mounts,
};
#[cfg(target_os = "windows")]
pub use windows::entry_identity::{entry_identity, open_file_identity};
#[cfg(target_os = "windows")]
pub use windows::environment_value_limits::read_environment_value_limits;
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::error_codes::is_illegal_byte_sequence;
#[cfg(target_os = "windows")]
pub use windows::error_codes::{
    is_exclusive_file_rename_unsupported, is_hard_link_unsupported, is_held_file_error,
    is_link_loop, is_link_refusal, is_out_of_open_files, is_resource_busy,
};
#[cfg(target_os = "windows")]
pub use windows::file_facts::{
    allocated_file_bytes, entry_changed_at, file_facts, file_facts_of, file_mode_from_metadata,
    file_mode_of,
};
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::file_system::DOES_HELD_FILE_REFUSE_RENAME;
#[cfg(target_os = "windows")]
pub use windows::file_system::is_folder_beneath;
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::file_system::{
    CAN_OPEN_INSIDE_UNREADABLE_FOLDER, UnreadableEntry, UnremovableFile, UnwritableEntry,
    is_superuser, make_unreadable, make_unwritable,
};
#[cfg(target_os = "windows")]
pub use windows::file_system::{
    create_new_file, file_mode, has_file_mode, make_file_link, make_folder_link, open_regular_file,
    remove_link, remove_regular_file, remove_tree, rename_replacing, rename_without_replacing,
};
#[cfg(target_os = "windows")]
pub use windows::input_wait::{may_wait_for_input, read_input_wait};
#[cfg(target_os = "windows")]
pub use windows::lasting_child::{spawn_isolated_lasting_child, spawn_lasting_child};
#[cfg(target_os = "windows")]
pub use windows::login_shell::{
    PRIVATE_HOME_VARIABLES, isolated_service_environment, login_shell, name_as_login_shell,
};
#[cfg(target_os = "windows")]
pub use windows::loopback_listener::{NEEDS_LOOPBACK_HOLDER_PROBE, bind_loopback_listener};
#[cfg(target_os = "windows")]
pub use windows::machine_name::machine_name;
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::measurement::{process_footprint, uptime_line};
#[cfg(target_os = "windows")]
pub use windows::memory::{
    available_memory, read_process_peak_bytes, turn_off_transparent_huge_pages,
};
#[cfg(target_os = "windows")]
pub use windows::null_device::NULL_DEVICE_PATH;
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::os_text::non_unicode_name;
#[cfg(target_os = "windows")]
pub use windows::os_text::{os_text_bytes, os_text_stable_bytes};
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::pinned_process::this_process;
#[cfg(target_os = "windows")]
pub use windows::pinned_process::{PinnedProcess, pin_child_process, pin_running_process};
#[cfg(target_os = "windows")]
pub use windows::pipe_child::start_pipe_child;
#[cfg(target_os = "windows")]
pub use windows::power_source::PowerSourceWatch;
#[cfg(target_os = "windows")]
pub use windows::private_folder::{
    create_missing_private_folders, create_new_private_folder, create_private_folder,
};
#[cfg(target_os = "windows")]
pub use windows::process_start::{read_process_arguments, read_process_start};
#[cfg(target_os = "windows")]
pub use windows::processes::{list_user_process_ids, read_process_working_folder};
#[cfg(target_os = "windows")]
pub use windows::real_path::real_path;
#[cfg(target_os = "windows")]
pub use windows::run_folder::{
    RUN_FOLDER_FILE_MODE, check_private_run_folder, create_private_run_folder, daemon_run_folder,
    session_runtime_folder,
};
#[cfg(target_os = "windows")]
pub use windows::secret_pipe::{SecretPipe, secret_pipe};
#[cfg(target_os = "windows")]
pub use windows::session_child::{SessionChild, start_session_child};
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::shell_folder_start::SHELL_FOLDER_PROBES;
#[cfg(target_os = "windows")]
pub use windows::shell_folder_start::shell_folder_start;
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::shell_start::{
    DOES_PARENT_DEATH_FOLLOW_STARTING_THREAD, DOES_POSIX_SHELL_LACK_BUILTIN,
    run_shell_start_stand_in,
};
#[cfg(target_os = "windows")]
pub use windows::shell_start::{
    LOGIN_SHELL_ARGUMENTS, POSIX_SHELL, default_shell, default_terminal_shell, run_shell_start,
    shell_integration_arguments, suppress_shell_profile,
};
#[cfg(target_os = "windows")]
pub use windows::shell_start_confirmation::{ShellLaunchWriter, ShellStartConfirmation};
#[cfg(target_os = "windows")]
pub use windows::socket::connection::{connect_socket, connect_socket as connect_account_socket};
#[cfg(target_os = "windows")]
pub use windows::socket::link::{read_socket_link, remove_socket_link, replace_socket_link};
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::socket::listener::CAN_BIND_A_SOCKET_LISTENER;
#[cfg(target_os = "windows")]
pub use windows::socket::listener::bind_socket_listener;
#[cfg(target_os = "windows")]
pub use windows::socket::path::{
    check_socket_path, check_unix_domain_socket_path, local_socket_address, read_socket_path_entry,
    short_socket_folder, short_socket_parent,
};
#[cfg(target_os = "windows")]
pub use windows::socket::unix_domain::{
    UnixDomainStream, connect_unix_domain_socket, read_unix_domain_socket_path_entry,
};
#[cfg(target_os = "windows")]
pub use windows::stop_request::{BackupRequest, StopRequest};
#[cfg(target_os = "windows")]
pub use windows::system_locale::{system_hour_field, system_locale};
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::terminal::DOES_TERMINAL_OUTLIVE_ITS_LEADER;
#[cfg(target_os = "windows")]
pub use windows::terminal::start_inner_terminal;
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::terminal::{CAN_START_AN_INNER_TERMINAL, run_terminal_taking_stand_in};
#[cfg(target_os = "windows")]
pub use windows::terminal::{
    DOES_CONSOLE_COUNT_WAITING_INPUT, DOES_PAUSED_READ_HOLD_INPUT, Pty, TerminalWatch,
    child_process_id, end_process_tree, read_console, read_console_waiting_input,
    read_terminal_master, release_terminal, restrict_library_search, run_console_helper,
    run_terminal_loop, send_console_break, send_signal, start_terminal, terminal_ending_route,
    terminal_signal_route, write_console_waiting_input,
};
#[cfg(all(target_os = "windows", any(test, feature = "test-support")))]
pub use windows::terminal::{
    abnormal_exit, echoing_line_reader, input_recorder, interruptible_sleeper, key_stopped_printer,
    launch_printer, waiting_printer,
};
#[cfg(target_os = "windows")]
pub use windows::thread_cpu_time::thread_cpu_time;
#[cfg(target_os = "windows")]
pub(crate) use windows::volume::folder::create_user_folder_in;
#[cfg(target_os = "windows")]
pub use windows::volume::folder::is_owned_by_user;
#[cfg(target_os = "windows")]
pub use windows::volume::read_volume;
#[cfg(target_os = "windows")]
pub use windows::windowless_app::launch_app_windowless;
#[cfg(target_os = "windows")]
pub use windows::xdg_data_folders::XDG_DEFAULT_DATA_FOLDERS;
#[cfg(target_os = "windows")]
pub use windows::{wake_watch::WakeWatch, wall_clock_timer::WallClockTimer};
pub use wsl::{DistributionPath, distribution_of, drive_path_of};

/// Maximum key size in bytes buffered before a command party starts reading its bootstrap pipe.
const COMMAND_PARTY_SECRET_LIMIT: usize = 256;

/// The operating system running this program, in the spelling used on the wire.
pub const fn native_platform() -> sidekicks_contracts::platform::Platform {
    use sidekicks_contracts::platform::Platform;
    if cfg!(windows) {
        Platform::Win32
    } else if cfg!(target_os = "macos") {
        Platform::Darwin
    } else {
        Platform::Linux
    }
}
