//! Bounded HTTP/1.1 for conaryd's TCP listeners (the webhook receiver and
//! the gate-reuse lookup): one POST per connection, read within one time
//! budget, its head and body capped, and the connection closed after one
//! answer. Each connection is served on its own thread, up to a limit.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use crate::signal::{Listener, Stop};

/// The most a request's head (its request line and headers) may take.
pub const MAX_HEAD: usize = 16384;
/// How long a request has to arrive, its body included.
const BUDGET: Duration = Duration::from_secs(5);
/// How long reading or writing may stall before the connection is closed.
const STALL: Duration = Duration::from_secs(3);

/// A request's headers, their names lowercased. A name sent twice is
/// refused.
pub type Headers = BTreeMap<String, String>;

/// A POST, read whole.
#[derive(Debug)]
pub struct Request {
    pub headers: Headers,
    pub body: Vec<u8>,
}

/// Serves every connection to `listener` with `handle`, each on its own
/// thread, at most `most` at once: one more is closed unanswered. A transient
/// accept or thread-spawn error is logged and skipped so open connections
/// keep being served. Returns once `stop` is asked and each connection it
/// took is answered (within [`BUDGET`] and [`STALL`], and `handle`'s own
/// time), so what `handle` holds drops then. Fails only if `listener` can't
/// be made nonblocking as it starts.
pub fn serve<F>(listener: TcpListener, most: usize, stop: &Stop, handle: F) -> io::Result<()>
where
    F: Fn(TcpStream) + Sync,
{
    listener.set_nonblocking(true)?;
    serve_from(&listener, most, stop, handle);
    Ok(())
}

fn serve_from<L, F>(listener: &L, most: usize, stop: &Stop, handle: F)
where
    L: Listener<Stream = TcpStream>,
    F: Fn(TcpStream) + Sync,
{
    let handle = &handle;
    let open = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        loop {
            let stream = match stop.accept(listener) {
                Ok(Some(stream)) => stream,
                Ok(None) => break,
                Err(e) => {
                    // Out of descriptors, say: what's open is still served,
                    // and the next accept waits a moment for some to close.
                    eprintln!("conaryd: accepting an HTTP connection: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let Some(slot) = super::Slot::take(&open, most) else {
                continue;
            };
            let started = std::thread::Builder::new().spawn_scoped(scope, move || {
                let _slot = slot;
                let _ = stream.set_read_timeout(Some(STALL));
                let _ = stream.set_write_timeout(Some(STALL));
                // A handler that panics loses its connection alone: the
                // scope would carry the panic to the listener's stop.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(stream)));
            });
            if let Err(e) = started {
                // The connection and its slot went with the thread.
                eprintln!("conaryd: starting an HTTP connection's thread: {e}");
            }
        }
    });
}

fn map_read_error(e: io::Error) -> io::Result<u16> {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Ok(408),
        io::ErrorKind::UnexpectedEof => Ok(400),
        _ => Err(e),
    }
}

/// Reads one POST from `stream` within the time budget: a head of at most
/// [`MAX_HEAD`] bytes, then, once `admit` takes its headers, a body of
/// exactly its `Content-Length`, at most `max` bytes. `Err` is the status
/// to answer instead: 401 for another method than POST (as the webhook
/// always has), 431 for a head too long, 413 for a body too long, 408 for a
/// request too slow, 400 for one that doesn't read, or `admit`'s.
pub fn read(
    stream: &mut TcpStream,
    max: usize,
    admit: impl FnOnce(&Headers) -> Result<(), u16>,
) -> io::Result<Result<Request, u16>> {
    read_with_budget(stream, max, BUDGET, admit)
}

fn read_with_budget(
    stream: &mut TcpStream,
    max: usize,
    budget: Duration,
    admit: impl FnOnce(&Headers) -> Result<(), u16>,
) -> io::Result<Result<Request, u16>> {
    let mut reader = BufReader::new(stream);
    let deadline = Instant::now() + budget;
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut head = Vec::new();
    // Scan buffered slices against a total cap: never an unbounded line on
    // untrusted input, and never a per-byte syscall loop.
    loop {
        if head.len() >= MAX_HEAD {
            return Ok(Err(431));
        }
        let rem = left();
        if rem.is_zero() {
            return Ok(Err(408));
        }
        if reader.buffer().is_empty() {
            reader.get_mut().set_read_timeout(Some(rem))?;
        }
        let buf = match reader.fill_buf() {
            Ok([]) => return Ok(Err(400)),
            Ok(buf) => buf,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Ok(Err(map_read_error(e)?)),
        };
        let room = MAX_HEAD - head.len();
        let take = buf.len().min(room);
        let prev_len = head.len();
        head.extend_from_slice(&buf[..take]);
        let search_from = prev_len.saturating_sub(3);
        if let Some(pos) = head[search_from..]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
        {
            let end = search_from + pos + 4;
            let consumed = end - prev_len;
            head.truncate(end);
            reader.consume(consumed);
            break;
        }
        reader.consume(take);
    }
    let Ok(head) = std::str::from_utf8(&head) else {
        return Ok(Err(400));
    };
    let mut lines = head.lines();
    if !lines
        .next()
        .is_some_and(|l| l.starts_with("POST ") && l.ends_with(" HTTP/1.1"))
    {
        return Ok(Err(401));
    }
    let mut headers = Headers::new();
    for line in lines.filter(|l| !l.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            return Ok(Err(400));
        };
        if headers
            .insert(name.to_ascii_lowercase(), value.trim().to_owned())
            .is_some()
        {
            return Ok(Err(400));
        }
    }
    if let Err(status) = admit(&headers) {
        return Ok(Err(status));
    }
    if headers.contains_key("transfer-encoding") {
        return Ok(Err(400));
    }
    let Some(length) = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    else {
        return Ok(Err(400));
    };
    if length > max {
        return Ok(Err(413));
    }
    let mut body = vec![0; length];
    let mut filled = 0;
    while filled < body.len() {
        let rem = left();
        if rem.is_zero() {
            return Ok(Err(408));
        }
        if reader.buffer().is_empty() {
            reader.get_mut().set_read_timeout(Some(rem))?;
        }
        match reader.read(&mut body[filled..]) {
            Ok(0) => return Ok(Err(400)),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Ok(Err(map_read_error(e)?)),
        }
    }
    Ok(Ok(Request { headers, body }))
}

/// Answers with `status`, and `json` as the body if there is one, then
/// closes.
pub fn respond(stream: &mut TcpStream, status: u16, json: Option<&[u8]>) -> io::Result<()> {
    let body = json.unwrap_or_default();
    let kind = if json.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    write!(
        stream,
        "HTTP/1.1 {status} Response\r\n{kind}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsFd, BorrowedFd};
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn read_maps_eof_mid_head_to_400() {
        let (mut client, mut server) = connected_pair();
        client.write_all(b"POST / HTTP/1.1\r\nHost: x\r\n").unwrap();
        drop(client);
        let got = read(&mut server, 1024, |_| Ok(())).unwrap();
        assert_eq!(got.unwrap_err(), 400);
    }

    #[test]
    fn read_maps_eof_mid_body_to_400() {
        let (mut client, mut server) = connected_pair();
        client
            .write_all(b"POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\nshort")
            .unwrap();
        drop(client);
        let got = read(&mut server, 1024, |_| Ok(())).unwrap();
        assert_eq!(got.unwrap_err(), 400);
    }

    #[test]
    fn read_maps_timeout_in_head_and_body_to_408() {
        let (_client, mut server) = connected_pair();
        let got =
            read_with_budget(&mut server, 1024, Duration::from_millis(80), |_| Ok(())).unwrap();
        assert_eq!(got.unwrap_err(), 408);

        let (mut client, mut server) = connected_pair();
        client
            .write_all(b"POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc")
            .unwrap();
        let got =
            read_with_budget(&mut server, 1024, Duration::from_millis(80), |_| Ok(())).unwrap();
        assert_eq!(got.unwrap_err(), 408);
    }

    #[test]
    fn read_handles_zero_budget_without_invalid_input() {
        let (_client, mut server) = connected_pair();
        let got = read_with_budget(&mut server, 1024, Duration::ZERO, |_| Ok(())).unwrap();
        assert_eq!(got.unwrap_err(), 408);
    }

    #[test]
    fn read_handles_split_header_terminator_and_pipelined_body() {
        let (mut client, mut server) = connected_pair();
        let writer = std::thread::spawn(move || {
            client
                .write_all(b"POST /hook HTTP/1.1\r\nContent-Length: 11\r\n\r")
                .unwrap();
            client.flush().unwrap();
            std::thread::sleep(Duration::from_millis(20));
            client.write_all(b"\nhello world").unwrap();
            client.flush().unwrap();
        });
        let req = read(&mut server, 1024, |_| Ok(())).unwrap().unwrap();
        writer.join().unwrap();
        assert_eq!(req.body, b"hello world");
    }

    #[test]
    fn read_accepts_head_at_exact_max_head_and_rejects_unterminated_max_head() {
        // Exact MAX_HEAD ending with `\r\n\r\n` succeeds and preserves body.
        let (mut client, mut server) = connected_pair();
        let prefix = "POST / HTTP/1.1\r\nContent-Length: 3\r\nX: ";
        let suffix = "\r\n\r\n";
        let pad = "a".repeat(MAX_HEAD - prefix.len() - suffix.len());
        let raw = format!("{prefix}{pad}{suffix}xyz");
        assert_eq!(raw.len(), MAX_HEAD + 3);
        let writer = std::thread::spawn(move || {
            client.write_all(raw.as_bytes()).unwrap();
        });
        let req = read(&mut server, 1024, |_| Ok(())).unwrap().unwrap();
        writer.join().unwrap();
        assert_eq!(req.body, b"xyz");

        // Exact MAX_HEAD without terminator returns 431 without waiting for more.
        let (mut client, mut server) = connected_pair();
        let start = "POST / HTTP/1.1\r\nX: ";
        let huge = format!("{start}{}", "x".repeat(MAX_HEAD - start.len()));
        assert_eq!(huge.len(), MAX_HEAD);
        client.write_all(huge.as_bytes()).unwrap();
        let got = read(&mut server, 1024, |_| Ok(())).unwrap();
        assert_eq!(got.unwrap_err(), 431);
    }

    struct FlakyListener {
        inner: TcpListener,
        fail_once: AtomicBool,
    }

    impl AsFd for FlakyListener {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.inner.as_fd()
        }
    }

    impl Listener for FlakyListener {
        type Stream = TcpStream;

        fn take(&self) -> io::Result<TcpStream> {
            if self.fail_once.swap(false, Ordering::SeqCst) {
                return Err(io::Error::other("simulated transient accept error"));
            }
            self.inner.take()
        }
    }

    #[test]
    fn serve_recovers_from_transient_accept_error_and_serves_clients() {
        let inner = TcpListener::bind("127.0.0.1:0").unwrap();
        inner.set_nonblocking(true).unwrap();
        let addr = inner.local_addr().unwrap();
        let listener = FlakyListener {
            inner,
            fail_once: AtomicBool::new(true),
        };
        let stop = Stop::new().unwrap();
        let stop_server = stop.clone();
        let server = std::thread::spawn(move || {
            serve_from(&listener, 4, &stop_server, |mut stream| {
                let _ = respond(&mut stream, 200, Some(b"ok"));
            });
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(reply.ends_with("\r\n\r\nok"), "{reply}");

        stop.ask();
        server.join().unwrap();
    }
}
