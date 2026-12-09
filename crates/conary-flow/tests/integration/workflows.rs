//! What this repository's own CI runs, and on what (FieldmouseWorks/Conary#706),
//! read from its workflow files. A change to a trigger that stops something
//! gating a landing would fail nothing on its own: the train would go on
//! landing without it. So these say it.
use serde_yaml_ng::Value;
use std::path::Path;

/// The workflow `name` in `.github/workflows`, as YAML.
fn workflow(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.github/workflows")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_yaml_ng::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// The branches a push of which runs `wf`.
fn pushed(wf: &Value) -> Vec<String> {
    wf["on"]["push"]["branches"]
        .as_sequence()
        .map(|b| {
            b.iter()
                .filter_map(|b| b.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// What job `job`'s steps run, one line each.
fn runs(wf: &Value, job: &str) -> String {
    wf["jobs"][job]["steps"]
        .as_sequence()
        .unwrap_or_else(|| panic!("no job {job}"))
        .iter()
        .filter_map(|s| s["run"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn condition<'a>(wf: &'a Value, job: &str) -> &'a str {
    wf["jobs"][job]["if"].as_str().unwrap_or_default()
}

/// The repository's own file `name`, as text.
fn file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Job `job`'s steps.
fn steps<'a>(wf: &'a Value, job: &str) -> &'a [Value] {
    wf["jobs"][job]["steps"]
        .as_sequence()
        .unwrap_or_else(|| panic!("no job {job}"))
}

/// The plain-cargo build: on each train candidate and main, the tests, the
/// release build and its archive, so the standalone build gates every
/// landing; on a PR only its fast part, formatting and clippy. What lands
/// gets its formatting and clippy from the flake gate, which runs on the
/// same pushes (below) with the same toolchain, so they don't run twice.
#[test]
fn plain_cargo_tests_and_builds_what_lands_and_lints_a_pr() {
    let wf = workflow("cargo.yml");
    let branches = pushed(&wf);
    for branch in ["main", "conary/train/**"] {
        assert!(
            branches.iter().any(|b| b == branch),
            "no push of {branch} runs it: {branches:?}"
        );
    }
    assert!(!wf["on"]["pull_request"].is_null(), "a PR runs none of it");

    // What lands: the tests, the release build and its archive.
    assert_eq!(condition(&wf, "cargo"), "github.event_name == 'push'");
    let whole = runs(&wf, "cargo");
    for step in [
        "cargo test --workspace --locked",
        "cargo build --release --locked",
    ] {
        assert!(whole.contains(step), "the whole run lacks {step:?}");
    }
    assert!(
        steps(&wf, "cargo")
            .iter()
            .any(|s| s["uses"].as_str() == Some("./.github/actions/package-release")),
        "the whole run packages no release archive"
    );
    // Its formatting and clippy are the flake gate's.
    assert!(
        !whole.contains("cargo fmt") && !whole.contains("cargo clippy"),
        "{whole}"
    );
    let flake = file("flake.nix");
    for check in [
        "rust-fmt = craneLib.cargoFmt",
        "rust-clippy = craneLib.cargoClippy",
        "cargoClippyExtraArgs = \"--all-targets -- -D warnings\";",
    ] {
        assert!(flake.contains(check), "the flake gate lacks {check:?}");
    }

    // A PR's: formatting and clippy, and nothing that builds or tests more.
    let lint = condition(&wf, "lint");
    assert!(
        lint.starts_with("github.event_name == 'pull_request'"),
        "{lint}"
    );
    let fast = runs(&wf, "lint");
    assert!(fast.contains("cargo fmt --all -- --check"), "{fast}");
    assert!(
        fast.contains("cargo clippy --workspace --all-targets --locked -- -D warnings"),
        "{fast}"
    );
    assert!(
        !fast.contains("cargo test") && !fast.contains("cargo build"),
        "{fast}"
    );
}

/// Each plain-cargo job restores its build from the Actions cache, pinned
/// to a commit, before it runs Cargo. A run reads only its own ref's caches
/// and the default branch's, so what lands saves from main alone (a train
/// candidate's branch never runs again, and its cache would push main's
/// out), and a PR's lint saves its own, for the PR's later pushes.
#[test]
fn plain_cargo_caches_its_build_saving_from_main_and_a_prs_own_runs() {
    let wf = workflow("cargo.yml");
    for (job, save_if) in [
        ("cargo", Some("${{ github.ref == 'refs/heads/main' }}")),
        ("lint", None),
    ] {
        let steps = steps(&wf, job);
        let cached: Vec<usize> = (0..steps.len())
            .filter(|&i| {
                steps[i]["uses"]
                    .as_str()
                    .is_some_and(|u| u.starts_with("Swatinem/rust-cache@"))
            })
            .collect();
        let [cache] = cached[..] else {
            panic!("{job}: {} cache steps, not one", cached.len());
        };
        let pin = steps[cache]["uses"].as_str().unwrap();
        let commit = pin.split_once('@').unwrap().1;
        assert!(
            commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
            "{job}: {pin} isn't pinned to a commit"
        );
        let cargo = steps
            .iter()
            .position(|s| s["run"].as_str().is_some_and(|r| r.contains("cargo ")))
            .unwrap_or_else(|| panic!("{job} runs no cargo"));
        assert!(cache < cargo, "{job}: Cargo runs before the cache restores");
        assert_eq!(
            steps[cache]["with"]["save-if"].as_str(),
            save_if,
            "{job}: what saves its cache"
        );
    }
}

/// One concurrency key for every workflow that has one: a PR's new run (a
/// push, a reopen or a retarget) cancels its last one, and a push's run (a
/// train candidate's, main's) or a title or body edit's is its own, so it
/// never cancels another. flake-retarget.yml is named as flake.yml is, so
/// a retarget cancels the gate's run for the PR's old base, and a title or
/// body edit's run there, whose job skips, never cancels the PR's gate.
#[test]
fn a_prs_new_run_cancels_its_last_and_nothing_cancels_a_push() {
    let names = [
        "cargo.yml",
        "code-scanning.yml",
        "flake.yml",
        "flake-retarget.yml",
    ];
    let key = &workflow("cargo.yml")["concurrency"];
    let group = key["group"].as_str().unwrap_or_default();
    for part in [
        "github.event_name == 'pull_request'",
        "(github.event.action != 'edited' || github.event.changes.base)",
        "format('pr-{0}', github.event.pull_request.number)",
        "format('run-{0}', github.run_id)",
    ] {
        assert!(group.contains(part), "the key lacks {part:?}: {group}");
    }
    assert_eq!(key["cancel-in-progress"].as_bool(), Some(true));
    for name in names {
        assert_eq!(&workflow(name)["concurrency"], key, "{name}");
    }
    assert_eq!(
        workflow("flake.yml")["name"],
        workflow("flake-retarget.yml")["name"]
    );
}

/// The flake gate: whole on each train candidate, where it's the one run
/// conaryd counts for `check / check`, and reused on main's push of the
/// tree it passed. A PR to main is landed by the train, so its own run
/// checks only its commits and its negative (burrow's `pr-gate` off). The
/// retarget workflow runs the same gate, so a PR moved onto main is checked
/// as one opened there, and one moved onto another branch gets the whole
/// gate (burrow skips it only for a PR to the default branch).
#[test]
fn the_flake_gate_runs_on_each_candidate_and_a_pr_into_main_checks_only_its_commits() {
    let flake = workflow("flake.yml");
    let branches = pushed(&flake);
    for branch in ["main", "conary/train/**"] {
        assert!(
            branches.iter().any(|b| b == branch),
            "no push of {branch} runs the gate: {branches:?}"
        );
    }
    for name in ["flake.yml", "flake-retarget.yml"] {
        let wf = workflow(name);
        let with = &wf["jobs"]["check"]["with"];
        assert_eq!(
            with["pr-gate"].as_bool(),
            Some(false),
            "{name}: a PR into main runs the whole gate"
        );
        assert_eq!(with["gate-reuse"].as_bool(), Some(true), "{name}");
    }
    // The two run one gate: the same shared workflow, with the same inputs.
    let (flake, retarget) = (workflow("flake.yml"), workflow("flake-retarget.yml"));
    assert_eq!(
        flake["jobs"]["check"]["uses"],
        retarget["jobs"]["check"]["uses"]
    );
    assert_eq!(
        flake["jobs"]["check"]["with"],
        retarget["jobs"]["check"]["with"]
    );
}
