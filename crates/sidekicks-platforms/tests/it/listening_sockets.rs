//! The machine's listening TCP sockets, each with the process holding it.

use std::net::{Ipv6Addr, SocketAddr, TcpListener, TcpStream};

use sidekicks_platforms::{ListeningSocket, read_listening_sockets};

// Fails when the reader lists every socket rather than the listening ones (the accepted socket
// shares the listener's address, the client's is listed), names the wrong owner, or loses an IPv6
// listener. Mutations: drop the `TSI_S_LISTEN` check; answer the descriptor's number as the
// owner; read only `INI_IPV4` addresses.
#[test]
fn listeners_are_read_with_their_owner_and_address_until_closed() {
    let ipv6 = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).expect("the IPv6 listener binds");
    let ipv4 = TcpListener::bind("127.0.0.1:0").expect("the IPv4 listener binds");
    let ipv6_address = ipv6
        .local_addr()
        .expect("the IPv6 listener's address reads");
    let ipv4_address = ipv4
        .local_addr()
        .expect("the IPv4 listener's address reads");
    let client = TcpStream::connect(ipv4_address).expect("the client connects");
    let (accepted, _) = ipv4.accept().expect("the connection is accepted");
    let client_address = client.local_addr().expect("the client's address reads");

    let open = own_listening_addresses();
    drop((ipv6, ipv4));
    let closed = own_listening_addresses();

    assert_eq!(
        open.iter()
            .filter(|address| **address == ipv6_address)
            .count(),
        1,
        "the IPv6 listener is read once, held by this process"
    );
    assert_eq!(
        open.iter()
            .filter(|address| **address == ipv4_address)
            .count(),
        1,
        "the IPv4 listener is read once, its accepted connection not as listening"
    );
    assert!(
        !open.contains(&client_address),
        "the connected client is not read as listening"
    );
    assert!(
        !closed.contains(&ipv6_address) && !closed.contains(&ipv4_address),
        "closed listeners are gone"
    );
    drop((client, accepted));
}

// The addresses this process's listening sockets are read with.
fn own_listening_addresses() -> Vec<SocketAddr> {
    let process_id = std::process::id();
    read_listening_sockets()
        .expect("macOS reads listening sockets")
        .expect("the sockets read")
        .into_iter()
        .filter(|socket: &ListeningSocket| socket.process_id == process_id)
        .map(|socket| socket.address)
        .collect()
}
