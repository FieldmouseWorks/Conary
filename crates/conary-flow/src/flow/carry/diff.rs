//! Whole-diff parsing and shifted-hunk verification for [`super::kept`].
//!
//! A unified diff from `A` to `B`, read whole against the same comparison's
//! file list, specifies `B` from `A` completely: every line outside a hunk is
//! copied from `A`, and every hunk replaces its old range with its new lines.
//!
//! When the base advances from `B_then` to `B_now` (`B_then` an ancestor of
//! `B_now`) and edits a file the PR also edits:
//! - every base hunk in that file must be strictly non-overlapping and
//!   non-adjacent with every PR hunk, and outside every PR hunk's context;
//! - the blob ids must chain (`then.old ~ base.old`, `base.new ~ now.old`)
//!   with the same pre-image mode and a pure in-place text edit on the base;
//! - every PR hunk in `now` must hold the exact same counts and lines as in
//!   `then`, with both `old_start` and `new_start` shifted by the exact sum of
//!   line-count deltas of the base hunks strictly above it.
//!
//! Together with `merged` and a 1-to-1 section match across the whole diff,
//! that proves both that the PR's hunks are identical at shifted positions and
//! that the new head's tree is git's clean three-way merge of the judged change
//! onto `B_now`.
use std::collections::BTreeMap;

use conary_core::policy::Paths;

/// Why a diff whose hunk ran out of lines, or held a line its header doesn't
/// count, isn't whole.
const SHORT: &str = "a hunk of GitHub's diff doesn't hold the lines its header counts";

/// Why a section that changes a file's content without naming its blobs
/// can't prove the change is the same.
const UNNAMED: &str = "a file GitHub's diff changes doesn't name its blobs";

/// Parsed `index <old>..<new>[ <mode>]` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Index<'a> {
    pub old: &'a str,
    pub new: &'a str,
    pub mode: Option<&'a str>,
}

impl<'a> Index<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let rest = line.strip_prefix("index ")?;
        let (blobs, mode) = match rest.split_once(' ') {
            Some((blobs, mode)) => {
                if mode.is_empty() || mode.contains(' ') || !is_mode(mode) {
                    return None;
                }
                (blobs, Some(mode))
            }
            None => (rest, None),
        };
        let (old, new) = blobs.split_once("..")?;
        if !is_blob_id(old) || !is_blob_id(new) {
            return None;
        }
        Some(Self { old, new, mode })
    }
}

/// One unified-diff hunk with its line numbers, exact body lines, and edited
/// old-file span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Hunk<'a> {
    pub old_start: u64,
    pub old_count: u64,
    pub new_start: u64,
    pub new_count: u64,
    pub lines: Vec<&'a str>,
    /// 1-based half-open `[start, end)` span of `-`/`+` operations in old-file
    /// coordinates; a pure insertion before line `c` has `(c, c)`.
    pub edit_span: Option<(u64, u64)>,
}

impl Hunk<'_> {
    fn old_span(&self) -> Option<(u64, u64)> {
        if self.old_count == 0 {
            let at = self.old_start.checked_add(1)?;
            Some((at, at))
        } else {
            Some((self.old_start, self.old_start.checked_add(self.old_count)?))
        }
    }

    fn new_span(&self) -> Option<(u64, u64)> {
        if self.new_count == 0 {
            let at = self.new_start.checked_add(1)?;
            Some((at, at))
        } else {
            Some((self.new_start, self.new_start.checked_add(self.new_count)?))
        }
    }

    fn delta(&self) -> i128 {
        i128::from(self.new_count) - i128::from(self.old_count)
    }
}

/// One file section of a whole unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Section<'a> {
    pub raw: &'a str,
    pub header: &'a str,
    pub paths: Option<(&'a str, &'a str)>,
    pub index: Option<Index<'a>>,
    pub binary: bool,
    pub old_mode: Option<&'a str>,
    pub new_mode: Option<&'a str>,
    pub new_file_mode: Option<&'a str>,
    pub deleted_file_mode: Option<&'a str>,
    pub rename_from: Option<&'a str>,
    pub rename_to: Option<&'a str>,
    pub copy_from: Option<&'a str>,
    pub copy_to: Option<&'a str>,
    pub minus: Option<&'a str>,
    pub plus: Option<&'a str>,
    pub hunks: Vec<Hunk<'a>>,
}

impl<'a> Section<'a> {
    fn new(header: &'a str) -> Self {
        Self {
            raw: "",
            header,
            paths: None,
            index: None,
            binary: false,
            old_mode: None,
            new_mode: None,
            new_file_mode: None,
            deleted_file_mode: None,
            rename_from: None,
            rename_to: None,
            copy_from: None,
            copy_to: None,
            minus: None,
            plus: None,
            hunks: Vec::new(),
        }
    }

    fn finish(&mut self, raw: &'a str) {
        self.raw = raw;
        self.paths = self.extract_paths();
    }

    fn extract_paths(&self) -> Option<(&'a str, &'a str)> {
        if let (Some(from), Some(to)) = (self.rename_from, self.rename_to) {
            return self.check_pair(from, to);
        }
        if let (Some(from), Some(to)) = (self.copy_from, self.copy_to) {
            return self.check_pair(from, to);
        }
        if self.rename_from.is_some()
            || self.rename_to.is_some()
            || self.copy_from.is_some()
            || self.copy_to.is_some()
        {
            return None;
        }
        if let (Some(minus), Some(plus)) = (self.minus, self.plus) {
            let from = minus.strip_prefix("--- ")?;
            let to = plus.strip_prefix("+++ ")?;
            let path = match (from, to) {
                ("/dev/null", t) => t.strip_prefix("b/")?,
                (f, "/dev/null") => f.strip_prefix("a/")?,
                (f, t) => {
                    let f = f.strip_prefix("a/")?;
                    let t = t.strip_prefix("b/")?;
                    if f != t {
                        return None;
                    }
                    f
                }
            };
            if path.is_empty() || path.starts_with('"') {
                return None;
            }
            let expected = same_path_header(self.header)?;
            return (expected == path).then_some((path, path));
        }
        if self.minus.is_some() || self.plus.is_some() {
            return None;
        }
        let path = same_path_header(self.header)?;
        Some((path, path))
    }

    fn check_pair(&self, from: &'a str, to: &'a str) -> Option<(&'a str, &'a str)> {
        if from.is_empty() || to.is_empty() || from.starts_with('"') || to.starts_with('"') {
            return None;
        }
        let rest = self.header.strip_prefix("diff --git a/")?;
        let rest = rest.strip_prefix(from)?;
        let rest = rest.strip_prefix(" b/")?;
        if rest != to {
            return None;
        }
        if let Some(minus) = self.minus
            && minus.strip_prefix("--- a/") != Some(from)
        {
            return None;
        }
        if let Some(plus) = self.plus
            && plus.strip_prefix("+++ b/") != Some(to)
        {
            return None;
        }
        Some((from, to))
    }

    /// Whether this section is a pure in-place text modification (no mode,
    /// rename, copy, add, delete, or binary change).
    fn is_pure_text_edit(&self) -> bool {
        !self.binary
            && self.old_mode.is_none()
            && self.new_mode.is_none()
            && self.new_file_mode.is_none()
            && self.deleted_file_mode.is_none()
            && self.rename_from.is_none()
            && self.rename_to.is_none()
            && self.copy_from.is_none()
            && self.copy_to.is_none()
            && self
                .index
                .is_some_and(|i| !is_zero_blob(i.old) && !is_zero_blob(i.new))
            && !self.hunks.is_empty()
            && hunks_ordered(&self.hunks)
    }
}

/// What the base comparison (`B_then..B_now`) must confirm before `then` can
/// carry to `now`.
pub(super) struct Plan<'a> {
    /// Paths that the base must NOT have touched at all (rename/mode-only
    /// sections, exact-match sections, and rename+edit targets).
    pub untouched: Vec<&'a str>,
    /// Section pairs `(then, now)` whose text hunks shifted and must be proven
    /// against the base's own diff.
    pub shifted: Vec<(&'a Section<'a>, &'a Section<'a>)>,
}

/// Parses `diff` and validates that it is whole against `files`: one section
/// for each of `files` (which GitHub listed in full), every hunk holding the
/// lines its header counts, every content-changing section naming its blobs,
/// and no stray or out-of-place lines.
pub(super) fn parse<'a>(diff: &'a str, files: &Paths) -> Result<Vec<Section<'a>>, &'static str> {
    if files.cut {
        return Err("GitHub listed only so many of the comparison's files");
    }
    let mut sections: Vec<Section<'a>> = Vec::new();
    let mut current: Option<(usize, Section<'a>, bool, bool)> = None;
    let mut offset = 0usize;
    let mut iter = diff.split_inclusive('\n').peekable();

    while let Some(raw_line) = iter.next() {
        let line_start = offset;
        offset += raw_line.len();
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);

        if line.starts_with("diff --git ") {
            if let Some((start, mut sec, content, named)) = current.take() {
                if content && !named {
                    return Err(UNNAMED);
                }
                sec.finish(&diff[start..line_start]);
                sections.push(sec);
            }
            current = Some((line_start, Section::new(line), false, false));
            continue;
        }
        let Some((_, sec, content, named)) = current.as_mut() else {
            return Err("GitHub's diff doesn't begin with a file's section");
        };
        if let Some(header) = line.strip_prefix("@@ -") {
            if sec.binary {
                return Err("GitHub's diff holds a line no diff does");
            }
            *content = true;
            let (old_start, old_count, new_start, new_count) = hunk_header(header).ok_or(SHORT)?;
            let mut old = old_count;
            let mut new = new_count;
            let mut cur = if old_count == 0 {
                old_start.checked_add(1).ok_or(SHORT)?
            } else {
                old_start
            };
            let mut edit_start: Option<u64> = None;
            let mut edit_end: Option<u64> = None;
            let mut body = Vec::new();
            while old > 0 || new > 0 {
                let next_raw = iter.next().ok_or(SHORT)?;
                offset += next_raw.len();
                let body_line = next_raw.strip_suffix('\n').unwrap_or(next_raw);
                match body_line.as_bytes().first() {
                    Some(b' ') if old > 0 && new > 0 => {
                        old -= 1;
                        new -= 1;
                        cur = cur.checked_add(1).ok_or(SHORT)?;
                    }
                    Some(b'-') if old > 0 => {
                        old -= 1;
                        edit_start = Some(edit_start.map_or(cur, |s| s.min(cur)));
                        cur = cur.checked_add(1).ok_or(SHORT)?;
                        edit_end = Some(edit_end.map_or(cur, |e| e.max(cur)));
                    }
                    Some(b'+') if new > 0 => {
                        new -= 1;
                        edit_start = Some(edit_start.map_or(cur, |s| s.min(cur)));
                        edit_end = Some(edit_end.map_or(cur, |e| e.max(cur)));
                    }
                    // `\ No newline at end of file`, of the line before it.
                    Some(b'\\') => {}
                    _ => return Err(SHORT),
                }
                body.push(body_line);
            }
            while let Some(next_raw) = iter.next_if(|l| l.starts_with('\\')) {
                offset += next_raw.len();
                body.push(next_raw.strip_suffix('\n').unwrap_or(next_raw));
            }
            sec.hunks.push(Hunk {
                old_start,
                old_count,
                new_start,
                new_count,
                lines: body,
                edit_span: edit_start.zip(edit_end),
            });
            continue;
        }
        // Header lines may only appear before any hunk or Binary marker.
        if *content {
            return Err("GitHub's diff holds a line no diff does");
        }
        if line.starts_with("index ") {
            if *named {
                return Err("GitHub's diff holds a line no diff does");
            }
            *named = true;
            sec.index = Index::parse(line);
            if sec.index.is_none() {
                return Err("GitHub's diff holds a line no diff does");
            }
        } else if line.starts_with("Binary files ") && line.ends_with(" differ") {
            *content = true;
            sec.binary = true;
        } else if let Some(v) = line.strip_prefix("old mode ") {
            set_once(&mut sec.old_mode, v)?;
        } else if let Some(v) = line.strip_prefix("new mode ") {
            set_once(&mut sec.new_mode, v)?;
        } else if let Some(v) = line.strip_prefix("new file mode ") {
            set_once(&mut sec.new_file_mode, v)?;
        } else if let Some(v) = line.strip_prefix("deleted file mode ") {
            set_once(&mut sec.deleted_file_mode, v)?;
        } else if let Some(v) = line.strip_prefix("rename from ") {
            set_once(&mut sec.rename_from, v)?;
        } else if let Some(v) = line.strip_prefix("rename to ") {
            set_once(&mut sec.rename_to, v)?;
        } else if let Some(v) = line.strip_prefix("copy from ") {
            set_once(&mut sec.copy_from, v)?;
        } else if let Some(v) = line.strip_prefix("copy to ") {
            set_once(&mut sec.copy_to, v)?;
        } else if line.starts_with("--- ") {
            set_once(&mut sec.minus, line)?;
        } else if line.starts_with("+++ ") {
            set_once(&mut sec.plus, line)?;
        } else if !line.starts_with("similarity index ")
            && !line.starts_with("dissimilarity index ")
        {
            return Err("GitHub's diff holds a line no diff does");
        }
    }

    if let Some((start, mut sec, content, named)) = current {
        if content && !named {
            return Err(UNNAMED);
        }
        sec.finish(&diff[start..]);
        sections.push(sec);
    }
    if sections.len() != files.files.len() {
        return Err("GitHub's diff doesn't hold a section for each file it changes");
    }
    Ok(sections)
}

/// Compares `then` and `now` section-by-section before reading the base's own
/// comparison. Returns `None` as soon as any file or hunk cannot match even
/// after shifting, avoiding unnecessary base reads.
pub(super) fn plan<'a>(then: &'a [Section<'a>], now: &'a [Section<'a>]) -> Option<Plan<'a>> {
    if then.len() != now.len() {
        return None;
    }
    let mut by_paths = BTreeMap::new();
    for s in now {
        let key = s.paths?;
        if by_paths.insert(key, s).is_some() {
            return None;
        }
    }
    let mut untouched = Vec::new();
    let mut shifted = Vec::new();
    for s_then in then {
        let (old_path, new_path) = s_then.paths?;
        let s_now = *by_paths.get(&(old_path, new_path))?;
        if s_then.binary || s_now.binary {
            return None;
        }
        if s_then.index.is_none() || s_now.index.is_none() {
            // Rename-only or mode-only: headers must match verbatim, and base
            // must not have touched either path.
            if s_then.index.is_some() || s_now.index.is_some() || s_then.raw != s_now.raw {
                return None;
            }
            untouched.push(old_path);
            if new_path != old_path {
                untouched.push(new_path);
            }
        } else if s_then.raw == s_now.raw {
            // Identical text or empty-file section: confirm base left it alone
            // once the base file list is read.
            untouched.push(old_path);
            if new_path != old_path {
                untouched.push(new_path);
            }
        } else {
            if !compatible_shifted(s_then, s_now) {
                return None;
            }
            if new_path != old_path {
                untouched.push(new_path);
            }
            shifted.push((s_then, s_now));
        }
    }
    Some(Plan { untouched, shifted })
}

/// Whether `s_then` and `s_now` differ only in blob ids, informational hunk
/// headings, similarity percentage (for a rename/copy), and uniform line
/// shifts per hunk.
fn compatible_shifted(s_then: &Section<'_>, s_now: &Section<'_>) -> bool {
    let (Some(idx_then), Some(idx_now)) = (s_then.index, s_now.index) else {
        return false;
    };
    if is_zero_blob(idx_then.old)
        || is_zero_blob(idx_then.new)
        || is_zero_blob(idx_now.old)
        || is_zero_blob(idx_now.new)
    {
        return false;
    }
    if s_then.new_file_mode.is_some()
        || s_now.new_file_mode.is_some()
        || s_then.deleted_file_mode.is_some()
        || s_now.deleted_file_mode.is_some()
    {
        return false;
    }
    if s_then.header != s_now.header
        || s_then.old_mode != s_now.old_mode
        || s_then.new_mode != s_now.new_mode
        || idx_then.mode != idx_now.mode
        || s_then.rename_from != s_now.rename_from
        || s_then.rename_to != s_now.rename_to
        || s_then.copy_from != s_now.copy_from
        || s_then.copy_to != s_now.copy_to
        || s_then.minus != s_now.minus
        || s_then.plus != s_now.plus
    {
        return false;
    }
    if s_then.hunks.is_empty()
        || s_then.hunks.len() != s_now.hunks.len()
        || !hunks_ordered(&s_then.hunks)
        || !hunks_ordered(&s_now.hunks)
    {
        return false;
    }
    s_then
        .hunks
        .iter()
        .zip(&s_now.hunks)
        .all(|(h_then, h_now)| {
            h_then.old_start > 0
                && h_then.new_start > 0
                && h_now.old_start > 0
                && h_now.new_start > 0
                && h_then.old_count == h_now.old_count
                && h_then.new_count == h_now.new_count
                && h_then.lines == h_now.lines
                && (i128::from(h_now.old_start) - i128::from(h_then.old_start))
                    == (i128::from(h_now.new_start) - i128::from(h_then.new_start))
        })
}

/// Proves every shifted `(then, now)` section pair against `base_sections`
/// (the whole diff of `B_then..B_now`): pure in-place text edit on the base,
/// matching blob chain and pre-image mode, strictly non-overlapping and
/// non-adjacent hunks outside the PR hunks' context, and exact shifted line
/// positions.
pub(super) fn verify_shifted(
    shifted: &[(&Section<'_>, &Section<'_>)],
    base_sections: &[Section<'_>],
) -> bool {
    let mut base_by_path = BTreeMap::new();
    for s in base_sections {
        if let Some((old, new)) = s.paths
            && old == new
            && base_by_path.insert(old, s).is_some()
        {
            return false;
        }
    }
    shifted.iter().all(|(s_then, s_now)| {
        let Some((old_path, _)) = s_then.paths else {
            return false;
        };
        let Some(&s_base) = base_by_path.get(old_path) else {
            return false;
        };
        verify_section(s_then, s_now, s_base)
    })
}

fn verify_section(s_then: &Section<'_>, s_now: &Section<'_>, s_base: &Section<'_>) -> bool {
    if !s_base.is_pure_text_edit() {
        return false;
    }
    let (Some(idx_then), Some(idx_now), Some(idx_base)) = (s_then.index, s_now.index, s_base.index)
    else {
        return false;
    };
    let pre_mode = s_then.old_mode.or(idx_then.mode);
    if !matches!(pre_mode, Some("100644" | "100755")) || idx_base.mode != pre_mode {
        return false;
    }
    if !blobs_match(idx_then.old, idx_base.old)
        || !blobs_match(idx_base.new, idx_now.old)
        || blobs_match(idx_base.old, idx_base.new)
    {
        return false;
    }
    for (h_then, h_now) in s_then.hunks.iter().zip(&s_now.hunks) {
        let (Some((p_start, p_end)), Some((pe_start, pe_end))) =
            (h_then.old_span(), h_then.edit_span)
        else {
            return false;
        };
        let mut expected_shift: i128 = 0;
        for g in &s_base.hunks {
            let Some((b_start, b_end)) = g.edit_span else {
                return false;
            };
            if b_end < pe_start && b_end <= p_start {
                expected_shift = match expected_shift.checked_add(g.delta()) {
                    Some(v) => v,
                    None => return false,
                };
            } else if pe_end < b_start && p_end <= b_start {
                // Strictly below this PR hunk: contributes no shift to it.
            } else {
                // Overlapping, adjacent, or touching this PR hunk's context.
                return false;
            }
        }
        let actual_shift = i128::from(h_now.old_start) - i128::from(h_then.old_start);
        if actual_shift != expected_shift {
            return false;
        }
    }
    true
}

/// Whether `base_files` names `path` as either a destination or a rename/copy
/// source.
pub(super) fn base_touched(base_files: &Paths, path: &str) -> bool {
    base_files
        .files
        .iter()
        .any(|t| t.path == path || t.from.as_deref() == Some(path))
}

fn hunks_ordered(hunks: &[Hunk<'_>]) -> bool {
    let mut prev: Option<(u64, u64, u64)> = None;
    for h in hunks {
        let (Some(old), Some(new), Some(edit)) = (h.old_span(), h.new_span(), h.edit_span) else {
            return false;
        };
        if let Some((p_old_end, p_new_end, p_edit_end)) = prev
            && (p_old_end > old.0 || p_new_end > new.0 || p_edit_end >= edit.0)
        {
            return false;
        }
        prev = Some((old.1, new.1, edit.1));
    }
    true
}

fn hunk_header(header: &str) -> Option<(u64, u64, u64, u64)> {
    let (old, rest) = header.split_once(" +")?;
    let (new, tail) = rest.split_once(" @@")?;
    if !tail.is_empty() && !tail.starts_with(' ') {
        return None;
    }
    let range = |r: &str| -> Option<(u64, u64)> {
        match r.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (old_start, old_count) = range(old)?;
    let (new_start, new_count) = range(new)?;
    Some((old_start, old_count, new_start, new_count))
}

fn same_path_header(header: &str) -> Option<&str> {
    let rest = header.strip_prefix("diff --git a/")?;
    if rest.len() < 5 || !(rest.len() - 3).is_multiple_of(2) {
        return None;
    }
    let mid = (rest.len() - 3) / 2;
    if !rest.is_char_boundary(mid) {
        return None;
    }
    let (left, right) = rest.split_at(mid);
    let right = right.strip_prefix(" b/")?;
    (left == right && !left.is_empty() && !left.starts_with('"')).then_some(left)
}

fn set_once<'a>(slot: &mut Option<&'a str>, value: &'a str) -> Result<(), &'static str> {
    if slot.is_some() {
        return Err("GitHub's diff holds a line no diff does");
    }
    *slot = Some(value);
    Ok(())
}

fn is_blob_id(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_zero_blob(s: &str) -> bool {
    s.bytes().all(|b| b == b'0')
}

fn is_mode(s: &str) -> bool {
    s.len() == 6 && s.bytes().all(|b| matches!(b, b'0'..=b'7'))
}

fn blobs_match(a: &str, b: &str) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use conary_core::policy::Touched;

    fn files(paths: &[&str], cut: bool) -> Paths {
        Paths {
            files: paths
                .iter()
                .map(|p| Touched {
                    path: (*p).into(),
                    from: None,
                })
                .collect(),
            cut,
        }
    }

    const THEN: &str = "diff --git a/src/lib.rs b/src/lib.rs\n\
        index 1111111..2222222 100644\n\
        --- a/src/lib.rs\n\
        +++ b/src/lib.rs\n\
        @@ -10,4 +10,5 @@ fn mid() {\n \
        line10\n \
        line11\n\
        +added_pr\n \
        line12\n \
        line13\n";

    const BASE_ABOVE: &str = "diff --git a/src/lib.rs b/src/lib.rs\n\
        index 1111111..3333333 100644\n\
        --- a/src/lib.rs\n\
        +++ b/src/lib.rs\n\
        @@ -1,3 +1,6 @@\n \
        line1\n\
        +b1\n\
        +b2\n\
        +b3\n \
        line2\n \
        line3\n";

    const NOW_SHIFTED: &str = "diff --git a/src/lib.rs b/src/lib.rs\n\
        index 3333333..4444444 100644\n\
        --- a/src/lib.rs\n\
        +++ b/src/lib.rs\n\
        @@ -13,4 +13,5 @@ fn mid() {\n \
        line10\n \
        line11\n\
        +added_pr\n \
        line12\n \
        line13\n";

    #[test]
    fn shifted_hunk_matches_non_overlapping_base_edit_above_and_below() {
        let f = files(&["src/lib.rs"], false);
        let then = parse(THEN, &f).unwrap();
        let now = parse(NOW_SHIFTED, &f).unwrap();
        let base = parse(BASE_ABOVE, &f).unwrap();
        let p = plan(&then, &now).expect("structurally compatible");
        assert!(p.untouched.is_empty());
        assert_eq!(p.shifted.len(), 1);
        assert!(verify_shifted(&p.shifted, &base));

        // Base edit strictly below PR hunk produces zero shift with new blobs.
        let base_below = "diff --git a/src/lib.rs b/src/lib.rs\n\
            index 1111111..3333333 100644\n\
            --- a/src/lib.rs\n\
            +++ b/src/lib.rs\n\
            @@ -14,3 +14,5 @@\n \
            line14\n\
            +b1\n\
            +b2\n \
            line15\n \
            line16\n";
        let now_unshifted = THEN.replace("index 1111111..2222222", "index 3333333..4444444");
        let now = parse(&now_unshifted, &f).unwrap();
        let base = parse(base_below, &f).unwrap();
        let p = plan(&then, &now).unwrap();
        assert!(verify_shifted(&p.shifted, &base));
    }

    #[test]
    fn overlapping_adjacent_context_touching_or_wrong_shift_is_refused() {
        let f = files(&["src/lib.rs"], false);
        let then = parse(THEN, &f).unwrap();

        // Wrong shift (+4 instead of +3).
        let wrong_shift = NOW_SHIFTED.replace("@@ -13,4 +13,5 @@", "@@ -14,4 +14,5 @@");
        let wrong_now = parse(&wrong_shift, &f).unwrap();
        let p = plan(&then, &wrong_now).unwrap();
        assert!(!verify_shifted(&p.shifted, &parse(BASE_ABOVE, &f).unwrap()));

        // Base edit touches context line 10 of PR hunk (old_span [10, 14)).
        let context_touch = "diff --git a/src/lib.rs b/src/lib.rs\n\
            index 1111111..3333333 100644\n\
            --- a/src/lib.rs\n\
            +++ b/src/lib.rs\n\
            @@ -8,4 +8,7 @@\n \
            line8\n \
            line9\n\
            -line10\n\
            +line10_a\n\
            +line10_b\n\
            +line10_c\n\
            +line10_d\n \
            line11\n";
        let now_shifted = parse(NOW_SHIFTED, &f).unwrap();
        let p = plan(&then, &now_shifted).unwrap();
        assert!(!verify_shifted(
            &p.shifted,
            &parse(context_touch, &f).unwrap()
        ));

        // Base edit overlaps PR insertion point directly.
        let direct_overlap = "diff --git a/src/lib.rs b/src/lib.rs\n\
            index 1111111..3333333 100644\n\
            --- a/src/lib.rs\n\
            +++ b/src/lib.rs\n\
            @@ -10,4 +10,7 @@\n \
            line10\n \
            line11\n\
            +b1\n\
            +b2\n\
            +b3\n \
            line12\n \
            line13\n";
        assert!(!verify_shifted(
            &p.shifted,
            &parse(direct_overlap, &f).unwrap()
        ));

        // Base edit with mismatched blob chain is refused.
        let wrong_blob = BASE_ABOVE.replace("3333333", "9999999");
        assert!(!verify_shifted(
            &p.shifted,
            &parse(&wrong_blob, &f).unwrap()
        ));

        // Base mode change on the PR file is refused.
        let base_mode = BASE_ABOVE.replace(
            "index 1111111..3333333 100644\n",
            "old mode 100644\nnew mode 100755\nindex 1111111..3333333\n",
        );
        assert!(!verify_shifted(&p.shifted, &parse(&base_mode, &f).unwrap()));

        // Adjacent insertion at line 1 when PR also edits line 1 (0-line gap).
        let pr_top = "diff --git a/src/lib.rs b/src/lib.rs\n\
            index 1111111..2222222 100644\n\
            --- a/src/lib.rs\n\
            +++ b/src/lib.rs\n\
            @@ -1,2 +1,3 @@\n\
            +pr_top\n \
            line1\n \
            line2\n";
        let base_top = "diff --git a/src/lib.rs b/src/lib.rs\n\
            index 1111111..3333333 100644\n\
            --- a/src/lib.rs\n\
            +++ b/src/lib.rs\n\
            @@ -1,2 +1,3 @@\n\
            +base_top\n \
            line1\n \
            line2\n";
        let now_top = "diff --git a/src/lib.rs b/src/lib.rs\n\
            index 3333333..4444444 100644\n\
            --- a/src/lib.rs\n\
            +++ b/src/lib.rs\n\
            @@ -2,2 +2,3 @@\n\
            +pr_top\n \
            line1\n \
            line2\n";
        let pr_top_s = parse(pr_top, &f).unwrap();
        let now_top_s = parse(now_top, &f).unwrap();
        let p = plan(&pr_top_s, &now_top_s).unwrap();
        assert!(!verify_shifted(&p.shifted, &parse(base_top, &f).unwrap()));
    }

    #[test]
    fn multiple_hunks_shift_by_their_own_cumulative_base_deltas() {
        let f = files(&["src/lib.rs"], false);
        let then = "diff --git a/src/lib.rs b/src/lib.rs\n\
            index 1111111..2222222 100644\n\
            --- a/src/lib.rs\n\
            +++ b/src/lib.rs\n\
            @@ -10,3 +10,4 @@\n \
            a\n\
            +pr1\n \
            b\n \
            c\n\
            @@ -30,3 +31,4 @@\n \
            x\n\
            +pr2\n \
            y\n \
            z\n";
        let base = "diff --git a/src/lib.rs b/src/lib.rs\n\
            index 1111111..3333333 100644\n\
            --- a/src/lib.rs\n\
            +++ b/src/lib.rs\n\
            @@ -1,3 +1,5 @@\n \
            top1\n\
            +b1\n\
            +b2\n \
            top2\n \
            top3\n\
            @@ -20,4 +22,3 @@\n \
            m1\n\
            -m2\n \
            m3\n \
            m4\n";
        // First PR hunk shifts by +2 (10->12, 10->12);
        // second PR hunk shifts by +2 - 1 = +1 (30->31, 31->32).
        let now = "diff --git a/src/lib.rs b/src/lib.rs\n\
            index 3333333..4444444 100644\n\
            --- a/src/lib.rs\n\
            +++ b/src/lib.rs\n\
            @@ -12,3 +12,4 @@\n \
            a\n\
            +pr1\n \
            b\n \
            c\n\
            @@ -31,3 +32,4 @@\n \
            x\n\
            +pr2\n \
            y\n \
            z\n";
        let then_s = parse(then, &f).unwrap();
        let now_s = parse(now, &f).unwrap();
        let p = plan(&then_s, &now_s).unwrap();
        assert!(verify_shifted(&p.shifted, &parse(base, &f).unwrap()));
    }

    #[test]
    fn paths_with_spaces_parse_and_quoted_paths_fail_closed() {
        let f = files(&["docs/my file.md"], false);
        let spaced = "diff --git a/docs/my file.md b/docs/my file.md\n\
            old mode 100644\n\
            new mode 100755\n";
        let sec = parse(spaced, &f).unwrap();
        assert_eq!(sec[0].paths, Some(("docs/my file.md", "docs/my file.md")));

        let quoted = "diff --git \"a/docs/my\\tfile.md\" \"b/docs/my\\tfile.md\"\n\
            old mode 100644\n\
            new mode 100755\n";
        let sec = parse(quoted, &f).unwrap();
        assert_eq!(sec[0].paths, None);
    }
}
