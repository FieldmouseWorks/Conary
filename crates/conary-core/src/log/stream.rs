//! Streaming line-by-line reading and verification of `ops.jsonl` with a fixed
//! 64 KiB `BufReader` buffer and O(1) memory overhead.
//!
//! Every complete `\n`-terminated line is hashed into the caller's running
//! `blake3::Hasher`, verified for id, signature (unless covered by a valid
//! [`Mark`]), and hash-chain linkage, and handed straight to the caller's sink
//! without buffering the file or every [`Op`] in memory.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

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

/// Checks whether `mark` vouches for `0..mark.len()` of `file` under `key` by
/// streaming those bytes in 64 KiB chunks.
fn check_mark(
    file: &mut File,
    mark: Option<&Mark>,
    key: &VerifyingKey,
) -> io::Result<Option<(u64, blake3::Hash)>> {
    let Some(m) = mark else {
        return Ok(None);
    };
    if m.len() == 0 {
        return Ok(None);
    }
    let len = m.len() as u64;
    let Some(hash) = hash_first(file, len)? else {
        return Ok(None);
    };
    if m.verify_hash(&hash, key) {
        Ok(Some((len, hash)))
    } else {
        Ok(None)
    }
}

/// Streams and verifies lines from the current position of `file` (at offset
/// `from`, after `before` ops whose last id is `parent`). With `marked`, no
/// line's signature is checked: its caller vouches for these exact bytes
/// otherwise, as a sealed segment's signed hash does.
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_from<E: From<LogError>>(
    file: impl Read,
    key: &VerifyingKey,
    before: usize,
    parent: Option<OpId>,
    hasher: &mut blake3::Hasher,
    include_tail: bool,
    marked: bool,
    mut sink: impl FnMut(usize, Op) -> Result<(), E>,
) -> Result<Streamed, E> {
    let mut reader = BufReader::with_capacity(BUF_SIZE, file);
    let mut line = Vec::new();
    let mut whole_len: u64 = 0;
    let mut total_len: u64 = 0;
    let mut count: usize = 0;
    let mut last = parent;

    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .map_err(LogError::from)?;
        if n == 0 {
            return Ok(Streamed {
                whole_len,
                total_len,
                unterminated: Vec::new(),
                tail: Tail::Whole,
                count,
                last,
            });
        }
        total_len += n as u64;
        if line.ends_with(b"\n") {
            hasher.update(&line);
            whole_len += n as u64;
            let raw = &line[..line.len() - 1];
            let seq = before + count + 1;
            let op = verify_line(seq, raw, last, key, marked)?;
            last = Some(op.id);
            count += 1;
            sink(seq, op)?;
        } else if !include_tail {
            // Trailing non-newline bytes are left for the locked open.
            return Ok(Streamed {
                whole_len,
                total_len: whole_len,
                unterminated: Vec::new(),
                tail: Tail::Whole,
                count,
                last,
            });
        } else if is_cut_short(&line) {
            return Ok(Streamed {
                whole_len,
                total_len,
                unterminated: Vec::new(),
                tail: Tail::Torn { at: whole_len },
                count,
                last,
            });
        } else {
            let seq = before + count + 1;
            let op = verify_line(seq, &line, last, key, false)?;
            last = Some(op.id);
            count += 1;
            sink(seq, op)?;
            return Ok(Streamed {
                whole_len,
                total_len,
                unterminated: line,
                tail: Tail::Unterminated,
                count,
                last,
            });
        }
    }
}

/// Streams and verifies an entire log file from byte 0, its first line the
/// op after `start`, honoring `mark` when its signed BLAKE3 prefix matches
/// the exact bytes read.
///
/// `make_state` builds the sink's state (called once in the normal case, and a
/// second time without `mark` only if the marked prefix changed mid-read,
/// preventing any TOCTOU bypass of signature verification).
pub(crate) fn stream_whole<S, E: From<LogError>>(
    file: &mut File,
    key: &VerifyingKey,
    mark: Option<&Mark>,
    start: Option<Anchor>,
    include_tail: bool,
    mut make_state: impl FnMut() -> Result<S, E>,
    mut on_op: impl FnMut(&mut S, usize, Op) -> Result<(), E>,
) -> Result<(Streamed, blake3::Hasher, S), E> {
    let checked_mark = check_mark(file, mark, key).map_err(LogError::from)?;
    #[cfg(test)]
    tests::after_check_mark();
    if let Some((marked_len, expected_hash)) = checked_mark {
        file.seek(SeekFrom::Start(0)).map_err(LogError::from)?;
        match stream_whole_marked(
            file,
            key,
            start,
            marked_len,
            &expected_hash,
            include_tail,
            &mut make_state,
            &mut on_op,
        )? {
            Some(done) => return Ok(done),
            None => {
                // Marked prefix changed between pass 1 and pass 2 (TOCTOU):
                // re-verify from byte 0 with every signature checked.
            }
        }
    }

    file.seek(SeekFrom::Start(0)).map_err(LogError::from)?;
    let mut hasher = blake3::Hasher::new();
    let mut state = make_state()?;
    let (before, parent) = start.map_or((0, None), |s| (s.seq, Some(s.op)));
    let streamed = stream_from(
        &mut *file,
        key,
        before,
        parent,
        &mut hasher,
        include_tail,
        false,
        |seq, op| on_op(&mut state, seq, op),
    )?;
    Ok((streamed, hasher, state))
}

/// Attempts a single marked streaming pass from byte 0, re-confirming that the
/// exact bytes read in `0..marked_len` still hash to `expected_hash`. Returns
/// `Ok(None)` if the prefix differed or ended short of `marked_len`.
#[allow(clippy::too_many_arguments)]
fn stream_whole_marked<S, E: From<LogError>>(
    file: &mut File,
    key: &VerifyingKey,
    start: Option<Anchor>,
    marked_len: u64,
    expected_hash: &blake3::Hash,
    include_tail: bool,
    make_state: &mut impl FnMut() -> Result<S, E>,
    on_op: &mut impl FnMut(&mut S, usize, Op) -> Result<(), E>,
) -> Result<Option<(Streamed, blake3::Hasher, S)>, E> {
    let mut reader = BufReader::with_capacity(BUF_SIZE, file);
    let mut hasher = blake3::Hasher::new();
    let mut state = make_state()?;
    let mut line = Vec::new();
    let mut whole_len: u64 = 0;
    let mut total_len: u64 = 0;
    let mut count: usize = 0;
    let (before, mut last) = start.map_or((0, None), |s| (s.seq, Some(s.op)));
    let mut mark_confirmed = false;

    loop {
        line.clear();
        let n = reader
            .read_until(b'\n', &mut line)
            .map_err(LogError::from)?;
        if n == 0 {
            if !mark_confirmed {
                return Ok(None);
            }
            return Ok(Some((
                Streamed {
                    whole_len,
                    total_len,
                    unterminated: Vec::new(),
                    tail: Tail::Whole,
                    count,
                    last,
                },
                hasher,
                state,
            )));
        }
        total_len += n as u64;
        if line.ends_with(b"\n") {
            let prev_len = whole_len;
            whole_len += n as u64;
            if !mark_confirmed && whole_len >= marked_len {
                let split = (marked_len - prev_len) as usize;
                hasher.update(&line[..split]);
                if hasher.finalize() != *expected_hash {
                    return Ok(None);
                }
                mark_confirmed = true;
                hasher.update(&line[split..]);
            } else {
                hasher.update(&line);
            }
            let raw = &line[..line.len() - 1];
            let seq = before + count + 1;
            let marked = whole_len <= marked_len;
            let op = verify_line(seq, raw, last, key, marked)?;
            last = Some(op.id);
            count += 1;
            on_op(&mut state, seq, op)?;
        } else if !include_tail {
            if !mark_confirmed {
                return Ok(None);
            }
            return Ok(Some((
                Streamed {
                    whole_len,
                    total_len: whole_len,
                    unterminated: Vec::new(),
                    tail: Tail::Whole,
                    count,
                    last,
                },
                hasher,
                state,
            )));
        } else {
            // Trailing non-newline bytes: if the mark wasn't already confirmed
            // within the complete `\n`-terminated prefix, fall back to unmarked.
            if !mark_confirmed {
                return Ok(None);
            }
            if is_cut_short(&line) {
                return Ok(Some((
                    Streamed {
                        whole_len,
                        total_len,
                        unterminated: Vec::new(),
                        tail: Tail::Torn { at: whole_len },
                        count,
                        last,
                    },
                    hasher,
                    state,
                )));
            }
            let seq = before + count + 1;
            let op = verify_line(seq, &line, last, key, false)?;
            last = Some(op.id);
            count += 1;
            on_op(&mut state, seq, op)?;
            return Ok(Some((
                Streamed {
                    whole_len,
                    total_len,
                    unterminated: line,
                    tail: Tail::Unterminated,
                    count,
                    last,
                },
                hasher,
                state,
            )));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;

    thread_local! {
        static AFTER_CHECK_MARK: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    pub(super) fn after_check_mark() {
        let hook = AFTER_CHECK_MARK.with(|cell| cell.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(crate) struct HookGuard;

    impl Drop for HookGuard {
        fn drop(&mut self) {
            AFTER_CHECK_MARK.with(|cell| {
                cell.borrow_mut().take();
            });
        }
    }

    /// Runs `f` once on this thread right after `check_mark` confirms a
    /// verified prefix and before `stream_whole_marked` reads it.
    pub(crate) fn on_after_check_mark(f: impl FnOnce() + 'static) -> HookGuard {
        AFTER_CHECK_MARK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(f));
        });
        HookGuard
    }
}
