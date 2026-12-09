use super::*;
use serde_json::{Value, json};

// Serialized by Record on the PR's base, 8d7719a. It contains every legacy
// verdict on both current and stale heads, plus conflict tombstones on both.
const BASE_RECORD: &str = include_str!("base-record.json");

fn legacy_words() -> [(&'static str, Judgment); 4] {
    [
        ("Land", Judgment::Pass),
        ("Failing", Judgment::Fail),
        ("Owner", Judgment::Owner),
        ("Misdescribed", Judgment::Misdescribed),
    ]
}

fn canonical_record() -> Value {
    let mut value: Value = serde_json::from_str(BASE_RECORD).unwrap();
    for entry in value["memory"]["judge_issuance"].as_array_mut().unwrap() {
        let word = &mut entry[1][1];
        if let Some((_, verdict)) = legacy_words()
            .iter()
            .find(|(old, _)| word.as_str() == Some(*old))
        {
            *word = json!(verdict.word());
        }
    }
    // A decision saved before it carried its priority level reads as the
    // default level's.
    value["decision"]["priority"] = json!("medium");
    // A listing saved before it named its door loads as a wait: the next
    // pass decides it again.
    value["decision"]["step"] = json!({"Wait": {"until": null}});
    // What the flow kept when it ran its own review service loads and is
    // dropped: the reviewer is Codex's GitHub connector now.
    for field in DROPPED_MEMORY {
        value["memory"].as_object_mut().unwrap().remove(field);
    }
    value["live"] = json!([{"head": "judge", "context": crate::flow::SETTLED}]);
    value["cleanup"] = json!([{"head": "obsolete", "context": crate::flow::SETTLED}]);
    value.as_object_mut().unwrap().remove("failed_review");
    // A landing Renovate was to merge loads as one the flow merges: Renovate
    // merges nothing in a repository conaryd lands.
    value["landing"]
        .as_object_mut()
        .unwrap()
        .remove("delegated");
    for landing in value["pending"].as_array_mut().unwrap() {
        landing.as_object_mut().unwrap().remove("delegated");
    }
    value
}

/// Memory the flow's own review service kept, which the fixture still holds.
const DROPPED_MEMORY: [&str; 6] = [
    "latest_reviews",
    "consumed_reviews",
    "review_posts",
    "review_failures",
    "missing_reviews",
    "lost_on",
];

fn write_raw_record(root: &std::path::Path, repo: &conary_core::op::Repo, pr: u64, json: &str) {
    crate::flow::jobs::test_db::corrupt_record(root, &repo.canonical(), pr, json);
}

fn read_raw_record(root: &std::path::Path, repo: &conary_core::op::Repo, pr: u64) -> String {
    let (conn, _) = crate::events::store::connect_readonly(root)
        .unwrap()
        .unwrap();
    crate::events::store::records::load_json(&conn, &repo.canonical(), pr)
        .unwrap()
        .unwrap()
}

fn fixture() -> (tempfile::TempDir, conary_core::op::Repo, Data) {
    let root = tempfile::tempdir().unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let data = Data::open(root.path(), &repo).unwrap();
    write_raw_record(root.path(), &repo, 3, BASE_RECORD);
    (root, repo, data)
}

#[test]
fn base_records_migrate_without_resetting_state() {
    let (root, repo, data) = fixture();
    let expected = canonical_record();
    // The fixture still holds the review service's state, which must load.
    let base: Value = serde_json::from_str(BASE_RECORD).unwrap();
    for field in DROPPED_MEMORY {
        assert!(base["memory"].get(field).is_some(), "{field}");
    }
    assert!(base.get("failed_review").is_some());
    for record in [
        data.load(3).unwrap(),
        Data::read(root.path(), &repo, 3).unwrap(),
    ] {
        for (index, (_, verdict)) in legacy_words().into_iter().enumerate() {
            for head in ["current-head", "stale-head"] {
                let revision = Revision {
                    head: head.into(),
                    base: "base".into(),
                    description: format!("verdict-{index}"),
                };
                assert_eq!(
                    record.memory.judge_issuance[&revision],
                    (100 + index as u64, Some(JudgeResult::Legacy(verdict)))
                );
            }
        }
        // Compare the whole record: unrelated memory, permissions, pending
        // landings, jobs, decisions, failures and counters must all survive.
        assert_eq!(serde_json::to_value(&record).unwrap(), expected);
        assert_eq!(read_raw_record(root.path(), &repo, 3), BASE_RECORD);
        data.save(4, &record).unwrap();
        let saved: Value = serde_json::from_str(&read_raw_record(root.path(), &repo, 4)).unwrap();
        assert_eq!(saved, expected);
        assert_eq!(
            serde_json::to_value(data.load(4).unwrap()).unwrap(),
            expected
        );
        assert_eq!(
            serde_json::to_value(Data::read(root.path(), &repo, 4).unwrap()).unwrap(),
            expected
        );
    }
}

#[test]
fn migrated_issuances_keep_high_water_marks_and_conflict_tombstones() {
    let (_root, _repo, data) = fixture();
    let record = data.load(3).unwrap();
    let pass = || Some(JudgeResult::Legacy(Judgment::Pass));
    for (revision, (generation, verdict)) in &record.memory.judge_issuance {
        let mut receipts = record.memory.judge_issuance.clone();
        let observe = super::super::state::issuance;
        assert_eq!(observe(&mut receipts, revision, None, None), *verdict);
        assert_eq!(
            observe(&mut receipts, revision, Some(generation - 1), pass()),
            *verdict
        );
        // A conflicting same-generation word must become/stay a tombstone,
        // including on stale revisions. It must never restore permission.
        let conflicting = if *verdict == pass() {
            JudgeResult::Legacy(Judgment::Fail)
        } else {
            JudgeResult::Legacy(Judgment::Pass)
        };
        assert_eq!(
            observe(
                &mut receipts,
                revision,
                Some(*generation),
                Some(conflicting)
            ),
            None
        );
        assert_eq!(receipts[revision], (*generation, None));
        assert_eq!(
            observe(&mut receipts, revision, Some(*generation), pass()),
            None
        );
        assert_eq!(
            observe(&mut receipts, revision, Some(generation + 1), pass()),
            pass()
        );
        assert_eq!(receipts[revision], (generation + 1, pass()));
    }
}

#[test]
fn persisted_judgments_accept_canonical_words_and_reject_unknowns() {
    let (root, repo, data) = fixture();
    let mut value = canonical_record();
    crate::flow::jobs::test_db::corrupt_record(
        root.path(),
        &repo.to_string(),
        3,
        &serde_json::to_string(&value).unwrap(),
    );
    assert_eq!(serde_json::to_value(data.load(3).unwrap()).unwrap(), value);
    assert_eq!(
        serde_json::to_value(Data::read(root.path(), &repo, 3).unwrap()).unwrap(),
        value
    );
    value["memory"]["judge_issuance"][0][1][1] = json!("unknown");
    crate::flow::jobs::test_db::corrupt_record(
        root.path(),
        &repo.to_string(),
        3,
        &serde_json::to_string(&value).unwrap(),
    );
    assert!(data.load(3).is_err());
    assert!(Data::read(root.path(), &repo, 3).is_err());
}

#[test]
fn persisted_legacy_words_do_not_expand_the_plugin_contract() {
    use conary_core::plugin::Answer;
    for (legacy, verdict) in legacy_words() {
        let answer = |word| json!({"kind":"judge","verdict":word,"why":"fixture"});
        assert!(serde_json::from_value::<Answer>(answer(legacy)).is_err());
        assert_eq!(Judgment::from_word(legacy), None);
        assert!(
            matches!(serde_json::from_value::<Answer>(answer(verdict.word())).unwrap(), Answer::Judge { verdict: v, .. } if v == verdict)
        );
    }
    for legacy in ["land", "failed"] {
        assert!(
            serde_json::from_value::<Answer>(
                json!({"kind":"judge","verdict":legacy,"why":"fixture"})
            )
            .is_err()
        );
        assert_eq!(Judgment::from_word(legacy), None);
    }
}

fn provenance() -> conary_core::plugin::Provenance {
    use conary_core::plugin::{Context, Executed, Identity, Provenance};
    Provenance {
        by: Identity {
            engine: "fixture-engine".into(),
            session: Some("judge-session".into()),
        },
        execution: Executed {
            model: Some("fixture-model".into()),
            effort: Some("deliberate".into()),
            context: Context::Fresh,
        },
    }
}

#[test]
fn issuances_with_provenance_persist_in_the_contracts_words() {
    let (root, repo, data) = fixture();
    let mut record = data.load(3).unwrap();
    let revision = Revision {
        head: "provenanced-head".into(),
        base: "base".into(),
        description: "provenance".into(),
    };
    let recorded = JudgeResult::Recorded {
        verdict: Judgment::Misdescribed,
        provenance: provenance(),
        basis: Some(Basis {
            why: vec![Trigger::RoundLimit],
            context: "c".repeat(64),
        }),
    };
    record
        .memory
        .judge_issuance
        .insert(revision.clone(), (7, Some(recorded.clone())));
    data.save(4, &record).unwrap();
    let saved: Value = serde_json::from_str(&read_raw_record(root.path(), &repo, 4)).unwrap();
    let entry = saved["memory"]["judge_issuance"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e[0]["head"] == "provenanced-head")
        .unwrap();
    assert_eq!(entry[1][1]["verdict"], "misdescribed");
    assert_eq!(entry[1][1]["provenance"]["by"]["engine"], "fixture-engine");
    assert_eq!(entry[1][1]["basis"]["why"][0], "round_limit");
    for loaded in [
        data.load(4).unwrap(),
        Data::read(root.path(), &repo, 4).unwrap(),
    ] {
        assert_eq!(
            loaded.memory.judge_issuance[&revision],
            (7, Some(recorded.clone()))
        );
        assert_eq!(loaded.memory, record.memory);
    }
}

#[test]
fn issuances_with_provenance_take_only_the_contracts_words() {
    let (root, repo, data) = fixture();
    let mut value = canonical_record();
    let entry = json!({"verdict": "pass", "provenance": provenance()});
    value["memory"]["judge_issuance"][0][1][1] = entry.clone();
    write_raw_record(
        root.path(),
        &repo,
        3,
        &serde_json::to_string(&value).unwrap(),
    );
    assert_eq!(serde_json::to_value(data.load(3).unwrap()).unwrap(), value);
    // Pre-contract words were only ever saved bare; with provenance, as any
    // unknown word or field, they reject the record rather than reset it.
    for bad in [
        json!({"verdict": "Land", "provenance": provenance()}),
        json!({"verdict": "unknown", "provenance": provenance()}),
        json!({"verdict": "pass", "provenance": provenance(), "extra": 1}),
        json!({"verdict": "pass"}),
    ] {
        value["memory"]["judge_issuance"][0][1][1] = bad;
        write_raw_record(
            root.path(),
            &repo,
            3,
            &serde_json::to_string(&value).unwrap(),
        );
        assert!(data.load(3).is_err());
        assert!(Data::read(root.path(), &repo, 3).is_err());
    }
}

#[test]
fn saved_judge_decisions_load_from_before_and_after_they_carried_reasons() {
    let (root, repo, data) = fixture();
    for (saved, step) in [
        (json!("Judge"), Step::Judge(vec![])),
        (json!({"Judge": []}), Step::Judge(vec![])),
        (
            json!({"Judge": ["no_ci", "round_limit"]}),
            Step::Judge(vec![Trigger::NoCi, Trigger::RoundLimit]),
        ),
    ] {
        let mut value: Value = serde_json::from_str(BASE_RECORD).unwrap();
        value["decision"]["step"] = saved;
        write_raw_record(root.path(), &repo, 3, &value.to_string());
        let mut expected = canonical_record();
        expected["decision"]["step"] = serde_json::to_value(&step).unwrap();
        for record in [
            data.load(3).unwrap(),
            Data::read(root.path(), &repo, 3).unwrap(),
        ] {
            assert_eq!(record.decision.as_ref().unwrap().step, step);
            // Everything else survives: jobs, permissions, issuances, memory.
            assert_eq!(serde_json::to_value(&record).unwrap(), expected);
        }
    }
}

#[test]
fn saved_decisions_load_from_when_renovate_merged_its_own_prs() {
    // Before the flow merged Renovate's PRs itself, a decision could leave
    // the merge to Renovate, and wait on it. They load as the flow's merge
    // and a wait on the steward.
    let (root, repo, data) = fixture();
    let mut value: Value = serde_json::from_str(BASE_RECORD).unwrap();
    value["decision"]["step"] = json!("Settle");
    value["decision"]["wait_on"] = json!("Renovate");
    write_raw_record(root.path(), &repo, 3, &value.to_string());
    let mut expected = canonical_record();
    expected["decision"]["step"] = json!("Merge");
    expected["decision"]["wait_on"] = json!("Steward");
    for record in [
        data.load(3).unwrap(),
        Data::read(root.path(), &repo, 3).unwrap(),
    ] {
        let decision = record.decision.as_ref().unwrap();
        assert_eq!(decision.step, Step::Merge);
        assert_eq!(decision.wait_on, Some(WaitOn::Steward));
        assert_eq!(serde_json::to_value(&record).unwrap(), expected);
    }
}

#[test]
fn saved_listings_load_from_before_they_named_their_door() {
    // A listing saved before it named its door, as the decision's step and
    // as what a switch keeps off: each loads as a wait, and the next pass
    // decides it again.
    let (root, repo, data) = fixture();
    let mut value: Value = serde_json::from_str(BASE_RECORD).unwrap();
    assert_eq!(value["decision"]["step"], json!("ListOwner"));
    value["decision"]["switches"] =
        json!([{"switch": "no_people", "step": "ListOwner", "workers": []}]);
    write_raw_record(root.path(), &repo, 3, &value.to_string());
    for record in [
        data.load(3).unwrap(),
        Data::read(root.path(), &repo, 3).unwrap(),
    ] {
        let decision = record.decision.as_ref().unwrap();
        assert_eq!(decision.step, Step::Wait { until: None });
        assert_eq!(decision.switches[0].step, Step::Wait { until: None });
    }
}

#[test]
fn saved_proof_plans_load_from_before_proofs_were_prepared() {
    let (root, repo, data) = fixture();
    let recipes = json!({"build": {"Build": ".#check"}, "test": {"Run": ["cargo", "test"]}});
    let derivations = json!({"build": {"path": "/nix/store/a.drv", "outputs": ["/nix/store/a"]}});
    // Every plan a pass before them could save. Each is a plan the flow no
    // longer makes, and loads as none; nothing else in the record changes.
    for legacy in [
        json!({"Evaluate": recipes}),
        json!({"Build": derivations}),
        json!({"Run": recipes}),
        json!({"Job": {"review": {"Job": "codex"}}}),
        json!({"Prebuild": ["/nix/store/a"]}),
        json!({"Stored": derivations}),
    ] {
        let mut value: Value = serde_json::from_str(BASE_RECORD).unwrap();
        value["decision"]["step"] = json!("Prove");
        value["decision"]["proof"] = legacy.clone();
        write_raw_record(root.path(), &repo, 3, &value.to_string());
        let mut expected = canonical_record();
        expected["decision"]["step"] = json!("Prove");
        for record in [
            data.load(3).unwrap(),
            Data::read(root.path(), &repo, 3).unwrap(),
        ] {
            assert_eq!(record.decision.as_ref().unwrap().proof, None, "{legacy}");
            assert_eq!(serde_json::to_value(&record).unwrap(), expected);
        }
    }
    // Today's plans keep theirs, and a missing plan is none.
    for plan in [
        ProofPlan::Prepare(serde_json::from_value(recipes.clone()).unwrap()),
        ProofPlan::Prove {
            recipes: serde_json::from_value(recipes.clone()).unwrap(),
            slot: false,
        },
        ProofPlan::Post {
            job: "3-1".into(),
            verdicts: Default::default(),
            note: true,
        },
    ] {
        let mut value = canonical_record();
        value["decision"]["proof"] = serde_json::to_value(&plan).unwrap();
        write_raw_record(root.path(), &repo, 3, &value.to_string());
        for record in [
            data.load(3).unwrap(),
            Data::read(root.path(), &repo, 3).unwrap(),
        ] {
            assert_eq!(record.decision.as_ref().unwrap().proof, Some(plan.clone()));
            assert_eq!(serde_json::to_value(&record).unwrap(), value);
        }
    }
    let mut value = canonical_record();
    value["decision"].as_object_mut().unwrap().remove("proof");
    write_raw_record(root.path(), &repo, 3, &value.to_string());
    assert_eq!(data.load(3).unwrap().decision.unwrap().proof, None);
    // A plan that was never one still fails to load.
    for bad in [
        json!({"Unknown": {}}),
        json!({"Build": {"build": "not a derivation"}}),
        json!({"Prove": {"recipes": {}}}),
    ] {
        let mut value = canonical_record();
        value["decision"]["proof"] = bad;
        write_raw_record(root.path(), &repo, 3, &value.to_string());
        assert!(data.load(3).is_err());
        assert!(Data::read(root.path(), &repo, 3).is_err());
    }
}

#[test]
fn grant_entries_migrate_default_roundtrip_demote_and_reject_empty_context() {
    let root = tempfile::tempdir().unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let data = Data::open(root.path(), &repo).unwrap();

    // Legacy bare strings and objects missing `context` both default to `review-settled`,
    // while explicit `{"head", "context"}` entries survive round-trip.
    let mut raw_value = serde_json::to_value(Record::default()).unwrap();
    raw_value["live"] = json!([
        "legacy-head",
        {"head": "object-default"},
        {"head": "multi-head", "context": "ci/custom-a"},
        {"head": "multi-head", "context": "ci/custom-b"},
        {"head": "other-head", "context": "ci/other"}
    ]);
    raw_value["cleanup"] = json!([
        "legacy-cleanup",
        {"head": "old-cleanup", "context": "ci/old"}
    ]);
    write_raw_record(root.path(), &repo, 7, &raw_value.to_string());

    let mut rec = data.load(7).unwrap();
    assert!(
        rec.live
            .contains(&Grant::new("legacy-head", crate::flow::SETTLED))
    );
    assert!(
        rec.live
            .contains(&Grant::new("object-default", crate::flow::SETTLED))
    );
    assert!(rec.live.contains(&Grant::new("multi-head", "ci/custom-a")));
    assert!(rec.live.contains(&Grant::new("multi-head", "ci/custom-b")));
    assert!(
        rec.cleanup
            .contains(&Grant::new("legacy-cleanup", crate::flow::SETTLED))
    );
    assert!(rec.cleanup.contains(&Grant::new("old-cleanup", "ci/old")));
    assert!(rec.has_live_head("multi-head"));
    assert!(rec.has_cleanup_head("old-cleanup"));

    // Multi-context grants on the same head coexist, and `demote_live_head` moves all of them.
    assert!(rec.demote_live_head("multi-head"));
    assert!(!rec.has_live_head("multi-head"));
    assert!(
        rec.cleanup
            .contains(&Grant::new("multi-head", "ci/custom-a"))
    );
    assert!(
        rec.cleanup
            .contains(&Grant::new("multi-head", "ci/custom-b"))
    );
    assert!(rec.live.contains(&Grant::new("other-head", "ci/other")));
    assert!(!rec.demote_live_head("multi-head"));

    data.save(8, &rec).unwrap();
    let roundtripped = data.load(8).unwrap();
    assert_eq!(roundtripped.live, rec.live);
    assert_eq!(roundtripped.cleanup, rec.cleanup);

    // Explicit empty `context` or unknown fields on a Grant object must be rejected.
    for bad in [
        json!({"head": "h", "context": ""}),
        json!({"head": "h", "context": "ok", "extra": 1}),
    ] {
        assert!(serde_json::from_value::<Grant>(bad).is_err());
    }
}

#[test]
fn settled_contexts_track_written_grants_and_caps_per_head() {
    let root = tempfile::tempdir().unwrap();
    let repo: conary_core::op::Repo = "owner/repo".parse().unwrap();
    let data = Data::open(root.path(), &repo).unwrap();

    let mut rec = Record::default();
    assert!(
        serde_json::to_value(&rec)
            .unwrap()
            .get("settled_contexts")
            .is_none()
    );

    assert!(!rec.note_settled_context("head-a", ""));
    assert!(!rec.note_settled_context("head-a", "   "));
    assert!(!rec.note_settled_context("head-a", crate::train::CONTEXT));
    assert!(!rec.note_settled_context("head-a", "CONARY/TRAIN"));
    assert!(rec.settled_contexts.is_empty());

    assert!(rec.note_settled_context("head-a", "ci/written"));
    assert!(!rec.note_settled_context("head-a", "ci/written"));
    rec.live.insert(Grant::new("head-a", "ci/live"));
    rec.cleanup.insert(Grant::new("head-a", "ci/cleanup"));
    rec.live.insert(Grant::new("head-b", "ci/other-head"));
    let capped = rec.capped.entry("head-a".into()).or_default();
    capped.contexts.insert("ci/capped".into());
    capped.contexts.insert(crate::train::CONTEXT.into());

    let expected: BTreeSet<String> = ["ci/written", "ci/live", "ci/cleanup", "ci/capped"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(rec.settlement_contexts("head-a"), expected);
    assert_eq!(
        rec.settlement_contexts("head-b"),
        BTreeSet::from(["ci/other-head".to_owned()])
    );
    assert!(rec.settlement_contexts("head-c").is_empty());

    data.save(9, &rec).unwrap();
    for loaded in [
        data.load(9).unwrap(),
        Data::read(root.path(), &repo, 9).unwrap(),
    ] {
        assert_eq!(loaded.settled_contexts, rec.settled_contexts);
        assert_eq!(loaded.settlement_contexts("head-a"), expected);
    }
}

#[test]
fn local_lock_refuses_symlinks_and_enforces_private_mode() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let lock_path = dir.path().join("lock");
    let guard = LocalLock::take(&lock_path).unwrap();
    let mode = fs::symlink_metadata(&lock_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    drop(guard);

    let symlink_path = dir.path().join("symlink.lock");
    let target = dir.path().join("outside");
    std::os::unix::fs::symlink(&target, &symlink_path).unwrap();
    assert!(LocalLock::take(&symlink_path).is_err());
    assert!(!target.exists(), "LocalLock followed symlink");
}
