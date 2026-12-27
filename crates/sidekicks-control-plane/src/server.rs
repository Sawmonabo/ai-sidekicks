//! The control plane's HTTP server: the router both hosts serve, its refusals, and the gates
//! every request passes first; the Worker's host reads Cloudflare's environment and headers.

use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::net::IpAddr;

pub mod gate;
#[cfg(target_arch = "wasm32")]
pub(crate) mod host;
#[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
pub mod native;
pub mod received_json;
pub mod router;
#[cfg(any(target_arch = "wasm32", feature = "self-host"))]
mod web;

/// Only ordinary public unicast addresses. In particular, reject transition
/// prefixes carrying embedded destinations, local metadata and test networks.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn public_destination(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !matches!(a, 0 | 224..=255)
                && !matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
                )
                && ip.octets() != [168, 63, 129, 16]
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            matches!(a, 0x2000..=0x3fff)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

/// Logs a failure a caller reads only as a 500, with the request id that ties the line to the
/// edge's own log: the Worker's console on Cloudflare, `tracing` in the Compose relay.
pub(crate) fn log_internal_failure(request_id: Option<&str>, error: &(dyn Error + 'static)) {
    let request_id = request_id.unwrap_or("-");
    #[cfg(target_arch = "wasm32")]
    {
        let mut causes = vec![error.to_string()];
        let mut cause = error.source();
        while let Some(source) = cause {
            causes.push(source.to_string());
            cause = source.source();
        }
        let causes = causes.join(": ");
        worker::console_error!("request {request_id} failed: {causes}");
    }
    #[cfg(not(target_arch = "wasm32"))]
    tracing::error!(request_id, error, "a control plane request failed");
}
