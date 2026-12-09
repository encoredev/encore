//! Addresses nothing listens on, kept from anything else that would.
#![allow(dead_code)]

use std::net::SocketAddr;

use tokio::net::{TcpListener, TcpSocket};

/// A localhost port bound but never listened on, for as long as it is kept:
/// nothing takes a connection there, and the OS gives the port to nothing
/// else.
///
/// A port bound and let go is free again, and the OS hands it to whatever
/// asks for one next, such as a test running beside this one, which then
/// answers a probe meant to fail. Bound without `SO_REUSEADDR`: on Linux, a
/// port bound with it can be bound by another socket that sets it too.
///
/// Linux refuses a connection there at once. macOS drops it unanswered, so
/// an attempt to connect there waits out its timeout.
pub struct ClosedAddr(TcpSocket);

/// An address nothing listens on until [`ClosedAddr::listen`].
pub fn closed_addr() -> ClosedAddr {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    ClosedAddr(socket)
}

impl ClosedAddr {
    pub fn addr(&self) -> SocketAddr {
        self.0.local_addr().unwrap()
    }

    /// Listens there at last, without letting go of the port first.
    pub fn listen(self) -> TcpListener {
        self.0.listen(16).unwrap()
    }
}
