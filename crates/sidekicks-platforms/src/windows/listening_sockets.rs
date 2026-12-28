//! TCP listener ownership for local discovery and Windows access to a distribution's servers.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    ERROR_SUCCESS, FALSE,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

use super::error_codes::win32_code;
use super::known_folder::{program_files_folder, system_folder};
use super::process_user::ProcessUser;
use crate::{ListeningSocket, pin_process_for_inspection, read_program_path};

/// Whether Windows has its own listener, WSL's relay or no Windows owner for a loopback address.
#[derive(PartialEq, Eq)]
pub(crate) enum Owner {
    /// A Windows component that carries a guest's loopback socket.
    Relay(u32),
    /// A Windows process that cannot be identified as a WSL relay.
    Other,
    /// No Windows listener, including with mirrored networking.
    None,
}

/// Looks up the owner before dialing, including other accounts and wildcard binds. Unknown
/// processes never authorize sending page data to a Windows listener.
pub(crate) fn owner(address: SocketAddr) -> io::Result<Owner> {
    // The IPv6 owner table does not say whether a wildcard also accepts IPv4.
    // Neither it nor a mapped bind can prove a direct IPv4 route.
    if address.is_ipv4()
        && table(true)?.iter().any(|listener| {
            let bound = listener.address;
            bound.port() == address.port()
                && (bound.ip().is_unspecified() || bound.ip().to_canonical() == address.ip())
        })
    {
        return Ok(Owner::Other);
    }
    let mut found = Owner::None;
    for listener in table(address.is_ipv6())? {
        let bound = listener.address;
        if bound.port() != address.port() || !(bound.ip().is_unspecified() || bound == address) {
            continue;
        }
        let Some(process) = pin_process_for_inspection(listener.process_id)? else {
            return Ok(Owner::Other);
        };
        if matches!(found, Owner::Relay(id) if id != listener.process_id)
            || !read_program_path(&process)?.is_some_and(|path| is_relay(&path))
        {
            return Ok(Owner::Other);
        }
        found = Owner::Relay(listener.process_id);
    }
    Ok(found)
}

/// Only recognize WSL relay programs in their Windows installation folders.
pub(crate) fn is_relay(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !(name.eq_ignore_ascii_case("wslrelay.exe") || name.eq_ignore_ascii_case("wslhost.exe")) {
        return false;
    }
    let programs = program_files_folder();
    let Some(folder) = path.parent() else {
        return false;
    };
    folder == system_folder()
        || folder == programs.join("WSL")
        || (folder
            .parent()
            .is_some_and(|root| root == programs.join("WindowsApps"))
            && folder
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("MicrosoftCorporationII.WindowsSubsystemForLinux_")
                        && name.ends_with("__8wekyb3d8bbwe")
                }))
}

/// Lists the current account's listening sockets, leaving out exited or inaccessible owners.
/// Other failures report the Windows error.
pub fn read_listening_sockets() -> io::Result<Vec<ListeningSocket>> {
    let current = ProcessUser::of_this_process()?;
    let mut sockets = Vec::new();
    for listener in table(false)?.into_iter().chain(table(true)?) {
        match ProcessUser::of_process_id(listener.process_id) {
            Ok(owner) if current.has_sid(owner.sid()) => sockets.push(listener),
            Ok(_) => {}
            Err(error)
                if matches!(
                    win32_code(&error),
                    Some(ERROR_ACCESS_DENIED | ERROR_INVALID_PARAMETER)
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(sockets)
}

fn table(ipv6: bool) -> io::Result<Vec<ListeningSocket>> {
    // Both owner tables are a DWORD followed by DWORD-aligned rows. A concurrent bind can
    // grow the table between calls, so use the newly reported size on each retry.
    let family = if ipv6 { AF_INET6 } else { AF_INET };
    let mut buffer = vec![0_u32; 1024];
    loop {
        let mut size = u32::try_from(size_of_val(&buffer[..])).map_err(io::Error::other)?;
        // SAFETY: the buffer is DWORD-aligned with size writable bytes and size is live.
        let result = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast(),
                &raw mut size,
                FALSE,
                u32::from(family),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        match result {
            ERROR_INSUFFICIENT_BUFFER => {
                let bytes = usize::try_from(size).map_err(io::Error::other)?;
                buffer.resize(bytes.div_ceil(size_of::<u32>()), 0);
            }
            ERROR_NOT_SUPPORTED if ipv6 => return Ok(Vec::new()),
            ERROR_SUCCESS => break,
            code => return Err(io::Error::from_raw_os_error(code.cast_signed())),
        }
    }
    let count = usize::try_from(buffer[0]).map_err(io::Error::other)?;
    let row_size = if ipv6 {
        size_of::<MIB_TCP6ROW_OWNER_PID>()
    } else {
        size_of::<MIB_TCPROW_OWNER_PID>()
    };
    if count > size_of_val(&buffer[1..]) / row_size {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut listeners = Vec::with_capacity(count);
    for row in buffer[1..]
        .chunks_exact(row_size / size_of::<u32>())
        .take(count)
    {
        let (address, process_id) = if ipv6 {
            // SAFETY: this complete row has the size and alignment of an IPv6 owner row.
            let owner = unsafe { &*row.as_ptr().cast::<MIB_TCP6ROW_OWNER_PID>() };
            (
                SocketAddr::from((Ipv6Addr::from(owner.ucLocalAddr), port(owner.dwLocalPort))),
                owner.dwOwningPid,
            )
        } else {
            // SAFETY: this complete row has the size and alignment of an IPv4 owner row.
            let owner = unsafe { &*row.as_ptr().cast::<MIB_TCPROW_OWNER_PID>() };
            (
                SocketAddr::from((
                    Ipv4Addr::from(owner.dwLocalAddr.to_ne_bytes()),
                    port(owner.dwLocalPort),
                )),
                owner.dwOwningPid,
            )
        };
        listeners.push(ListeningSocket {
            address,
            process_id,
        });
    }
    Ok(listeners)
}

fn port(value: u32) -> u16 {
    let [high, low, ..] = value.to_ne_bytes();
    u16::from_be_bytes([high, low])
}
