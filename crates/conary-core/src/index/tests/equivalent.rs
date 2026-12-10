//! The index answers every query as the in-memory ledger does.

use crate::ledger::Change;
use crate::why::Onto;

use super::*;

/// Asserts that every RPC query, candidate lookup, and train query on `index`
/// produces the exact same result as on the in-memory `ledger`.
pub(super) fn assert_equivalent(
    ledger: &Ledger,
    index: &LedgerIndex,
    repos: &[&str],
    trees: &[&str],
) {
    // 1. change.list across all filter combinations.
    let list_queries = [
        json!({}),
        json!({"repo": repos[0]}),
        json!({"repo": repos[0].to_uppercase()}),
        json!({"session": "sess-1"}),
        json!({"since": 0}),
        json!({"since": i64::MAX}),
        json!({"status": "open"}),
        json!({"status": "closed"}),
        json!({"status": "landed"}),
        json!({"status": "reverted"}),
    ];
    for params in &list_queries {
        let expected = rpc::call(ledger, "change.list", params).unwrap();
        let actual = rpc::call_source(index, "change.list", params).unwrap();
        assert_eq!(actual, expected, "change.list mismatch for {params}");
    }

    // 2. change.get by id and by repo+pr, plus evidence.query for every change.
    for c in ledger.changes() {
        let by_id_params = json!({"change": c.id.to_string()});
        assert_eq!(
            rpc::call_source(index, "change.get", &by_id_params).unwrap(),
            rpc::call(ledger, "change.get", &by_id_params).unwrap(),
            "change.get by id mismatch for {}",
            c.id
        );
        let by_pr_params = json!({"repo": c.repo.to_string().to_uppercase(), "pr": c.pr});
        assert_eq!(
            rpc::call_source(index, "change.get", &by_pr_params).unwrap(),
            rpc::call(ledger, "change.get", &by_pr_params).unwrap(),
            "change.get by pr mismatch for {}#{}",
            c.repo,
            c.pr
        );
        let ev_all = json!({"change": c.id.to_string()});
        assert_eq!(
            rpc::call_source(index, "evidence.query", &ev_all).unwrap(),
            rpc::call(ledger, "evidence.query", &ev_all).unwrap(),
            "evidence.query all mismatch for {}",
            c.id
        );
        for rev in &c.revisions {
            let ev_rev = json!({"change": c.id.to_string(), "revision": rev.id.to_string()});
            assert_eq!(
                rpc::call_source(index, "evidence.query", &ev_rev).unwrap(),
                rpc::call(ledger, "evidence.query", &ev_rev).unwrap(),
                "evidence.query rev mismatch for {}",
                c.id
            );
        }
    }

    // Missing change returns null for change.get and evidence.query.
    let missing_id = ChangeId::new().unwrap();
    assert_eq!(
        rpc::call_source(
            index,
            "change.get",
            &json!({"change": missing_id.to_string()})
        )
        .unwrap(),
        rpc::call(
            ledger,
            "change.get",
            &json!({"change": missing_id.to_string()})
        )
        .unwrap(),
    );
    assert_eq!(
        rpc::call_source(
            index,
            "evidence.query",
            &json!({"change": missing_id.to_string()})
        )
        .unwrap(),
        rpc::call(
            ledger,
            "evidence.query",
            &json!({"change": missing_id.to_string()})
        )
        .unwrap(),
    );

    // 3. landings, candidate_commits_for_tree, train, red_alone.
    for r in repos {
        let parsed = repo(r);
        let params = json!({"repo": r.to_uppercase()});
        assert_eq!(
            rpc::call_source(index, "landings", &params).unwrap(),
            rpc::call(ledger, "landings", &params).unwrap(),
            "landings mismatch for {r}"
        );
        assert_eq!(
            index.landings(&parsed, None, Links::Left).unwrap(),
            notes::landed(ledger, &parsed, Links::Left).collect::<Vec<_>>(),
            "landings Links::Left mismatch for {r}"
        );
        for t in trees {
            assert_eq!(
                CandidateLookup::candidate_commits_for_tree(index, &parsed, t).unwrap(),
                CandidateLookup::candidate_commits_for_tree(ledger, &parsed, t).unwrap(),
                "candidate_commits_for_tree mismatch for {r} {t}"
            );
        }
        assert_eq!(
            index.train(&parsed).unwrap(),
            ledger.train(&parsed).cloned(),
            "train mismatch for {r}"
        );
        assert_eq!(
            index.red_alone(&parsed).unwrap(),
            ledger.red_alone(&parsed),
            "red_alone mismatch for {r}"
        );
    }

    // 4. Whole changes, all at once and one at a time.
    let all: Vec<Change> = ledger.changes().cloned().collect();
    assert_eq!(index.changes_in(None).unwrap(), all, "changes_in(None)");
    for c in &all {
        assert_eq!(
            index.change(c.id).unwrap().as_ref(),
            Some(c),
            "change {}",
            c.id
        );
    }
    for r in repos {
        let parsed = repo(r);
        let want: Vec<_> = all.iter().filter(|c| c.repo == parsed).cloned().collect();
        let asked = repo(&r.to_uppercase());
        assert_eq!(
            index.changes_in(Some(&asked)).unwrap(),
            want,
            "changes_in {r}"
        );
    }

    // 5. Landings narrowed to the commits a blamed one is in: every
    // landing's own trunk commit brings it, with its before as well
    // nothing does, and all of them bring every landing that started
    // outside them.
    for r in repos {
        let parsed = repo(r);
        let landed: Vec<_> = all
            .iter()
            .filter(|c| c.repo == parsed)
            .filter_map(|c| c.landing.as_ref())
            .collect();
        let mut sets = vec![
            (Onto::default(), None),
            (landed.iter().map(|l| l.after.to_string()).collect(), None),
        ];
        for l in &landed {
            sets.push(([l.after.to_string()].into_iter().collect(), Some(1)));
            let around = [l.after.to_string(), l.before.to_string()];
            sets.push((around.into_iter().collect(), None));
        }
        for (onto, brought) in &sets {
            let want: Vec<_> =
                notes::landed_onto(ledger, &parsed, Some(onto), Links::Kept).collect();
            if let Some(n) = brought {
                assert_eq!(want.len(), *n, "{r} onto {onto:?}");
            }
            assert_eq!(
                index.landings(&parsed, Some(onto), Links::Kept).unwrap(),
                want,
                "landings onto {onto:?} mismatch for {r}"
            );
            let params = json!({"repo": r.to_uppercase(), "commits": onto});
            assert_eq!(
                rpc::call_source(index, "landings", &params).unwrap(),
                rpc::call(ledger, "landings", &params).unwrap(),
                "landings rpc onto {onto:?} mismatch for {r}"
            );
        }
    }
}
