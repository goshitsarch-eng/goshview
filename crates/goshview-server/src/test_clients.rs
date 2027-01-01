//! A test-only way to run the multi-client suite with just one loopback
//! address. Match both endpoints before admission, never an HTTP header.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Mutex;
use std::time::Duration;

use socket2::{Domain, Socket, Type};

#[path = "../tests/common/mod.rs"]
mod common;
#[path = "../tests/common/multiple.rs"]
mod multiple;

static SOURCES: Mutex<BTreeMap<(SocketAddr, SocketAddr), Ipv4Addr>> = Mutex::new(BTreeMap::new());

pub(super) fn accepted(mut peer: SocketAddr, local: SocketAddr) -> SocketAddr {
    if let Some(ip) = crate::lock(&SOURCES).remove(&(peer, local)) {
        peer.set_ip(ip.into());
    }
    peer
}

impl common::Call {
    fn send_from(self, source: Ipv4Addr) -> common::Reply {
        let to = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        socket
            .bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())
            .unwrap();
        let from = socket.local_addr().unwrap().as_socket().unwrap();
        let endpoints = (from, to);
        crate::lock(&SOURCES).insert(endpoints, source);
        let result = socket.connect(&to.into());
        if result.is_err() {
            crate::lock(&SOURCES).remove(&endpoints);
        }
        result.unwrap();
        let stream = TcpStream::from(socket);
        let timeout = Some(Duration::from_secs(10));
        stream.set_read_timeout(timeout).unwrap();
        stream.set_write_timeout(timeout).unwrap();
        self.send_over(stream).expect("no reply from test listener")
    }
}
