//! Helpers shared by the embed crate's integration tests.
#![allow(clippy::unwrap_used)] // test code: panic-on-unwrap is the intended failure signal (#725)
#![allow(dead_code)] // each test binary uses some of these

use std::sync::Mutex;

use tokio::net::TcpSocket;

/// Every port handed out by [`closed_port`], held for the life of the test binary.
static HELD: Mutex<Vec<TcpSocket>> = Mutex::new(Vec::new());

/// A loopback port where connections are refused, and that no parallel test can take.
///
/// Bind a listener, read its port, drop it: another test's server may bind the freed port before this
/// one connects, and the "refused" connection is then answered. A socket that is bound and never
/// listens refuses every connection and keeps the port, so it is held until the process ends. macOS
/// leaves a connection to such a socket unanswered instead, so there the port is freed.
pub fn closed_port() -> u16 {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    if cfg!(not(target_os = "macos")) {
        HELD.lock().unwrap().push(socket);
    }
    port
}
