//! What the tests running conaryd itself share: a ledger, held free ports,
//! and conaryd, run as a machine runs it.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

use conary_core::Store;
use conary_core::id::ChangeId;
use conary_core::log;
use conary_core::op::{Actor, ActorKind, Body};
use rustix::net::{self, AddressFamily, SocketFlags, SocketType};

/// A ledger in `dir` holding PR 1.
pub fn ledger(dir: &Path) {
    let lock = log::Lock::take(dir).unwrap();
    let key = log::load_or_create_key(&log::key_path(dir)).unwrap();
    log::save_anchor(&lock, None, "c0").unwrap();
    let mut store = Store::open(lock, key, None).unwrap();
    store
        .record(Body::Observe {
            change: ChangeId::new().unwrap(),
            repo: "o/r".parse().unwrap(),
            pr: 1,
            author: Actor {
                kind: ActorKind::Person,
                login: "someone".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
}

/// A local address nothing answers on until a conaryd given it listens
/// there, and that nothing else takes first. Its port stays held, while this
/// process runs, by a socket bound with `SO_REUSEADDR` that never listens:
/// Linux gives a held port to no other socket that binds port 0 or connects,
/// in this process or another, while a listener that sets `SO_REUSEADDR`
/// (as `TcpListener::bind` does) may still take it. A port read from a
/// listener that's then dropped may be anyone's by the time conaryd binds
/// it: another test's conaryd, answering this test's requests.
pub fn free() -> SocketAddr {
    static HELD: Mutex<Vec<OwnedFd>> = Mutex::new(Vec::new());
    let socket = net::socket_with(
        AddressFamily::INET,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    net::sockopt::set_socket_reuseaddr(&socket, true).unwrap();
    net::bind(&socket, &SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = SocketAddr::try_from(net::getsockname(&socket).unwrap()).unwrap();
    HELD.lock().unwrap().push(socket);
    addr
}

/// conaryd, its log piped, reaching GitHub with no proxy.
pub fn conaryd() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_conaryd"));
    command.stderr(Stdio::piped());
    for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env_remove(proxy).env_remove(proxy.to_lowercase());
    }
    command
}

/// Kills conaryd however the test ends.
pub struct Daemon(pub Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Daemon {
    /// What conaryd logged, once it has ended.
    pub fn log(&mut self) -> String {
        let mut err = String::new();
        self.0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        err
    }

    /// Panics, with its log, if conaryd has ended.
    pub fn alive(&mut self) {
        if let Some(status) = self.0.try_wait().unwrap() {
            panic!("conaryd stopped ({status}):\n{}", self.log());
        }
    }
}

/// What [`free`] leans on: nothing answers at its address, the kernel gives
/// its port to nothing else, and a conaryd's listener still takes it.
#[test]
fn a_free_port_is_held_for_a_listener_alone() {
    let addr = free();
    let refused = TcpStream::connect(addr).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
    let plain = net::socket_with(
        AddressFamily::INET,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .unwrap();
    assert_eq!(net::bind(&plain, &addr), Err(rustix::io::Errno::ADDRINUSE));
    for _ in 0..2000 {
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert_ne!(other.local_addr().unwrap(), addr);
    }
    let listener = std::net::TcpListener::bind(addr).unwrap();
    let mut sent = TcpStream::connect(addr).unwrap();
    sent.write_all(b"x").unwrap();
    let mut got = [0];
    listener.accept().unwrap().0.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"x");
}
