//! Streaming line-by-line reading and verification of `ops.jsonl` with a fixed
//! 64 KiB `BufReader` buffer and O(1) memory overhead.
//!
//! Every complete `\n`-terminated line is hashed into the caller's running
//! `blake3::Hasher`, verified for id, signature (unless covered by a valid
//! [`Mark`]), and hash-chain linkage, and handed straight to the caller's sink
//! without buffering the file or every [`Op`] in memory.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;

use ed25519_dalek::VerifyingKey;

use crate::id::OpId;
use crate::op::Op;

use super::verified::Mark;
use super::{Anchor, LogError, Tail, is_cut_short, verify_line};

/// Buffer capacity for streaming log reads and prefix hashing (64 KiB).
pub(crate) const BUF_SIZE: usize = 64 * 1024;

/// Summary of what [`stream_from`] read and verified from a starting offset.
pub(crate) struct Streamed {
    /// Bytes of complete `\n`-terminated lines verified from the starting offset.
    pub whole_len: u64,
    /// Total bytes read from the starting offset (complete lines + trailing bytes).
    pub total_len: u64,
    /// Trailing complete unterminated line bytes (non-empty only when
    /// `tail == Tail::Unterminated`).
    pub unterminated: Vec<u8>,
    pub tail: Tail,
    /// Number of ops emitted to the sink (including a valid unterminated tail
    /// when `include_tail` is true).
    pub count: usize,
    /// The last op id verified, or `parent` if none were emitted.
    pub last: Option<OpId>,
    /// The last line taken without its signature checked, if any was.
    pub unchecked: Option<Unchecked>,
    /// BLAKE3 of the bytes read up to where lines stopped being taken
    /// unchecked, when a hasher was given and the read got that far.
    pub prefix: Option<blake3::Hash>,
}

/// The last line a read took without checking its signature: where it
/// ends, from where the read started, its seq and its id, which chains to
/// every line before it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Unchecked {
    pub end: u64,
    pub seq: usize,
    pub id: OpId,
}

/// Checks whether the first `len` bytes of `file` hash to `expected` under
/// BLAKE3, returning the running [`blake3::Hasher`] on a match so the caller
/// can continue hashing bytes appended after `len`. Leaves `file` positioned
/// at `len` when returning `Ok(Some(_))`.
pub(crate) fn prefix_hasher(
    file: &mut File,
    len: u64,
    expected: &blake3::Hash,
) -> io::Result<Option<blake3::Hasher>> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = blake3::Hasher::new();
    let mut remaining = len;
    let mut buf = [0u8; BUF_SIZE];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = match file.read(&mut buf[..want]) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    if hasher.finalize() == *expected {
        Ok(Some(hasher))
    } else {
        Ok(None)
    }
}

/// Computes the BLAKE3 digest of the first `len` bytes of `file` in 64 KiB
/// chunks, returning `Ok(None)` if EOF is reached before `len` bytes.
pub(crate) fn hash_first(file: &mut File, len: u64) -> io::Result<Option<blake3::Hash>> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = blake3::Hasher::new();
    let mut remaining = len;
    let mut buf = [0u8; BUF_SIZE];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = match file.read(&mut buf[..want]) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(Some(hasher.finalize()))
}

/// Streams and verifies lines from the current position of `file` (at offset
/// `from`, after `before` ops whose last id is `parent`), every signature
/// checked.
///
/// When `include_tail` is `false`, any trailing bytes without a final `\n` are
/// ignored (for unlocked `prepare`, where a concurrent writer may still be
/// finishing the line). When `include_tail` is `true`, a torn JSON tail is
/// ignored and recorded as [`Tail::Torn`], a complete valid unterminated line
/// is emitted and recorded as [`Tail::Unterminated`], and corrupt trailing
/// bytes return [`LogError::Corrupt`].
///
/// `hasher` is updated with every complete `\n`-terminated line read from
/// `from` (and NOT with torn or unterminated trailing bytes).
pub(crate) fn stream_from<E: From<LogError>>(
    file: impl Read,
    key: &VerifyingKey,
    before: usize,
    parent: Option<OpId>,
    hasher: &mut blake3::Hasher,
    include_tail: bool,
    sink: impl FnMut(usize, Op) -> Result<(), E>,
) -> Result<Streamed, E> {
    stream_lines(
        file,
        key,
        before,
        parent,
        Some(hasher),
        include_tail,
        0,
        sink,
    )
}

/// [`stream_from`], but for the lines in the first `unchecked` bytes read,
/// whose signatures aren't checked: its caller vouches for those bytes
/// otherwise, as a sealed segment's signed hash or a mark does, and holds
/// them to it once they're read. `hasher`, when there is one, also gives
/// the hash of those bytes ([`Streamed::prefix`]).
#[allow(clippy::too_many_arguments)]
pub(super) fn stream_lines<E: From<LogError>>(
    file: impl Read,
    key: &VerifyingKey,
    before: usize,
    parent: Option<OpId>,
    mut hasher: Option<&mut blake3::Hasher>,
    include_tail: bool,
    unchecked: u64,
    mut sink: impl FnMut(usize, Op) -> Result<(), E>,
) -> Result<Streamed, E> {
    let mut reader = BufReader::with_capacity(BUF_SIZE, file);
    let mut line = Vec::new();
    let mut read = Streamed {
        whole_len: 0,
        total_len: 0,
        unterminated: Vec::new(),
        tail: Tail::Whole,
        count: 0,
        last: parent,
        unchecked: None,
        prefix: None,
    };
    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .map_err(LogError::from)?;
        if n == 0 {
            return Ok(read);
        }
        let seq = before + read.count + 1;
        if line.ends_with(b"\n") {
            let start = read.whole_len;
            read.total_len += n as u64;
            read.whole_len += n as u64;
            if let Some(h) = hasher.as_deref_mut() {
                if start < unchecked && unchecked < read.whole_len {
                    let split = (unchecked - start) as usize;
                    h.update(&line[..split]);
                    read.prefix = Some(h.finalize());
                    h.update(&line[split..]);
                } else {
                    h.update(&line);
                    if read.whole_len == unchecked {
                        read.prefix = Some(h.finalize());
                    }
                }
            }
            let taken = read.whole_len <= unchecked;
            let op = verify_line(seq, &line[..line.len() - 1], read.last, key, taken)?;
            if taken {
                read.unchecked = Some(Unchecked {
                    end: read.whole_len,
                    seq,
                    id: op.id,
                });
            }
            read.last = Some(op.id);
            read.count += 1;
            sink(seq, op)?;
        } else if !include_tail {
            // Trailing non-newline bytes are left for the locked open.
            return Ok(read);
        } else if is_cut_short(&line) {
            read.total_len += n as u64;
            read.tail = Tail::Torn { at: read.whole_len };
            return Ok(read);
        } else {
            read.total_len += n as u64;
            let op = verify_line(seq, &line, read.last, key, false)?;
            read.last = Some(op.id);
            read.count += 1;
            sink(seq, op)?;
            read.unterminated = line;
            read.tail = Tail::Unterminated;
            return Ok(read);
        }
    }
}

/// Streams and verifies an entire log file from byte 0, its first line the
/// op after `start`, in one pass, `make_state` making the sink's state
/// before it.
///
/// The lines `mark` covers are taken without their signatures checked and
/// hashed as they're read; once they're all read, the mark must vouch for
/// that hash. When it doesn't (a mark for bytes since cut, rewritten or
/// never there), the lines taken on its word are read again, every
/// signature checked, and must be the very lines taken: so nothing is
/// taken back, and `make_state` runs once. A file changed under the read
/// fails it.
pub(crate) fn stream_whole<S, E: From<LogError>>(
    file: &mut File,
    key: &VerifyingKey,
    mark: Option<&Mark>,
    start: Option<Anchor>,
    include_tail: bool,
    make_state: impl FnOnce() -> Result<S, E>,
    mut on_op: impl FnMut(&mut S, usize, Op) -> Result<(), E>,
) -> Result<(Streamed, blake3::Hasher, S), E> {
    // A mark for more than the file holds vouches for none of it.
    let size = file.metadata().map_err(LogError::from)?.len();
    let trusted = mark
        .map(|m| m.len() as u64)
        .filter(|&len| len <= size)
        .unwrap_or(0);
    #[cfg(test)]
    if trusted > 0 {
        tests::at(tests::Stage::Trusting);
    }
    file.seek(SeekFrom::Start(0)).map_err(LogError::from)?;
    let mut hasher = blake3::Hasher::new();
    let mut state = make_state()?;
    let (before, parent) = start.map_or((0, None), |s| (s.seq, Some(s.op)));
    let streamed = stream_lines(
        &mut *file,
        key,
        before,
        parent,
        Some(&mut hasher),
        include_tail,
        trusted,
        |seq, op| on_op(&mut state, seq, op),
    )?;
    if let (Some(taken), Some(mark)) = (streamed.unchecked, mark)
        && !streamed.prefix.is_some_and(|h| mark.verify_hash(&h, key))
    {
        #[cfg(test)]
        tests::at(tests::Stage::Rechecking);
        recheck(file, key, before, parent, taken)?;
    }
    Ok((streamed, hasher, state))
}

/// Reads the lines a read took without their signatures again, from the
/// start of `file`, every signature checked, and holds them to the ones
/// taken: as many, ending where they did, the last with the id the last
/// taken had, which chains to every one before it. Reads where it's told,
/// so `file`'s position stays where the read left it.
fn recheck(
    file: &File,
    key: &VerifyingKey,
    before: usize,
    parent: Option<OpId>,
    taken: Unchecked,
) -> Result<(), LogError> {
    let again = stream_lines(
        ReadAt { file, at: 0 }.take(taken.end),
        key,
        before,
        parent,
        None,
        false,
        0,
        |_, _| Ok::<(), LogError>(()),
    )?;
    if again.whole_len == taken.end
        && before + again.count == taken.seq
        && again.last == Some(taken.id)
    {
        Ok(())
    } else {
        Err(LogError::Corrupt {
            line: taken.seq,
            reason: "the log changed while it was read".into(),
        })
    }
}

/// Hashes and counts every byte read through it, and keeps the first error
/// its reader gave, which a reader of it may have swallowed.
pub(super) struct Hashing<R> {
    inner: R,
    pub(super) hasher: blake3::Hasher,
    pub(super) len: u64,
    pub(super) failed: Option<io::Error>,
}

impl<R> Hashing<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            len: 0,
            failed: None,
        }
    }
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => {
                self.hasher.update(&buf[..n]);
                self.len += n as u64;
                Ok(n)
            }
            Err(e) => {
                if e.kind() != io::ErrorKind::Interrupted && self.failed.is_none() {
                    self.failed = Some(io::Error::new(e.kind(), e.to_string()));
                }
                Err(e)
            }
        }
    }
}

/// Reads `file` from `at` on, by position: its own offset never moves.
struct ReadAt<'f> {
    file: &'f File,
    at: u64,
}

impl Read for ReadAt<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read_at(buf, self.at)?;
        self.at += n as u64;
        Ok(n)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;

    /// Where in [`super::stream_whole`] a hook runs.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Stage {
        /// It's decided to take what the mark covers on its word, and
        /// hasn't read any of it.
        Trusting,
        /// The mark didn't vouch for what was read, which is about to be
        /// read again.
        Rechecking,
    }

    /// What runs, and where.
    type Hook = (Stage, Box<dyn FnOnce()>);

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn at(stage: Stage) {
        let hook =
            HOOK.with_borrow_mut(|hook| hook.take_if(|(at, _)| *at == stage).map(|(_, then)| then));
        if let Some(then) = hook {
            then();
        }
    }

    pub(crate) struct HookGuard;

    impl Drop for HookGuard {
        fn drop(&mut self) {
            HOOK.with_borrow_mut(|hook| hook.take());
        }
    }

    /// Runs `then` once on this thread, the next time a read of a whole
    /// log gets to `stage`.
    pub(crate) fn on(stage: Stage, then: impl FnOnce() + 'static) -> HookGuard {
        HOOK.set(Some((stage, Box::new(then))));
        HookGuard
    }
}
