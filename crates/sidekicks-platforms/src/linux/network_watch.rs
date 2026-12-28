//! Linux default routes from a single kernel route dump per interface update.

use std::io;
use std::net::IpAddr;

use futures_util::TryStreamExt as _;
use rtnetlink::packet_route::route::{
    RouteAddress, RouteAttribute, RouteHeader, RouteMessage, RouteType, RouteVia,
};

use crate::{NetworkEvents, NetworkReading};

impl NetworkEvents {
    /// Read addresses with IPv4 and IPv6 gateways from the main table. Propagate socket and
    /// route dump failures.
    pub(crate) async fn read(update: netwatcher::Update) -> io::Result<NetworkReading> {
        let gateways = default_gateways().await?;
        Ok(NetworkReading::new(
            update.interfaces.into_values(),
            gateways,
            None,
        ))
    }
}

async fn default_gateways() -> io::Result<Vec<IpAddr>> {
    let (connection, handle, _) = rtnetlink::new_connection()?;
    let routes = handle.route().get(RouteMessage::default()).execute();
    // Drive the connection only for this dump. Cancellation drops the socket with the read.
    let read = async {
        tokio::pin!(routes);
        let mut gateways = Vec::new();
        while let Some(route) = routes.try_next().await.map_err(io::Error::other)? {
            if route.header.table == RouteHeader::RT_TABLE_MAIN
                && route.header.kind == RouteType::Unicast
                && route.header.destination_prefix_length == 0
            {
                collect_gateways(&route.attributes, &mut gateways);
            }
        }
        Ok(gateways)
    };
    tokio::select! {
        biased;
        result = read => result,
        () = connection => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the route socket closed during the dump",
        )),
    }
}

fn collect_gateways(attributes: &[RouteAttribute], gateways: &mut Vec<IpAddr>) {
    for attribute in attributes {
        if let RouteAttribute::Gateway(RouteAddress::Inet(ip))
        | RouteAttribute::Via(RouteVia::Inet(ip)) = attribute
        {
            gateways.push(IpAddr::V4(*ip));
        } else if let RouteAttribute::Gateway(RouteAddress::Inet6(ip))
        | RouteAttribute::Via(RouteVia::Inet6(ip)) = attribute
        {
            gateways.push(IpAddr::V6(*ip));
        } else if let RouteAttribute::MultiPath(hops) = attribute {
            for hop in hops {
                collect_gateways(&hop.attributes, gateways);
            }
        }
    }
}
