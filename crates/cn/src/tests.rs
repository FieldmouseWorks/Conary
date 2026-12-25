use super::exit::{refused, unavailable};
use super::*;
use conary_github::anchor::AnchorError;
use conary_github::undo::Stopped;
use conary_github::undo::UndoError;
use conary_github::undo::{How, Undone};
use conary_github::{ApiError, IngestError};

#[test]
fn undo_requires_a_nonblank_reason_for_every_selection() {
    for selection in [
        vec!["o/r#1"],
        vec!["--actor", "session"],
        vec!["--since", "1", "--repo", "o/r"],
    ] {
        for reason in [None, Some(""), Some(" \t\n\u{2003}")] {
            let mut args = vec!["cn", "undo", "--anchor-repo", "o/ledger"];
            args.extend(&selection);
            if let Some(reason) = reason {
                args.extend(["--reason", reason]);
            }
            let error = Cli::try_parse_from(&args)
                .err()
                .expect("a reason is required");
            if reason.is_none() {
                assert!(error.to_string().contains("--reason"), "{error}");
            } else {
                assert!(error.to_string().contains("nonblank reason"), "{error}");
            }
        }
        let reason =
            "Red run https://github.com/o/r/actions/runs/1: check failed; error: missing value";
        let mut args = vec!["cn", "undo", "--anchor-repo", "o/ledger"];
        args.extend(&selection);
        args.extend(["--reason", reason]);
        let cli = Cli::try_parse_from(&args).unwrap();
        assert!(matches!(cli.command, Command::Undo { reason: got, .. } if got == reason));
    }
}

// Every query, and only a query, is asked at a time; asked so, it
// reads the ledger as it stood then.
#[test]
fn at_asks_any_query_and_only_a_query_as_the_ledger_stood_then() {
    use conary_core::op::{Actor, ActorKind, Body};
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().to_str().unwrap();
    let parse = |args: &[&str]| Cli::try_parse_from([&["cn", "--ledger", ledger], args].concat());
    for args in [
        &["at", "200", "log", "--repo", "o/r"][..],
        &["at", "200", "why", "f:1", "-C", "/"],
        &["log"],
        &["why", "f:1"],
    ] {
        assert!(parse(args).is_ok(), "{args:?}");
    }
    for args in [
        &["at", "200", "undo", "o/r#1"][..],
        &["at", "200", "sync", "o/r"],
        &["at", "200", "at", "100", "log"],
        &["at", "yesterday", "log"],
        &["at", "200"],
    ] {
        assert!(parse(args).is_err(), "{args:?}");
    }

    let key = log::load_or_create_key(&log::key_path(dir.path())).unwrap();
    let lock = log::Lock::take(dir.path()).unwrap();
    log::save_anchor(&lock, None, "c0").unwrap();
    let mut store = conary_core::Store::open(lock, key, None).unwrap();
    for (pr, at) in [(1, 100), (2, 300)] {
        let author = Actor {
            kind: ActorKind::Person,
            login: "someone".into(),
            id: None,
            session: None,
        };
        let change = ChangeId::new().unwrap();
        let repo = "o/r".parse().unwrap();
        store
            .record_at(
                Body::Observe {
                    change,
                    repo,
                    pr,
                    author,
                },
                at,
            )
            .unwrap();
    }
    let cli = parse(&["at", "200", "log"]).unwrap();
    let prs = |at| -> Vec<u64> { read(&cli, at).unwrap().changes().map(|c| c.pr).collect() };
    assert_eq!(prs(Some(200)), [1]);
    assert_eq!(prs(None), [1, 2]);
}

// A policy file is checked as `cn class` reads it: one this cn doesn't
// know a key of is refused, so a machine's build of it fails.
#[test]
fn policy_checks_a_file_as_class_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let check = |body: &str| {
        let file = dir.path().join("policy.json");
        std::fs::write(&file, body).unwrap();
        run(&Cli::try_parse_from(["cn", "policy", file.to_str().unwrap()]).unwrap())
    };
    assert!(check(r#"{"r2": ["^secrets/"], "docs": ["^docs/"]}"#).is_ok());
    for bad in [
        r#"{"dcs": []}"#,
        r#"{"hidden": []}"#,
        r#"{"r2": ["("]}"#,
        "not json",
    ] {
        assert!(check(bad).is_err(), "{bad}");
    }
}

#[test]
fn help_never_shows_the_token_command() {
    use clap::CommandFactory;
    let cli = Cli::command();
    let args: Vec<_> = cli
        .get_subcommands()
        .flat_map(|c| c.get_arguments())
        .filter(|a| a.get_id() == "token_command")
        .collect();
    assert!(!args.is_empty());
    assert!(args.iter().all(|a| a.is_hide_env_values_set()));
}

// Which runners were started fresh is the machine's to say, for every
// cn it runs: a cn that doesn't count by it yet ignores it, where it
// would refuse a flag it doesn't know.
#[test]
fn the_fresh_runners_are_a_machine_setting() {
    use clap::CommandFactory;
    let cli = Cli::command();
    for (group, name) in [("attest", "job")] {
        let command = cli
            .find_subcommand(group)
            .and_then(|t| t.find_subcommand(name))
            .unwrap_or_else(|| panic!("cn {group} {name}"));
        for (long, env) in [
            ("fresh-runners", "CONARY_FRESH_RUNNERS"),
            ("signer-workflow", "CONARY_SIGNER_WORKFLOWS"),
        ] {
            let arg = command
                .get_arguments()
                .find(|a| a.get_long() == Some(long))
                .unwrap_or_else(|| panic!("cn {group} {name} --{long}"));
            assert_eq!(arg.get_env().and_then(|e| e.to_str()), Some(env));
        }
    }
    // A door's token command is as secret as any.
    let job = cli
        .find_subcommand("attest")
        .and_then(|t| t.find_subcommand("job"))
        .unwrap();
    let token_command = job
        .get_arguments()
        .find(|a| a.get_id() == "token_command")
        .expect("cn attest job --token-command");
    assert!(token_command.is_hide_env_values_set());
}

#[test]
fn attest_job_parses_multiple_signer_workflows_and_rejects_blank_entries() {
    let a = "org/a/.github/workflows/ci.yml";
    let b = "org/b/.github/workflows/cargo.yml";
    let parse_with = |extra: &[&str]| {
        let mut args = vec![
            "cn",
            "attest",
            "job",
            "--audience",
            "aud",
            "--repo",
            "org/r",
        ];
        args.extend_from_slice(extra);
        Cli::try_parse_from(args)
    };
    // Repeatable flag.
    assert!(parse_with(&["--signer-workflow", a, "--signer-workflow", b]).is_ok());
    // Comma-separated flag.
    assert!(parse_with(&["--signer-workflow", &format!("{a},{b}")]).is_ok());
    // Missing signer workflow fails.
    assert!(parse_with(&[]).is_err());
    // Blank entries fail.
    for bad in ["", &format!("{a},,{b}"), &format!("{a},"), &format!(",{b}")] {
        assert!(parse_with(&["--signer-workflow", bad]).is_err(), "{bad:?}");
    }
    // Env parsing via clap Arg::env matches comma-separated and rejects blank entries.
    use clap::CommandFactory;
    let cmd = Cli::command();
    let job = cmd
        .find_subcommand("attest")
        .and_then(|t| t.find_subcommand("job"))
        .unwrap();
    let arg = job
        .get_arguments()
        .find(|a| a.get_long() == Some("signer-workflow"))
        .unwrap();
    assert_eq!(arg.get_value_delimiter(), Some(','));
    assert!(arg.is_required_set());
}

#[test]
fn the_token_command_then_gh_token_then_github_token_and_an_empty_one_is_none() {
    let token = |command, gh, github| {
        choose_tokens(command, gh, github)
            .map(|t| t.of("o/r").unwrap())
            .map_err(|e| e.to_string())
    };
    assert_eq!(
        token(Some("printf c-%s"), Some("g"), None),
        Ok("c-o/r".into())
    );
    assert_eq!(token(Some(" "), Some("g"), Some("h")), Ok("g".into()));
    assert_eq!(token(None, Some(""), Some("h")), Ok("h".into()));
    assert_eq!(token(None, Some("g"), Some("h")), Ok("g".into()));
    for (gh, github) in [(None, None), (Some(""), Some(" "))] {
        assert!(
            token(None, gh, github)
                .unwrap_err()
                .contains("set GH_TOKEN")
        );
    }
}

#[test]
fn notes_are_written_only_for_repos_the_ledger_keeps() {
    use conary_core::op::{Actor, ActorKind, Body};
    let dir = tempfile::tempdir().unwrap();
    let lock = log::Lock::take(dir.path()).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
    let mut store = conary_core::Store::open(lock, key, None).unwrap();
    let kept: Repo = "o/kept".parse().unwrap();
    let change = ChangeId::new().unwrap();
    store
        .record(Body::Observe {
            change,
            repo: kept.clone(),
            pr: 5,
            author: Actor {
                kind: ActorKind::Agent,
                login: "a".into(),
                id: None,
                session: None,
            },
        })
        .unwrap();
    let stranger: Repo = "o/stranger".parse().unwrap();
    let done = Undid::default();
    let ledger = store.ledger();
    assert_eq!(
        noted(ledger, &done, Some(change), Some(&kept)),
        std::slice::from_ref(&kept)
    );
    assert!(noted(ledger, &done, None, Some(&stranger)).is_empty());
    assert_eq!(noted(ledger, &done, Some(change), Some(&stranger)), [kept]);
}

#[test]
fn a_change_is_named_by_its_id_or_its_pr() {
    let ledger = Ledger::default();
    let id = ChangeId::new().unwrap();
    assert_eq!(named(&ledger, &id.to_string()).unwrap(), id);
    let refused = |said: &str| named(&ledger, said).unwrap_err().to_string();
    assert!(refused("o/r#5").contains("o/r#5 isn't in the ledger"));
    assert!(refused("o#5").contains("as OWNER/NAME"));
    assert!(refused("o/r#five").contains("as a PR"));
    assert!(refused("five").contains("as a change id"));
}

#[test]
fn a_refusal_exits_apart_from_a_run_that_stopped() {
    let boxed = |e: Box<dyn std::error::Error>| (refused(&*e), unavailable(&*e));
    let id = ChangeId::new().unwrap();
    assert_eq!(
        boxed(Stopped::from(UndoError::NotLanded(id)).into()),
        (true, false)
    );
    assert_eq!(
        boxed(Unnamed("o/r#5 isn't in the ledger".into()).into()),
        (true, false)
    );
    assert_eq!(
        boxed(attest::Refused("its token expired".into()).into()),
        (true, false)
    );
    assert_eq!(
        boxed(Stopped::from(UndoError::Api(ApiError::new("Server Error"))).into()),
        (false, false)
    );
    assert_eq!(
        boxed(
            Stopped::from(UndoError::Api(ApiError::unavailable(
                conary_github::api::ApiCause::PrimaryRateLimit(403),
                "limit"
            )))
            .into()
        ),
        (false, true)
    );
    assert_eq!(boxed("no token".into()), (false, false));
    // Refused in a repo after an undo opened in another: it stopped.
    let mut stopped = Stopped::from(UndoError::NoTrunk("main".into()));
    stopped.done.undos.push(Undone {
        change: id,
        pr: 7,
        reverts: vec![id],
        left: Vec::new(),
        how: How::Opened { conflicts: false },
        recorded: 1,
    });
    assert_eq!(boxed(stopped.into()), (false, false));
}

#[test]
fn github_unavailable_is_told_through_whatever_wraps_it() {
    let boxed = |e: Box<dyn std::error::Error>| unavailable(&*e);
    assert!(boxed(
        ApiError::unavailable(conary_github::api::ApiCause::PrimaryRateLimit(403), "limit").into()
    ));
    assert!(boxed(
        IngestError::Api(ApiError::unavailable(
            conary_github::api::ApiCause::PrimaryRateLimit(403),
            "limit"
        ))
        .into()
    ));
    assert!(boxed(
        AnchorError::Api(ApiError::unavailable(
            conary_github::api::ApiCause::PrimaryRateLimit(403),
            "limit"
        ))
        .into()
    ));
    assert!(!boxed(IngestError::Api(ApiError::new("refused")).into()));
    assert!(!boxed(AnchorError::Lost("gone".into()).into()));
    assert!(!boxed("no token".into()));
}

#[test]
fn reconcile_outside_since_is_cli_only_on_ingest_sync_and_backfill() {
    use clap::CommandFactory;
    let cmd = Cli::command();
    for name in ["ingest", "sync", "backfill"] {
        let sub = cmd.find_subcommand(name).expect(name);
        let arg = sub
            .get_arguments()
            .find(|a| a.get_long() == Some("reconcile-outside-since"))
            .unwrap_or_else(|| panic!("cn {name} missing --reconcile-outside-since"));
        assert!(
            arg.get_env().is_none(),
            "cn {name} --reconcile-outside-since must have no env var"
        );
    }
    assert!(
        Cli::try_parse_from([
            "cn",
            "sync",
            "--anchor-repo",
            "o/l",
            "--reconcile-outside-since",
            "1797549600000",
            "o/r",
        ])
        .is_ok()
    );
    assert!(
        Cli::try_parse_from([
            "cn",
            "ingest",
            "--anchor-repo",
            "o/l",
            "--reconcile-outside-since",
            "1797549600000",
            "o/r",
            "9",
        ])
        .is_ok()
    );
    assert!(
        Cli::try_parse_from([
            "cn",
            "backfill",
            "--anchor-repo",
            "o/l",
            "--reconcile-outside-since",
            "1797549600000",
            "o/r",
        ])
        .is_ok()
    );
}

#[test]
fn authority_line_formats_status_and_merge_authorities() {
    assert_eq!(
        authority_line(&Authority::Status {
            login: "steward[bot]".into(),
            id: Some(1),
        }),
        "landed on steward[bot]'s settled status (unattested)"
    );
    assert_eq!(
        authority_line(&Authority::Merge {
            login: Some("TusanHomichi".into()),
            id: Some(41281403),
        }),
        "merged on GitHub by TusanHomichi (unattested)"
    );
    assert_eq!(
        authority_line(&Authority::Merge {
            login: None,
            id: None,
        }),
        "merged on GitHub (unattested)"
    );
}

#[test]
fn writer_subcommands_accept_trust_flags_and_fail_closed_on_bad_producer_keys() {
    let cli = Cli::try_parse_from([
        "cn",
        "sync",
        "--anchor-repo",
        "o/l",
        "--signer-workflow",
        "FieldmouseWorks/Conary/.github/workflows/attest.yml,acme/ci/.github/workflows/gate.yaml",
        "--fresh-runners",
        "conary-ephemeral-",
        "o/r",
    ])
    .unwrap();
    let Command::Sync { github, .. } = cli.command else {
        panic!("expected sync");
    };
    let built = trust::build_trust(&github.trust).unwrap().unwrap();
    assert_eq!(built.signers.len(), 2);
    assert_eq!(built.fresh.as_deref(), Some("conary-ephemeral-"));

    // Blank signer or fresh-runners fails parsing.
    assert!(
        Cli::try_parse_from([
            "cn",
            "sync",
            "--anchor-repo",
            "o/l",
            "--signer-workflow",
            "",
            "o/r",
        ])
        .is_err()
    );
    assert!(
        Cli::try_parse_from([
            "cn",
            "sync",
            "--anchor-repo",
            "o/l",
            "--fresh-runners",
            "",
            "o/r",
        ])
        .is_err()
    );

    // Invalid or missing --producer-keys fails closed.
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.json");
    assert!(
        trust::build_trust(&trust::TrustArgs {
            signers: vec![],
            fresh: None,
            producer_keys: Some(missing),
        })
        .is_err()
    );
    let bad = dir.path().join("bad.json");
    std::fs::write(&bad, "not-json").unwrap();
    assert!(
        trust::build_trust(&trust::TrustArgs {
            signers: vec![],
            fresh: None,
            producer_keys: Some(bad),
        })
        .is_err()
    );

    // Empty trust returns None.
    assert!(
        trust::build_trust(&trust::TrustArgs::default())
            .unwrap()
            .is_none()
    );
}

#[test]
fn undo_since_green_cli_flags_parse_and_validate() {
    // Valid stateless red-trunk rollback invocation parses cleanly.
    let parsed = Cli::try_parse_from([
        "cn",
        "undo",
        "--since-green",
        "--repo",
        "FieldmouseWorks/Conary",
        "--reason",
        "cargo CI failed on main",
        "--check",
        "cargo",
        "--ignore-check",
        "gate / gate",
        "--max-commits",
        "10",
        "--dry-run",
    ]);
    assert!(
        parsed.is_ok(),
        "expected --since-green to parse: {:?}",
        parsed.err()
    );

    // `--since-green` without `--repo` must be rejected.
    assert!(
        Cli::try_parse_from([
            "cn",
            "undo",
            "--since-green",
            "--reason",
            "cargo CI failed on main",
        ])
        .is_err()
    );

    // `--since-green` conflicts with `--since` and positional `change`.
    assert!(
        Cli::try_parse_from([
            "cn",
            "undo",
            "--since-green",
            "--since",
            "1000",
            "--repo",
            "FieldmouseWorks/Conary",
            "--reason",
            "cargo CI failed on main",
        ])
        .is_err()
    );
}
