use serde_json::{Value, json};

use super::*;

/// A source as status's JSON carries it: flattened among its fields.
fn fields(source: LedgerSource) -> Value {
    #[derive(Serialize)]
    struct Status {
        before: u8,
        #[serde(flatten)]
        ledger_source: LedgerSource,
        after: u8,
    }
    serde_json::to_value(Status {
        before: 1,
        ledger_source: source,
        after: 2,
    })
    .unwrap()
}

fn unavailable(index: IndexUnavailable, socket: SocketUnavailable) -> LedgerSource {
    LedgerSource::Unavailable(LedgerUnavailable { index, socket })
}

/// A source read from names it alone: no `ledger_unavailable` beside it.
#[test]
fn a_source_read_from_has_no_reason_beside_it() {
    for (source, name) in [
        (LedgerSource::Index, "index"),
        (LedgerSource::Socket, "socket"),
    ] {
        assert_eq!(
            fields(source.clone()),
            json!({"before": 1, "ledger_source": name, "after": 2})
        );
        assert_eq!(source.to_string(), name);
    }
}

/// Every reason, in the JSON and on the `--human` line.
#[test]
fn every_reason_reads_in_json_and_on_the_human_line() {
    use IndexUnavailable as I;
    use SocketUnavailable as S;
    let cases = [
        (
            I::Absent,
            S::NotGiven,
            json!({"index": "absent", "socket": "not_given"}),
            "unavailable (index absent; socket not given)",
        ),
        (
            I::NotReady,
            S::NotAsked,
            json!({"index": "not_ready", "socket": "not_asked"}),
            "unavailable (index not ready; socket not asked)",
        ),
        (
            I::Error("disk I/O error".into()),
            S::Unreachable,
            json!({"index": {"error": "disk I/O error"}, "socket": "unreachable"}),
            "unavailable (index error: disk I/O error; socket unreachable)",
        ),
        (
            I::Absent,
            S::Refused,
            json!({"index": "absent", "socket": "refused"}),
            "unavailable (index absent; socket refused)",
        ),
        (
            I::Absent,
            S::TimedOut,
            json!({"index": "absent", "socket": "timed_out"}),
            "unavailable (index absent; socket timed out)",
        ),
        (
            I::Absent,
            S::Error("busy".into()),
            json!({"index": "absent", "socket": {"error": "busy"}}),
            "unavailable (index absent; socket error: busy)",
        ),
    ];
    for (index, socket, why, human) in cases {
        let source = unavailable(index, socket);
        assert_eq!(
            fields(source.clone()),
            json!({
                "before": 1,
                "ledger_source": "unavailable",
                "ledger_unavailable": why,
                "after": 2,
            })
        );
        assert_eq!(source.to_string(), human);
    }
}

/// Each way the read-only index doesn't open keeps its own reason: an error
/// is never read as an index that isn't there.
#[test]
fn each_unopened_index_keeps_its_reason() {
    assert_eq!(
        IndexUnavailable::from(Unopened::Absent),
        IndexUnavailable::Absent
    );
    assert_eq!(
        IndexUnavailable::from(Unopened::NotReady),
        IndexUnavailable::NotReady
    );
    let failed = Unopened::Failed(std::io::Error::other("disk on fire").into());
    assert_eq!(
        IndexUnavailable::from(failed),
        IndexUnavailable::Error("ledger index: disk on fire".into())
    );
}

/// Every partial unread reason reuses `IndexUnavailable` / `SocketUnavailable`
/// in both JSON and `--human` Display output.
#[test]
fn ledger_unread_reuses_unavailable_vocabulary_in_json_and_display() {
    use IndexUnavailable as I;
    use SocketUnavailable as S;

    let cases = [
        (
            LedgerUnread::Index(I::Error("invalid train in ledger index".into())),
            json!({"index": {"error": "invalid train in ledger index"}}),
            "index error: invalid train in ledger index",
        ),
        (
            LedgerUnread::Socket(S::TimedOut),
            json!({"socket": "timed_out"}),
            "socket timed out",
        ),
        (
            LedgerUnread::Socket(S::Refused),
            json!({"socket": "refused"}),
            "socket refused",
        ),
        (
            LedgerUnread::Socket(S::Error("busy".into())),
            json!({"socket": {"error": "busy"}}),
            "socket error: busy",
        ),
    ];

    for (unread, expected_json, expected_display) in cases {
        assert_eq!(serde_json::to_value(&unread).unwrap(), expected_json);
        assert_eq!(unread.to_string(), expected_display);
    }

    let err: IndexError = std::io::Error::other("disk on fire").into();
    assert_eq!(
        LedgerUnread::from(err),
        LedgerUnread::Index(I::Error("ledger index: disk on fire".into()))
    );
    assert_eq!(
        LedgerUnread::from(S::TimedOut),
        LedgerUnread::Socket(S::TimedOut)
    );
}
