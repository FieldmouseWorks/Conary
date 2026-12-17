//! Undo PR titles, timestamps, and markdown bodies.

use conary_core::ledger::Change;

use super::Marker;

pub(super) fn count(n: usize) -> String {
    if n == 1 {
        "1 change".into()
    } else {
        format!("{n} changes")
    }
}

/// Milliseconds since the Unix epoch as a UTC time, to the second.
pub(super) fn time(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, s) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// The undo's title, in the style of what it reverts: `area: sentence`
/// becomes `area: undo #N, sentence`, the house style its repo's subjects
/// keep.
pub(super) fn title(x: &Change) -> String {
    let summary = x.intent.as_ref().map(|i| i.summary.as_str());
    match summary.map(|s| s.split_once(": ")) {
        Some(Some((area, sentence))) => format!("{area}: undo #{}, {sentence}", x.pr),
        Some(None) => format!("undo: #{}, {}", x.pr, summary.unwrap_or_default()),
        None => format!("undo: #{}", x.pr),
    }
}

pub(super) fn body(
    reverts: &[&Change],
    left: &[&Change],
    gone: &[&Change],
    trunk: &str,
    conflicts: bool,
    marker: &Marker,
) -> String {
    let line = |x: &Change| {
        let after = x
            .landing
            .as_ref()
            .map(|l| l.after.to_string())
            .unwrap_or_default();
        format!(
            "#{}, which landed as {after} (Conary change `{}`)",
            x.pr, x.id
        )
    };
    let mut body = match reverts {
        [x] => format!("Undoes {}, by reverting that landing.", line(x)),
        _ => {
            let mut b = "Undoes these, newest first, by reverting each one's landing:\n".to_owned();
            for x in reverts {
                b += &format!("\n- {}", line(x));
            }
            b
        }
    };
    if !left.is_empty() {
        body += "\n\nLeft out, since each one's revert conflicts with the ones above: run the \
                 undo again for one of their own.\n";
        for x in left {
            body += &format!("\n- {}", line(x));
        }
    }
    if !gone.is_empty() {
        body += &format!("\n\nNot reverted, since {trunk} already lacks what each brought:\n");
        for x in gone {
            body += &format!("\n- {}", line(x));
        }
    }
    if conflicts {
        let prs: Vec<String> = reverts.iter().map(|x| format!("#{}", x.pr)).collect();
        let prs = prs.join(", ");
        body += &format!(
            "\n\nWhat came after {prs} on {trunk} builds on it, so this conflicts with {trunk}: \
             merge {trunk} in and resolve each conflict, keeping what came after and \
             taking out what {prs} brought."
        );
    }
    format!("{}\n\n{body}\n\n{}", marker.reason, marker.line())
}
