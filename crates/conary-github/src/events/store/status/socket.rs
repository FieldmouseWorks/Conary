//! `conaryd`'s Unix socket as unified status's ledger fallback: JSON-RPC
//! `change.get`, asked for each PR in turn on one connection, every ask
//! bounded by a deadline.

use std::io::{self, BufRead, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use conary_core::op::Repo;
use conary_core::policy::Class;
use serde_json::Value;

/// The time one `change.get` has in all, from writing the request to reading
/// the reply's last byte, before a daemon that hasn't answered counts as
/// unavailable. A live `conaryd` answers in milliseconds; this leaves room
/// for one that is busy, or a debug build under load, without leaving
/// `cn flow status` hung on one that never will.
pub const SOCKET_BUDGET: Duration = Duration::from_secs(2);

/// `conaryd`'s socket, and the time each ask of it has: [`SOCKET_BUDGET`]
/// for `cn flow status`.
#[derive(Debug, Clone, Copy)]
pub struct Socket<'a> {
    pub path: &'a Path,
    pub budget: Duration,
}

/// What a `change.get` answer says of one PR's change.
pub(super) struct ChangeInfo {
    pub(super) class: Option<Class>,
    pub(super) raises: Vec<String>,
    pub(super) head: Option<String>,
}

#[derive(serde::Deserialize)]
struct SocketRevision {
    id: conary_core::RevisionId,
    head: conary_core::CommitId,
}

#[derive(serde::Deserialize)]
struct SocketChange {
    #[serde(default)]
    revisions: Vec<SocketRevision>,
    current: Option<conary_core::RevisionId>,
    #[serde(default)]
    classes: Vec<conary_core::ledger::Classed>,
}

#[derive(serde::Deserialize)]
struct Reply {
    #[serde(default)]
    id: Value,
    /// `Some` whenever the reply has a `result`, `null` included: a plain
    /// `Option` would read `"result": null` (no such change) as no result.
    #[serde(default, deserialize_with = "present")]
    result: Option<Value>,
    error: Option<Value>,
}

/// A field that is there, whatever its value: `null` as well.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    <Value as serde::Deserialize>::deserialize(d).map(Some)
}

/// `conaryd` at a socket path, asked `change.get` for one PR after another
/// on a single connection, opened at the first ask.
///
/// Each ask has `budget` in all to be written and answered: a deadline, not
/// a timeout per read, so a reply dribbled out a byte at a time runs out
/// too. The first ask that ends short of a reply to it (no connection, none
/// waited for either; a write or read that fails or runs out of time; the
/// connection closed; a line that isn't the reply to that request) closes
/// the connection and ends the asking: a daemon that stalls costs one
/// budget in all, not one per PR. A reply that is an error, or whose change
/// doesn't read, ends only its own ask.
pub(super) struct Daemon<'a> {
    path: &'a Path,
    budget: Duration,
    conn: Conn,
}

enum Conn {
    Unopened,
    /// The connection, and the id its next request carries.
    Open(BufReader<UnixStream>, u64),
    Gone,
}

impl<'a> Daemon<'a> {
    pub(super) fn new(path: &'a Path, budget: Duration) -> Self {
        Self {
            path,
            budget,
            conn: Conn::Unopened,
        }
    }

    /// `pr`'s change in `repo`: `None` when the daemon didn't answer it
    /// (unreachable, stalled, an error or a change that doesn't read),
    /// `Some(None)` when it answered that the ledger holds no such change.
    pub(super) fn change(&mut self, repo: &Repo, pr: u64) -> Option<Option<ChangeInfo>> {
        let params = serde_json::json!({ "repo": repo.to_string(), "pr": pr });
        let reply = self.call("change.get", params)?;
        if reply.error.is_some() {
            return None;
        }
        let result = reply.result?;
        if result.is_null() {
            return Some(None);
        }
        let change: SocketChange = serde_json::from_value(result).ok()?;
        let class = change
            .current
            .and_then(|rev| change.classes.iter().rev().find(|c| c.revision == rev))
            .map(|cl| cl.class);
        let raises = conary_core::policy::raises(
            change
                .classes
                .iter()
                .flat_map(|k| &k.raised)
                .map(String::as_str),
        );
        let head = change
            .current
            .and_then(|rev| change.revisions.iter().find(|r| r.id == rev))
            .map(|r| r.head.to_string());
        Some(Some(ChangeInfo {
            class,
            raises,
            head,
        }))
    }

    /// One request and the reply to it, within the budget; `None`, and the
    /// asking over, when there isn't one.
    fn call(&mut self, method: &str, params: Value) -> Option<Reply> {
        let deadline = Instant::now() + self.budget;
        if matches!(self.conn, Conn::Unopened) {
            self.conn = match connect(self.path) {
                Ok(stream) => Conn::Open(BufReader::new(stream), 1),
                Err(_) => Conn::Gone,
            };
        }
        let Conn::Open(reader, id) = &mut self.conn else {
            return None;
        };
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": *id,
            "method": method,
            "params": params,
        });
        match exchange(reader, &request, deadline) {
            Ok(reply) => {
                *id += 1;
                Some(reply)
            }
            Err(_) => {
                self.conn = Conn::Gone;
                None
            }
        }
    }
}

/// A connection to `path`, made without waiting: a daemon whose backlog is
/// full is taking no connections, and a blocking connect would wait on it
/// with no bound. The connection itself blocks, each wait bounded by a
/// timeout.
fn connect(path: &Path) -> io::Result<UnixStream> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    rustix::net::connect(&fd, &SocketAddrUnix::new(path)?)?;
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Writes `request` as one line and reads the line answering it, both by
/// `deadline`.
fn exchange(
    reader: &mut BufReader<UnixStream>,
    request: &Value,
    deadline: Instant,
) -> io::Result<Reply> {
    let mut line = request.to_string();
    line.push('\n');
    let stream = reader.get_mut();
    stream.set_write_timeout(Some(left(deadline)?))?;
    stream.write_all(line.as_bytes())?;
    let reply: Reply = serde_json::from_slice(&read_line_by(reader, deadline)?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if reply.id != request["id"] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a line that doesn't answer the request",
        ));
    }
    Ok(reply)
}

/// One line, its newline included, read by `deadline`: each read waits at
/// most what is left of it.
fn read_line_by(reader: &mut BufReader<UnixStream>, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    loop {
        reader.get_ref().set_read_timeout(Some(left(deadline)?))?;
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let (taken, done) = match buf.iter().position(|b| *b == b'\n') {
            Some(end) => (end + 1, true),
            None => (buf.len(), false),
        };
        line.extend_from_slice(&buf[..taken]);
        reader.consume(taken);
        if done {
            return Ok(line);
        }
    }
}

/// What is left until `deadline`, never zero (a zero timeout is refused
/// as invalid): past it, the ask has timed out.
fn left(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(left)
}

#[cfg(test)]
mod tests;
