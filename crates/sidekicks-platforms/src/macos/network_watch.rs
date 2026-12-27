//! Network.framework owns the path monitor and a serial dispatch queue. Copy the path facts
//! during the callback so no borrowed endpoint or path can escape to the async reader.

use std::cell::RefCell;
use std::ffi::{c_int, c_void};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr::NonNull;

use block2::{Block, RcBlock, StackBlock};
use dispatch2::DispatchQueue;
use tokio::sync::watch;

use crate::{NetworkPathStatus, NetworkReading};

// SAFETY: Network.framework's C interface uses opaque object pointers, dispatch queues and
// copied update blocks. The nonescaping gateway block returns C true as the single byte 1.
#[link(name = "Network", kind = "framework")]
unsafe extern "C" {
    fn nw_path_monitor_create() -> *mut c_void;
    fn nw_path_monitor_set_update_handler(
        monitor: *mut c_void,
        handler: &Block<dyn Fn(*mut c_void)>,
    );
    fn nw_path_monitor_set_queue(monitor: *mut c_void, queue: &DispatchQueue);
    fn nw_path_monitor_start(monitor: *mut c_void);
    fn nw_path_monitor_cancel(monitor: *mut c_void);
    fn nw_release(object: *mut c_void);
    fn nw_path_get_status(path: *mut c_void) -> c_int;
    fn nw_path_enumerate_gateways(
        path: *mut c_void,
        handler: &Block<dyn Fn(*mut c_void) -> u8 + '_>,
    );
    fn nw_endpoint_get_address(endpoint: *mut c_void) -> *const libc::sockaddr;
}

/// An owned path snapshot for the current or next interface reading.
#[derive(Clone)]
pub(crate) struct PathChange {
    status: NetworkPathStatus,
    gateways: Vec<IpAddr>,
}

/// A retained path monitor and the latest change from its private dispatch queue.
pub(crate) struct NetworkEvents {
    monitor: NonNull<c_void>,
    changes: watch::Receiver<Option<PathChange>>,
}

// SAFETY: the only operations on a running monitor are cancellation and release, both allowed
// from any thread. The handler owns the sender and never borrows the monitor.
unsafe impl Send for NetworkEvents {}

impl NetworkEvents {
    /// Subscribe before the initial reading. Fail if the system cannot allocate a monitor.
    pub(crate) fn new() -> io::Result<Self> {
        let (sender, changes) = watch::channel(None);
        let queue = DispatchQueue::new("sidekicks.network-path", None);
        let handler = RcBlock::new(move |path: *mut c_void| {
            // SAFETY: the update callback borrows a valid path for this call.
            let update = unsafe { read_path(path) };
            drop(sender.send_replace(Some(update)));
        });
        // SAFETY: creation takes no arguments and transfers one reference to the caller.
        let monitor = NonNull::new(unsafe { nw_path_monitor_create() })
            .ok_or_else(|| io::Error::other("could not create a network path monitor"))?;
        // SAFETY: the fresh monitor retains its queue and copies the block before starting.
        unsafe {
            nw_path_monitor_set_queue(monitor.as_ptr(), &queue);
            nw_path_monitor_set_update_handler(monitor.as_ptr(), &handler);
            nw_path_monitor_start(monitor.as_ptr());
        }
        Ok(Self { monitor, changes })
    }

    /// Wait for a path update. Fail if the monitor stops delivering callbacks.
    pub(crate) async fn next(&mut self) -> io::Result<PathChange> {
        self.changes.changed().await.map_err(io::Error::other)?;
        Ok(self
            .changes
            .borrow_and_update()
            .clone()
            .expect("every path callback sends a reading"))
    }

    /// Read the interfaces on each path change. Propagate errors from the interface listing.
    pub(crate) async fn read(path: PathChange) -> io::Result<NetworkReading> {
        let interfaces = tokio::task::spawn_blocking(netwatcher::list_interfaces)
            .await?
            .map_err(io::Error::other)?;
        Ok(NetworkReading::new(
            interfaces.into_values(),
            path.gateways,
            Some(path.status),
        ))
    }
}

impl Drop for NetworkEvents {
    fn drop(&mut self) {
        // SAFETY: stop the one started monitor and balance the create reference exactly once.
        unsafe {
            nw_path_monitor_cancel(self.monitor.as_ptr());
            nw_release(self.monitor.as_ptr());
        }
    }
}

// SAFETY: the path must remain live until the synchronous enumeration ends.
unsafe fn read_path(path: *mut c_void) -> PathChange {
    // SAFETY: the caller holds the path through this call.
    let status = match unsafe { nw_path_get_status(path) } {
        1 => NetworkPathStatus::Satisfied,
        2 => NetworkPathStatus::Unsatisfied,
        3 => NetworkPathStatus::Satisfiable,
        _ => NetworkPathStatus::Invalid,
    };
    let gateways = RefCell::new(Vec::new());
    let collect = StackBlock::new(|endpoint: *mut c_void| {
        // SAFETY: the enumeration borrows each gateway endpoint during this call.
        if let Some(ip) = unsafe { gateway_address(endpoint) } {
            gateways.borrow_mut().push(ip);
        }
        1_u8
    });
    // SAFETY: the block cannot escape the synchronous enumeration on this path.
    unsafe { nw_path_enumerate_gateways(path, &collect) };
    PathChange {
        status,
        gateways: gateways.into_inner(),
    }
}

// SAFETY: endpoint must be live through the copy of its address.
unsafe fn gateway_address(endpoint: *mut c_void) -> Option<IpAddr> {
    // SAFETY: the borrowed socket address belongs to the endpoint and can be null.
    let address = unsafe { nw_endpoint_get_address(endpoint) };
    if address.is_null() {
        return None;
    }
    // SAFETY: check the socket address's family and size before reading its typed contents.
    unsafe {
        let length = usize::from((*address).sa_len);
        match c_int::from((*address).sa_family) {
            libc::AF_INET if length >= size_of::<libc::sockaddr_in>() => {
                let socket = address.cast::<libc::sockaddr_in>().read_unaligned();
                Some(IpAddr::V4(Ipv4Addr::from(
                    socket.sin_addr.s_addr.to_ne_bytes(),
                )))
            }
            libc::AF_INET6 if length >= size_of::<libc::sockaddr_in6>() => {
                let socket = address.cast::<libc::sockaddr_in6>().read_unaligned();
                Some(IpAddr::V6(Ipv6Addr::from(socket.sin6_addr.s6_addr)))
            }
            _ => None,
        }
    }
}
