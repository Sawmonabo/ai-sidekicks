//! The listening TCP sockets of this user's processes on macOS, through libproc: each process's
//! descriptor list, then each socket's record, with no child started per read.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use libc::c_int;

use crate::listening_socket::ListeningSocket;
use crate::macos::processes::{ProcFileInfo, list_user_process_ids, read_fd_info, read_pid_list};
use crate::posix::process::id::system_process_id;

// `<sys/proc_info.h>`'s descriptor flavor of a socket's record, which `libc` does not bind.
const PROC_PIDFDSOCKETINFO: c_int = 3;

// `<sys/proc_info.h>`'s kind of a TCP socket's record, its listening state, and its address flags.
const SOCKINFO_TCP: c_int = 2;
const TSI_S_LISTEN: c_int = 1;
const INI_IPV4: u8 = 0x1;
const INI_IPV6: u8 = 0x2;

// `struct socket_fdinfo`.
#[repr(C)]
struct SocketFdInfo {
    _pfi: ProcFileInfo,
    psi: SocketInfo,
}

// `struct socket_info`.
#[repr(C)]
struct SocketInfo {
    _soi_stat: libc::vinfo_stat,
    _soi_so: u64,
    _soi_pcb: u64,
    _soi_type: c_int,
    _soi_protocol: c_int,
    _soi_family: c_int,
    _soi_options: i16,
    _soi_linger: i16,
    _soi_state: i16,
    _soi_qlen: i16,
    _soi_incqlen: i16,
    _soi_qlimit: i16,
    _soi_timeo: i16,
    _soi_error: u16,
    _soi_oobmark: u32,
    _soi_rcv: SockbufInfo,
    _soi_snd: SockbufInfo,
    soi_kind: c_int,
    _rfu_1: u32,
    soi_proto: SocketProtocolInfo,
}

// `struct sockbuf_info`.
#[repr(C)]
struct SockbufInfo {
    _sbi_counts: [u32; 5],
    _sbi_flags: i16,
    _sbi_timeo: i16,
}

// `socket_info`'s protocol union: the TCP member read here, and room for its largest member,
// `struct un_sockinfo` (two handles and two 255-byte addresses, 528 bytes aligned).
#[repr(C)]
union SocketProtocolInfo {
    pri_tcp: TcpSockInfo,
    _largest: [u64; 66],
}

// `struct tcp_sockinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct TcpSockInfo {
    tcpsi_ini: InSockInfo,
    tcpsi_state: c_int,
    _tcpsi_timer: [c_int; 4],
    _tcpsi_mss: c_int,
    _tcpsi_flags: u32,
    _rfu_1: u32,
    _tcpsi_tp: u64,
}

// `struct in_sockinfo`; each address is `in4in6_addr` or `in6_addr`, 16 bytes either way, an IPv4
// address in the last four.
#[repr(C)]
#[derive(Clone, Copy)]
struct InSockInfo {
    _insi_fport: c_int,
    insi_lport: c_int,
    _insi_gencnt: u64,
    _insi_flags: u32,
    _insi_flow: u32,
    insi_vflag: u8,
    _insi_ip_ttl: u8,
    _rfu_1: u32,
    _insi_faddr: libc::in6_addr,
    insi_laddr: libc::in6_addr,
    _insi_v4: u8,
    _insi_v6: InSockInfoV6,
}

// `in_sockinfo`'s `insi_v6`.
#[repr(C)]
#[derive(Clone, Copy)]
struct InSockInfoV6 {
    _in6_hlim: u8,
    _in6_cksum: c_int,
    _in6_ifindex: u16,
    _in6_hops: i16,
}

/// The listening TCP sockets of this user's processes, each with its bound address and the
/// process holding it; a socket several processes hold is listed once for each. A process that
/// refuses the read or ends during it is skipped. Blocks on the reads; never `None` here. Fails
/// with the system's error when macOS refuses the process list or a read for another reason.
pub fn read_listening_sockets() -> Option<io::Result<Vec<ListeningSocket>>> {
    Some(read_sockets())
}

// The sockets `read_listening_sockets` answers.
fn read_sockets() -> io::Result<Vec<ListeningSocket>> {
    let mut sockets = Vec::new();
    for process_id in list_user_process_ids()? {
        let pid = system_process_id(process_id)?.get();
        let descriptors: Vec<libc::proc_fdinfo> = match read_pid_list(pid, libc::PROC_PIDLISTFDS) {
            Ok(descriptors) => descriptors,
            Err(error) if is_skipped(&error) => continue,
            Err(error) => return Err(error),
        };
        for entry in descriptors {
            if c_int::try_from(entry.proc_fdtype).unwrap_or(-1) != libc::PROX_FDTYPE_SOCKET {
                continue;
            }
            let info = match read_fd_info::<SocketFdInfo>(pid, entry.proc_fd, PROC_PIDFDSOCKETINFO)
            {
                Ok(Some(info)) => info,
                Ok(None) => continue,
                Err(error) if is_skipped(&error) => break,
                Err(error) => return Err(error),
            };
            if info.psi.soi_kind != SOCKINFO_TCP {
                continue;
            }
            // SAFETY: a record of kind `SOCKINFO_TCP` holds the union's TCP member.
            let tcp = unsafe { info.psi.soi_proto.pri_tcp };
            if tcp.tcpsi_state != TSI_S_LISTEN {
                continue;
            }
            if let Some(address) = bound_address(&tcp.tcpsi_ini) {
                sockets.push(ListeningSocket {
                    address,
                    process_id,
                });
            }
        }
    }
    Ok(sockets)
}

// Whether a read's failure means the process is another's or gone, so it is skipped.
fn is_skipped(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EPERM | libc::ESRCH))
}

// The address and port a socket is bound to; the kernel keeps the port in network order.
fn bound_address(info: &InSockInfo) -> Option<SocketAddr> {
    let port = u16::from_be(u16::try_from(info.insi_lport).ok()?);
    let bytes = info.insi_laddr.s6_addr;
    let address = if info.insi_vflag & INI_IPV6 != 0 {
        IpAddr::V6(Ipv6Addr::from(bytes))
    } else if info.insi_vflag & INI_IPV4 != 0 {
        IpAddr::V4(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]))
    } else {
        return None;
    };
    Some(SocketAddr::new(address, port))
}
