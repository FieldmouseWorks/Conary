//! Isolated single-process libtest and `rustdoc --test` output parser and
//! ANSI/runner-failure helpers for `cn attest judge-negative`.
use std::collections::{BTreeMap, BTreeSet};

use conary_github::attest::ci::cargo_inspect;

/// Parsed results from a single isolated libtest or `rustdoc --test` process.
#[derive(Clone, Debug, Default)]
pub(super) struct SingleLibtestOutput {
    pub passed: BTreeMap<String, usize>,
    pub failed: BTreeMap<String, usize>,
    pub ignored: usize,
    pub summary_ok: bool,
    pub summary_passed: usize,
    pub summary_failed: usize,
    pub summary_saw_any: bool,
    pub reconciliation_error: Option<String>,
}

pub(super) fn strip_ansi(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            clean.push(c);
        }
    }
    clean
}

/// Detect rustc/rustdoc/Cargo compilation or runner-launch errors (including
/// doctest compilation failures and missing target runners) in ANSI-stripped
/// command output.
pub(super) fn output_has_compile_or_runner_failure(clean: &str) -> bool {
    clean.contains("Couldn't compile the test")
        || clean.contains("Couldn't run the test")
        || clean.contains("Couldn't generate the test")
        || clean.contains("error: could not compile ")
        || clean.contains("error: failed to compile ")
        || clean.contains("error: aborting due to ")
        || clean.contains("could not execute process")
        || clean.contains("never executed")
}

/// Require affirmative evidence that at least one test executed and failed
/// (matching libtest/rustdoc's `test result: FAILED. X passed; Y failed;`
/// summary with `Y >= 1`).
pub(super) fn output_has_test_failure(clean: &str) -> bool {
    clean.lines().any(|line| {
        let Some(rest) = line.trim().strip_prefix("test result: FAILED.") else {
            return false;
        };
        rest.split(';').any(|part| {
            let mut words = part.split_whitespace();
            matches!(
                (words.next().and_then(|n| n.parse::<usize>().ok()), words.next()),
                (Some(n), Some("failed")) if n > 0
            )
        })
    })
}

enum SectionState {
    Idle,
    Running {
        expected: usize,
        passed: usize,
        failed: usize,
        ignored: usize,
        failed_raw_names: BTreeSet<String>,
    },
    InFailures {
        expected: usize,
        passed: usize,
        failed: usize,
        ignored: usize,
        failed_raw_names: BTreeSet<String>,
        in_failed_list: bool,
        listed_failures: BTreeSet<String>,
        last_summary: Option<(bool, usize, usize, usize)>,
    },
    Done,
}

fn parse_running_header(line: &str) -> Option<usize> {
    let rest = line.strip_prefix("running ")?;
    let mut words = rest.split_whitespace();
    let count: usize = words.next()?.parse().ok()?;
    let unit = words.next()?;
    if matches!(unit, "test" | "tests") && words.next().is_none() {
        Some(count)
    } else {
        None
    }
}

fn parse_summary_counts(rest: &str) -> (usize, usize, usize) {
    let (mut passed, mut failed, mut ignored) = (0usize, 0usize, 0usize);
    for part in rest.split(';') {
        let mut words = part.split_whitespace();
        if let (Some(n), Some(kind)) = (
            words.next().and_then(|s| s.parse::<usize>().ok()),
            words.next(),
        ) {
            match kind {
                "passed" => passed = passed.saturating_add(n),
                "failed" => failed = failed.saturating_add(n),
                "ignored" => ignored = ignored.saturating_add(n),
                _ => {}
            }
        }
    }
    (passed, failed, ignored)
}

/// Parse stdout of ONE isolated libtest (`allow_multiple_sections = false`) or
/// `rustdoc --test` (`allow_multiple_sections = true`, which in Rust 2024 can
/// emit separate sections for merged doctests and `standalone_crate` doctests).
pub(super) fn parse_libtest_stdout(
    stream: &str,
    allow_multiple_sections: bool,
) -> SingleLibtestOutput {
    let mut out = SingleLibtestOutput::default();
    let mut state = SectionState::Idle;
    let mut all_sections_ok = true;

    for line in stream.lines() {
        let trimmed = line.trim();
        let summary = if let Some(rest) = trimmed.strip_prefix("test result: ok.") {
            Some((true, rest))
        } else {
            trimmed
                .strip_prefix("test result: FAILED.")
                .map(|rest| (false, rest))
        };

        match &mut state {
            SectionState::Idle => {
                if let Some(expected) = parse_running_header(trimmed) {
                    state = SectionState::Running {
                        expected,
                        passed: 0,
                        failed: 0,
                        ignored: 0,
                        failed_raw_names: BTreeSet::new(),
                    };
                } else if summary.is_some() {
                    out.reconciliation_error.get_or_insert_with(|| {
                        "saw `test result:` without preceding `running N tests` header".to_owned()
                    });
                }
            }
            SectionState::Running {
                expected,
                passed,
                failed,
                ignored,
                failed_raw_names,
            } => {
                if trimmed == "failures:" {
                    state = SectionState::InFailures {
                        expected: *expected,
                        passed: *passed,
                        failed: *failed,
                        ignored: *ignored,
                        failed_raw_names: std::mem::take(failed_raw_names),
                        in_failed_list: false,
                        listed_failures: BTreeSet::new(),
                        last_summary: None,
                    };
                    continue;
                }
                if let Some((is_ok, rest)) = summary {
                    let (s_passed, s_failed, s_ignored) = parse_summary_counts(rest);
                    out.summary_saw_any = true;
                    all_sections_ok &= is_ok;
                    out.summary_passed = out.summary_passed.saturating_add(s_passed);
                    out.summary_failed = out.summary_failed.saturating_add(s_failed);
                    out.ignored = out.ignored.saturating_add(s_ignored);
                    if s_passed != *passed
                        || s_failed != *failed
                        || s_ignored != *ignored
                        || s_passed + s_failed + s_ignored != *expected
                    {
                        out.reconciliation_error.get_or_insert_with(|| {
                            format!(
                                "section expected {expected} tests (observed {passed} ok, {failed} failed, {ignored} ignored) vs summary ({s_passed} passed, {s_failed} failed, {s_ignored} ignored)"
                            )
                        });
                    }
                    state = if allow_multiple_sections {
                        SectionState::Idle
                    } else {
                        SectionState::Done
                    };
                    continue;
                }
                if parse_running_header(trimmed).is_some() {
                    out.reconciliation_error.get_or_insert_with(|| {
                        "unexpected nested `running N tests` header inside active test section"
                            .to_owned()
                    });
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("test ")
                    && let Some((raw_name, status)) = rest.rsplit_once(" ... ")
                {
                    let status = status.trim();
                    let raw_name = raw_name
                        .strip_suffix(" - should panic")
                        .unwrap_or(raw_name)
                        .trim();
                    let norm_name = normalize_libtest_name(raw_name);
                    if status == "ok" {
                        *passed += 1;
                        *out.passed.entry(norm_name).or_insert(0) += 1;
                    } else if status == "FAILED" {
                        *failed += 1;
                        failed_raw_names.insert(raw_name.to_owned());
                        *out.failed.entry(norm_name).or_insert(0) += 1;
                    } else if status == "ignored" || status.starts_with("ignored,") {
                        *ignored += 1;
                    }
                }
            }
            SectionState::InFailures {
                expected,
                passed,
                failed,
                ignored,
                failed_raw_names,
                in_failed_list,
                listed_failures,
                last_summary,
            } => {
                if allow_multiple_sections {
                    if line == "failures:" {
                        *in_failed_list = true;
                        listed_failures.clear();
                        continue;
                    }
                    if *in_failed_list {
                        if let Some(item) = line.strip_prefix("    ")
                            && !item.trim().is_empty()
                        {
                            listed_failures.insert(item.trim().to_owned());
                            continue;
                        }
                        if !trimmed.is_empty() && summary.is_none() {
                            *in_failed_list = false;
                            listed_failures.clear();
                        }
                    }
                }
                if let Some((is_ok, rest)) = summary {
                    let (s_passed, s_failed, s_ignored) = parse_summary_counts(rest);
                    if allow_multiple_sections
                        && *in_failed_list
                        && listed_failures == failed_raw_names
                        && s_passed == *passed
                        && s_failed == *failed
                        && s_ignored == *ignored
                        && s_passed + s_failed + s_ignored == *expected
                    {
                        out.summary_saw_any = true;
                        all_sections_ok &= is_ok;
                        out.summary_passed = out.summary_passed.saturating_add(s_passed);
                        out.summary_failed = out.summary_failed.saturating_add(s_failed);
                        out.ignored = out.ignored.saturating_add(s_ignored);
                        state = SectionState::Idle;
                    } else {
                        *last_summary = Some((is_ok, s_passed, s_failed, s_ignored));
                    }
                }
            }
            SectionState::Done => {
                if parse_running_header(trimmed).is_some() || summary.is_some() {
                    out.reconciliation_error.get_or_insert_with(|| {
                        "unexpected trailing libtest section inside single test process".to_owned()
                    });
                }
            }
        }
    }

    match state {
        SectionState::Done | SectionState::Idle => {}
        SectionState::InFailures {
            expected,
            passed,
            failed,
            ignored,
            last_summary: Some((is_ok, s_passed, s_failed, s_ignored)),
            ..
        } => {
            out.summary_saw_any = true;
            all_sections_ok &= is_ok;
            out.summary_passed = out.summary_passed.saturating_add(s_passed);
            out.summary_failed = out.summary_failed.saturating_add(s_failed);
            out.ignored = out.ignored.saturating_add(s_ignored);
            if s_passed != passed
                || s_failed != failed
                || s_ignored != ignored
                || s_passed + s_failed + s_ignored != expected
            {
                out.reconciliation_error.get_or_insert_with(|| {
                    format!(
                        "section expected {expected} tests (observed {passed} ok, {failed} failed, {ignored} ignored) vs final summary ({s_passed} passed, {s_failed} failed, {s_ignored} ignored)"
                    )
                });
            }
        }
        SectionState::InFailures {
            last_summary: None, ..
        }
        | SectionState::Running { .. } => {
            out.reconciliation_error
                .get_or_insert_with(|| "unterminated libtest `running N tests` section".to_owned());
        }
    }

    out.summary_ok = out.summary_saw_any && all_sections_ok;
    out
}

fn normalize_libtest_name(raw: &str) -> String {
    let trimmed = raw
        .strip_suffix(" - compile")
        .or_else(|| raw.strip_suffix(" - compile fail"))
        .unwrap_or(raw);
    if let Some((file_part, tail)) = trimmed.split_once(" - ")
        && tail.ends_with(')')
        && let Some((item_part, line_part)) = tail
            .rsplit_once(" (line ")
            .or_else(|| tail.strip_prefix("(line ").map(|line_tail| ("", line_tail)))
        && line_part[..line_part.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit())
    {
        return cargo_inspect::doctest_display_key(file_part.trim(), item_part.trim());
    }
    raw.to_owned()
}
