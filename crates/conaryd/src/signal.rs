//! How conaryd stops: SIGTERM or SIGINT asks every role it runs to stop
//! ([`Stop`]). Each takes nothing new, lets what it's running end, and drops
//! what it holds, so the flow's `flow.db` takes its write-ahead log back
//! before conaryd exits 0. A second signal ends conaryd at once, by that
//! signal, as it would have ended with no handler.
//!
//! Handlers, never a blocked mask: `sigwait` and `signalfd` need the signals
//! blocked in every thread, and a process conaryd starts (the flow's
//! workers, a token command) inherits the mask, so each would ignore the
//! service manager's SIGTERM. A handler goes back to the default in a child
//! as it execs.

use std::collections::BTreeMap;
use std::io::{self, PipeReader, PipeWriter, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rustix::event::{PollFd, PollFlags, poll};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use signal_hook::low_level;

/// A request to stop, shared by everything that waits for one. Once asked,
/// it stays asked.
#[derive(Clone)]
pub struct Stop(Arc<Inner>);

struct Inner {
    /// Reads to its end once a stop is asked, so an accept loop waits on it
    /// and its listener at once ([`Stop::accept`]).
    asked: PipeReader,
    state: Mutex<State>,
}

struct State {
    /// Dropped as a stop is asked, which ends `asked`.
    ask: Option<PipeWriter>,
    /// Run once, as a stop is asked: what waits on something else than a
    /// listener (the flow's worker, on its mailbox).
    hooks: Vec<Box<dyn FnOnce() + Send>>,
}

impl Stop {
    /// A stop nothing has asked for yet.
    pub fn new() -> io::Result<Self> {
        let (asked, ask) = io::pipe()?;
        Ok(Self(Arc::new(Inner {
            asked,
            state: Mutex::new(State {
                ask: Some(ask),
                hooks: Vec::new(),
            }),
        })))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks everything waiting on this stop to stop. Asking again does
    /// nothing.
    pub fn ask(&self) {
        let hooks = {
            let mut state = self.state();
            if state.ask.take().is_none() {
                return;
            }
            std::mem::take(&mut state.hooks)
        };
        for hook in hooks {
            hook();
        }
    }

    /// Whether a stop has been asked.
    pub fn asked(&self) -> bool {
        self.state().ask.is_none()
    }

    /// Runs `hook` once a stop is asked: now, if one has been.
    pub fn on_ask(&self, hook: impl FnOnce() + Send + 'static) {
        let mut state = self.state();
        if state.ask.is_some() {
            state.hooks.push(Box::new(hook));
            return;
        }
        drop(state);
        hook();
    }

    /// The next connection to `listener`, which must not block, or `None`
    /// once a stop is asked. The connection blocks, as one taken from a
    /// blocking listener does.
    pub fn accept<L: Listener>(&self, listener: &L) -> io::Result<Option<L::Stream>> {
        loop {
            let mut ready = [
                PollFd::new(listener, PollFlags::IN),
                PollFd::new(&self.0.asked, PollFlags::IN),
            ];
            match poll(&mut ready, None) {
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
            if !ready[1].revents().is_empty() {
                return Ok(None);
            }
            match listener.take() {
                Ok(stream) => return Ok(Some(stream)),
                // It went before it was taken.
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
    }
}

/// A listener a [`Stop`] accepts from.
pub trait Listener: AsFd {
    type Stream;
    /// Its next connection, set to block: one taken from a listener that
    /// doesn't may not either (as on macOS).
    fn take(&self) -> io::Result<Self::Stream>;
}

impl Listener for TcpListener {
    type Stream = TcpStream;
    fn take(&self) -> io::Result<TcpStream> {
        let (stream, _) = self.accept()?;
        stream.set_nonblocking(false)?;
        Ok(stream)
    }
}

impl Listener for UnixListener {
    type Stream = UnixStream;
    fn take(&self) -> io::Result<UnixStream> {
        let (stream, _) = self.accept()?;
        stream.set_nonblocking(false)?;
        Ok(stream)
    }
}

/// A [`Stop`] that SIGTERM and SIGINT ask, heard on a thread of its own.
/// A second signal ends conaryd at once, by that signal.
pub fn on_signals() -> io::Result<Stop> {
    let stop = Stop::new()?;
    let mut signals = Signals::new([SIGTERM, SIGINT])?;
    let asking = stop.clone();
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            // Asked first, and logged without panicking: a log that can't be
            // written mustn't end this thread with the handlers still in
            // place, leaving the signals doing nothing.
            let mut heard = signals.forever();
            if let Some(signal) = heard.next() {
                asking.ask();
                let _ = writeln!(
                    io::stderr(),
                    "conaryd: {}: stopping once what it's running ends; another signal stops it now",
                    name(signal)
                );
            }
            if let Some(signal) = heard.next() {
                let _ = writeln!(io::stderr(), "conaryd: {}: stopping now", name(signal));
                // As the signal would have with no handler: conaryd ends by
                // it, its work cut off.
                if let Err(e) = low_level::emulate_default_handler(signal) {
                    let _ = writeln!(io::stderr(), "conaryd: ending by {}: {e}", name(signal));
                }
                std::process::exit(1);
            }
        })?;
    Ok(stop)
}

fn name(signal: i32) -> &'static str {
    low_level::signal_name(signal).unwrap_or("a signal")
}

/// The connections a Unix socket server has open, so a stop can end their
/// reading: a request being answered is answered, and an idle connection
/// ends instead of waiting out its idle time.
#[derive(Default)]
pub(crate) struct Reading(Mutex<(u64, BTreeMap<u64, UnixStream>)>);

impl Reading {
    fn open(&self) -> MutexGuard<'_, (u64, BTreeMap<u64, UnixStream>)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps a handle on `stream` until the guard it returns drops.
    pub(crate) fn track(&self, stream: &UnixStream) -> io::Result<Tracked<'_>> {
        let handle = stream.try_clone()?;
        let mut open = self.open();
        let id = open.0;
        open.0 += 1;
        open.1.insert(id, handle);
        Ok(Tracked { reading: self, id })
    }

    /// Ends the reading of every connection still open.
    pub(crate) fn end(&self) {
        for stream in self.open().1.values() {
            // One its client closed already is done reading.
            let _ = stream.shutdown(Shutdown::Read);
        }
    }
}

/// A connection [`Reading`] tracks, until it's dropped.
pub(crate) struct Tracked<'a> {
    reading: &'a Reading,
    id: u64,
}

impl Drop for Tracked<'_> {
    fn drop(&mut self) {
        self.reading.open().1.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::Duration;

    #[test]
    fn a_stop_ends_an_accept_and_runs_its_hooks_once() {
        let stop = Stop::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let ran = tx.clone();
        stop.on_ask(move || ran.send("hook").unwrap());
        let accepting = stop.clone();
        let accepted = std::thread::spawn(move || {
            let mut taken = 0;
            while let Some(mut stream) = accepting.accept(&listener).unwrap() {
                taken += 1;
                // Taken to block, whatever the listener does.
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                tx.send("taken").unwrap();
            }
            taken
        });
        TcpStream::connect(addr).unwrap().write_all(b"x").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("taken"));
        assert!(!stop.asked());
        stop.ask();
        stop.ask();
        assert!(stop.asked());
        assert_eq!(accepted.join().unwrap(), 1);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("hook"));
        // Asked already, a hook runs at once.
        let (late, heard) = std::sync::mpsc::channel();
        stop.on_ask(move || late.send(()).unwrap());
        assert_eq!(heard.try_recv(), Ok(()));
        assert!(rx.try_recv().is_err(), "a hook ran twice");
    }

    #[test]
    fn ending_reading_ends_an_idle_connection_and_forgets_a_closed_one() {
        let reading = Reading::default();
        let (ours, theirs) = UnixStream::pair().unwrap();
        let tracked = reading.track(&ours).unwrap();
        {
            let (gone, _) = UnixStream::pair().unwrap();
            let _closed = reading.track(&gone).unwrap();
        }
        assert_eq!(reading.open().1.len(), 1);
        let idle = std::thread::spawn(move || {
            let mut line = Vec::new();
            (&ours).read_to_end(&mut line).map(|_| line)
        });
        reading.end();
        assert_eq!(idle.join().unwrap().unwrap(), b"");
        drop(tracked);
        assert!(reading.open().1.is_empty());
        drop(theirs);
    }
}
