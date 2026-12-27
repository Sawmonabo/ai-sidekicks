//! Read default routes on the interfaces Windows reported. The daemon owns the native
//! registration even when serving shells inside WSL.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_ADDRESS_NOT_ASSOCIATED, ERROR_FILE_NOT_FOUND, ERROR_HOST_UNREACHABLE,
    ERROR_NETWORK_UNREACHABLE, ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED, ERROR_SUCCESS,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{GetBestRoute2, MIB_IPFORWARD_ROW2};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, IN_ADDR, IN_ADDR_0, IN6_ADDR, IN6_ADDR_0, SOCKADDR_IN, SOCKADDR_IN6,
    SOCKADDR_INET,
};

use crate::network_route::usable;
use crate::{NetworkEvents, NetworkReading};

impl NetworkEvents {
    /// Pair an address event with the default gateways. Propagate unexpected route errors.
    pub(crate) async fn read(update: netwatcher::Update) -> io::Result<NetworkReading> {
        tokio::task::spawn_blocking(move || {
            let mut gateways = Vec::new();
            for interface in update.interfaces.values() {
                if interface.ipv4_ips().any(|ip| usable(IpAddr::V4(*ip)))
                    && let Some(gateway) = default_gateway(interface.index, &ipv4_destination())?
                {
                    gateways.push(gateway);
                }
                if interface.ipv6_ips().any(|ip| usable(IpAddr::V6(*ip)))
                    && let Some(gateway) = default_gateway(interface.index, &ipv6_destination())?
                {
                    gateways.push(gateway);
                }
            }
            Ok(NetworkReading::new(
                update.interfaces.into_values(),
                gateways,
                None,
            ))
        })
        .await?
    }
}

// Documentation addresses give the route lookup a family and destination without sending a
// packet. A more specific route to either address is never reported as a default.
fn ipv4_destination() -> SOCKADDR_INET {
    SOCKADDR_INET {
        Ipv4: SOCKADDR_IN {
            sin_family: AF_INET,
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: u32::from_ne_bytes([192, 0, 2, 1]),
                },
            },
            ..SOCKADDR_IN::default()
        },
    }
}

fn ipv6_destination() -> SOCKADDR_INET {
    SOCKADDR_INET {
        Ipv6: SOCKADDR_IN6 {
            sin6_family: AF_INET6,
            sin6_addr: IN6_ADDR {
                u: IN6_ADDR_0 {
                    Byte: Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).octets(),
                },
            },
            ..SOCKADDR_IN6::default()
        },
    }
}

fn default_gateway(index: u32, destination: &SOCKADDR_INET) -> io::Result<Option<IpAddr>> {
    let mut route = MIB_IPFORWARD_ROW2::default();
    let mut source = SOCKADDR_INET::default();
    // SAFETY: the interface index and initialized destination select the route. Both out
    // pointers remain writable for this synchronous IP Helper call.
    let status = unsafe {
        GetBestRoute2(
            ptr::null(),
            index,
            ptr::null(),
            destination,
            0,
            &raw mut route,
            &raw mut source,
        )
    };
    match status {
        ERROR_SUCCESS if route.DestinationPrefix.PrefixLength == 0 => {
            // SAFETY: the successful lookup wrote a SOCKADDR_INET tagged by its first field.
            let ip = unsafe {
                match route.NextHop.si_family {
                    AF_INET => IpAddr::V4(Ipv4Addr::from(
                        route.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes(),
                    )),
                    AF_INET6 => IpAddr::V6(Ipv6Addr::from(route.NextHop.Ipv6.sin6_addr.u.Byte)),
                    _ => return Ok(None),
                }
            };
            Ok(Some(ip))
        }
        ERROR_SUCCESS
        | ERROR_NOT_SUPPORTED
        | ERROR_NOT_FOUND
        | ERROR_FILE_NOT_FOUND
        | ERROR_NETWORK_UNREACHABLE
        | ERROR_HOST_UNREACHABLE
        | ERROR_ADDRESS_NOT_ASSOCIATED => Ok(None),
        code => Err(io::Error::from_raw_os_error(code.cast_signed())),
    }
}
