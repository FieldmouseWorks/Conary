//! `cn train`: a repo's train (burrow's `docs/CANON.md`), for the
//! steward to run as its App until conaryd runs the landing flow. It joins
//! the changes the steward settled, builds and splits the candidates, reads
//! their gates, and lands the green ones.

use clap::Subcommand;
use serde_json::{Value, json};

use conary_core::ledger::{Candidate, Ledger};
use conary_core::op::{Left, Repo};
use std::path::PathBuf;

use conary_core::{CandidateId, ChangeId, Policy};
use conary_github::attest::service::Producers;
use conary_github::attest::{Signer, Trust};
use conary_github::train::{self, Joined, Leaving, Negatives, Now, Settings, Stepped};

use crate::{Cli, GithubArgs, Result, read, word, write_notes, write_train};

/// Whose attestations count, as the machine names them. A producer keys
/// file that's named and doesn't read is an error, never no producers.
fn trust(
    signer: &Signer,
    fresh: &Option<String>,
    producers: Option<&std::path::Path>,
) -> Result<Trust> {
    Ok(Trust {
        signer: signer.clone(),
        fresh: fresh.clone(),
        producers: match producers {
            Some(path) => Producers::load(path)?,
            None => Producers::default(),
        },
    })
}

/// Why a join held a PR out ([`Joined::Raised`]), as the steward shows it.
const RAISED: &str =
    "labelled to raise its class since it was classed, to be settled with the label";

#[derive(Subcommand)]
pub enum TrainCommand {
    /// Put a PR in its repo's train: everything but the gate says its head
    /// can land. Refused when the PR's head on GitHub is another; held when
    /// it left as it is (red alone, a conflict, an empty merge, a refused
    /// merge) and nothing has moved since; left out when it targets another
    /// branch than the default one; and, with --negative, unproven until
    /// its revision's negative counts.
    Join {
        /// The repository, as owner/name.
        repo: Repo,
        /// The PR's number.
        pr: u64,
        /// The head that was settled.
        #[arg(long)]
        head: String,
        /// Each raise label (`r2`, `review`) it was settled with, as `cn
        /// class` said (its `raised`). It joins only when they're every
        /// raise its change has, labels now included: one it wasn't settled
        /// with holds it out until it's settled with it.
        #[arg(long = "raised", value_name = "LABEL")]
        raised: Vec<String>,
        /// The class policy, a JSON file (burrow's docs/CANON.md). Its
        /// class is the policy's (`cn class`): an R2 one rides in a
        /// candidate of its own, which lands only while trunk is still the
        /// candidate's base.
        #[arg(long, env = "CONARY_POLICY")]
        policy: PathBuf,
        /// The check run that runs a PR's new tests on its base's code (the
        /// shared CI's `negative`, under its caller's job). A PR joins only
        /// once that run's attestation, by the signer workflow, holds for
        /// its revision and says they failed there, or that it adds no test
        /// to code.
        #[arg(long, value_name = "CHECK", requires = "signer", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        negative: Option<String>,
        /// As for a step: the workflow whose attestation of a negative
        /// counts.
        #[arg(
            long = "signer-workflow",
            env = "CONARY_SIGNER_WORKFLOW",
            value_name = "OWNER/REPO/PATH"
        )]
        signer: Option<Signer>,
        /// As for a step: the runners a negative's attestation counts from,
        /// besides GitHub's own.
        #[arg(long = "fresh-runners", env = "CONARY_FRESH_RUNNERS", value_name = "PREFIX", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        fresh: Option<String>,
        /// As for a step: the services whose signed negatives count.
        #[arg(
            long = "producer-keys",
            env = "CONARY_PRODUCER_KEYS",
            value_name = "FILE"
        )]
        producers: Option<PathBuf>,
        #[command(flatten)]
        github: GithubArgs,
    },
    /// Take a PR out of its repo's train. One in the candidate in flight
    /// stays while that candidate's landing of a PR is open, until a step
    /// settles it.
    Leave {
        /// The repository, as owner/name.
        repo: Repo,
        /// The PR's number.
        pr: u64,
        /// unready (it can't land but for the gate any more), conflict (its
        /// head won't merge), empty (its merge would change nothing) or
        /// refused (GitHub refused its merge).
        #[arg(long, value_parser = spelled::<Left>)]
        why: Left,
        #[command(flatten)]
        github: GithubArgs,
    },
    /// One step of a repo's train, to run on each of its events: finish the
    /// candidates whose landings all came through, build the next if none
    /// is in flight, read the gate of the one that is and say its verdict,
    /// land a green one's PRs in order, and delete the branches of every
    /// other. Says what it did and where the train is: idle, gating (on its
    /// train branch) or landing (waiting on GitHub to show a merge). Trunk
    /// is the repo's default branch, as GitHub says it is.
    Step {
        /// The repository, as owner/name.
        repo: Repo,
        /// The most changes a candidate holds.
        #[arg(long, default_value_t = train::DEFAULT_SIZE)]
        size: std::num::NonZeroUsize,
        /// A check the gate waits for before it can be green, even before it
        /// reports, whose pass counts only with its job's attestation: the
        /// repo's gate, as its shared CI runs it. Repeat for each; a step
        /// needs one.
        #[arg(long = "require", value_name = "CHECK")]
        require: Vec<String>,
        /// The workflow whose jobs' attestations count, as
        /// `owner/repo/.github/workflows/FILE` (as `gh attestation verify
        /// --signer-workflow` takes it), at a commit on that repo's default
        /// branch: the shared CI the machine trusts to sign. A machine
        /// setting, like the fresh runners.
        #[arg(
            long = "signer-workflow",
            env = "CONARY_SIGNER_WORKFLOW",
            value_name = "OWNER/REPO/PATH"
        )]
        signer: Signer,
        /// What the name of each self-hosted runner started fresh for one
        /// job starts with, as the launcher of such runners names them. A
        /// required pass counts only from such a runner or one of GitHub's
        /// own: one that took a job before it could have signed in its name.
        /// A machine setting, like the ledger's: one with such runners sets
        /// it for every `cn`.
        #[arg(long = "fresh-runners", env = "CONARY_FRESH_RUNNERS", value_name = "PREFIX", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        fresh: Option<String>,
        /// The machine's producer keys, a JSON file
        /// (docs/ci-attestation.md, service producer attestations): the services on it (reviewers,
        /// proof, judge and negative jobs) whose signed results count, each
        /// for the checks it names. A machine setting, like the signer: with
        /// none, no service's result counts.
        #[arg(
            long = "producer-keys",
            env = "CONARY_PRODUCER_KEYS",
            value_name = "FILE"
        )]
        producers: Option<PathBuf>,
        #[command(flatten)]
        github: GithubArgs,
    },
    /// Drop a candidate whose gate won't finish, the stall watchdog's last
    /// word: its changes wait again, as they joined.
    Drop {
        /// The repository, as owner/name.
        repo: Repo,
        candidate: CandidateId,
        #[command(flatten)]
        github: GithubArgs,
    },
    #[command(flatten)]
    Query(TrainQuery),
}

/// What `train` reads without writing, which `at` asks too.
#[derive(Subcommand)]
pub enum TrainQuery {
    /// The repo's train as the ledger holds it.
    Show {
        /// The repository, as owner/name.
        repo: Repo,
    },
}

/// A word as the ledger spells it: `unready`, `green`.
fn spelled<T: serde::de::DeserializeOwned>(s: &str) -> std::result::Result<T, String> {
    serde_json::from_value(Value::String(s.to_owned())).map_err(|e| e.to_string())
}

/// A train query's answer, from the ledger as it is or as it stood `at` a
/// time.
pub fn query(cli: &Cli, q: &TrainQuery, at: Option<i64>) -> Result<()> {
    let TrainQuery::Show { repo } = q;
    let ledger = read(cli, at)?;
    print(cli, show(&ledger, repo), || human_show(&ledger, repo));
    Ok(())
}

pub fn run(cli: &Cli, command: &TrainCommand) -> Result<()> {
    let (repo, github) = match command {
        TrainCommand::Query(q) => return query(cli, q, None),
        TrainCommand::Join { repo, github, .. }
        | TrainCommand::Leave { repo, github, .. }
        | TrainCommand::Step { repo, github, .. }
        | TrainCommand::Drop { repo, github, .. } => (repo, github),
    };
    let (mut a, api, config) = write_train(cli, github)?;
    let store = &mut a.store;
    let done: Result<(Value, String)> = match command {
        TrainCommand::Join {
            pr,
            head,
            raised,
            policy,
            negative,
            signer,
            fresh,
            producers,
            ..
        } => {
            let policy = Policy::load(policy)?;
            let negatives = match (negative, signer) {
                (Some(check), Some(signer)) => Some(Negatives {
                    check: check.clone(),
                    trust: trust(signer, fresh, producers.as_deref())?,
                }),
                (Some(_), None) => unreachable!("--negative requires --signer-workflow"),
                (None, _) => None,
            };
            train::join(
                store,
                &api,
                &api,
                &config,
                repo,
                *pr,
                head,
                raised,
                &policy,
                negatives.as_ref(),
            )
            .map(|joined| match joined {
                Joined::Joined | Joined::Already => {
                    let new = joined == Joined::Joined;
                    let said = if new { "joined" } else { "already in" };
                    (
                        json!({"pr": pr, "joined": new}),
                        format!("{repo}#{pr}: {said} the train at {head}"),
                    )
                }
                Joined::Held(why) => (
                    json!({"pr": pr, "joined": false, "held": word(why)}),
                    format!("{repo}#{pr}: held out of the train: {why}"),
                ),
                // Said in words, since the steward shows a hold it doesn't
                // know as it's said.
                Joined::Raised => (
                    json!({"pr": pr, "joined": false, "held": RAISED}),
                    format!("{repo}#{pr}: held out of the train: {RAISED}"),
                ),
                Joined::Elsewhere(base) => (
                    json!({"pr": pr, "joined": false, "targets": base}),
                    format!(
                        "{repo}#{pr}: not in the train: it targets {base}, not the default branch"
                    ),
                ),
                Joined::Unproven(why) => (
                    json!({"pr": pr, "joined": false, "unproven": why}),
                    format!("{repo}#{pr}: not in the train yet: {why}"),
                ),
                Joined::Capped => (
                    json!({"pr": pr, "joined": false, "capped": head}),
                    format!(
                        "{repo}#{pr}: not in the train: {head} reached GitHub's 1,000-status cap for the train's status; push a new commit"
                    ),
                ),
            })
            .map_err(Into::into)
        }
        TrainCommand::Leave { pr, why, .. } => {
            train::leave(store, &api, &api, &config, repo, *pr, *why)
                .map(|left| match left {
                    Leaving::Left | Leaving::LeftCapped | Leaving::NotIn => {
                        let gone = left.left();
                        let said = if gone { "left" } else { "wasn't in" };
                        (
                            json!({"pr": pr, "left": gone}),
                            format!("{repo}#{pr}: {said} the train"),
                        )
                    }
                    Leaving::Landing(landing) => (
                        json!({"pr": pr, "left": false, "landing": landing}),
                        format!(
                            "{repo}#{pr}: still in the train: #{landing} is landing, and a step settles that first"
                        ),
                    ),
                })
                .map_err(Into::into)
        }
        TrainCommand::Step {
            size,
            require,
            signer,
            fresh,
            producers,
            ..
        } => {
            let settings = Settings {
                size: size.get(),
                require: require.clone(),
                trust: trust(signer, fresh, producers.as_deref())?,
            };
            train::step(store, &api, &api, &config, repo, &settings)
                .map(|s| (stepped(&s), human_stepped(repo, &s)))
                .map_err(Into::into)
        }
        TrainCommand::Drop { candidate, .. } => {
            train::drop_candidate(store, &api, &api, &config, repo, *candidate)
                .map(|()| {
                    (
                        json!({"candidate": candidate.to_string(), "verdict": "dropped"}),
                        format!("{repo}: candidate {candidate} dropped"),
                    )
                })
                .map_err(Into::into)
        }
        TrainCommand::Query(_) => unreachable!("answered above"),
    };
    // What was recorded before a failure is anchored all the same.
    a.publish(&api)?;
    write_notes(&api, &a, github, repo)?;
    let (json, human) = done?;
    print(cli, json, || human);
    Ok(())
}

fn print(cli: &Cli, json: Value, human: impl FnOnce() -> String) {
    if cli.human {
        println!("{}", human());
    } else {
        println!("{json}");
    }
}

fn stepped(s: &Stepped) -> Value {
    serde_json::to_value(s).expect("a step serializes")
}

fn human_stepped(repo: &Repo, s: &Stepped) -> String {
    let mut lines = Vec::new();
    for c in &s.conflicts {
        let onto = if c.onto.is_empty() {
            String::new()
        } else {
            format!(" and {}", list(&c.onto))
        };
        lines.push(format!(
            "{repo}#{}: won't merge onto {}{onto}, left the train",
            c.pr, c.base
        ));
    }
    for e in &s.empty {
        let onto = if e.onto.is_empty() {
            String::new()
        } else {
            format!(" and {}", list(&e.onto))
        };
        lines.push(format!(
            "{repo}#{}: changes nothing on {}{onto}, left the train",
            e.pr, e.base
        ));
    }
    for (id, verdict) in &s.verdicts {
        lines.push(format!("{repo}: candidate {id} {}", word(verdict)));
    }
    for r in &s.red {
        let checks: Vec<&str> = r.failed.iter().map(|f| f.check.as_str()).collect();
        lines.push(format!(
            "{repo}#{}: red alone ({}), left the train",
            r.pr,
            checks.join(", ")
        ));
    }
    for pr in &s.released {
        lines.push(format!(
            "{repo}#{pr}: the gate it was red alone in passed since, free to join again"
        ));
    }
    for left in &s.unread {
        lines.push(format!(
            "{repo}#{}: still held red alone, its gate unread ({})",
            left.pr, left.why
        ));
    }
    for pr in &s.landed {
        lines.push(format!("{repo}#{pr}: merged"));
    }
    for r in &s.refused {
        lines.push(format!(
            "{repo}#{}: GitHub refused its merge ({}), left the train",
            r.pr, r.why
        ));
    }
    for pr in &s.unready {
        lines.push(format!(
            "{repo}#{pr}: the steward no longer says it's settled, left the train"
        ));
    }
    for pr in &s.reseated {
        lines.push(format!(
            "{repo}#{pr}: classed R2 after it joined, back in the train alone"
        ));
    }
    for id in &s.finished {
        lines.push(format!("{repo}: candidate {id} landed whole"));
    }
    lines.push(match &s.now {
        Now::Idle => format!("{repo}: nothing in the train"),
        Now::Gating {
            candidate,
            branch,
            prs,
            waiting,
            ..
        } => {
            let on = if waiting.is_empty() {
                "no check yet".to_owned()
            } else {
                waiting.join(", ")
            };
            format!(
                "{repo}: candidate {candidate} gating on {branch}: {}, waiting on {on}",
                list(prs)
            )
        }
        Now::Landing {
            candidate,
            landings,
        } => {
            let prs: Vec<u64> = landings.iter().map(|l| l.pr).collect();
            let first = list(&prs[..prs.len().min(1)]);
            format!(
                "{repo}: candidate {candidate} green, landing {}: waiting on GitHub to show {first} merged",
                list(&prs)
            )
        }
    });
    lines.join("\n")
}

fn list(prs: &[u64]) -> String {
    prs.iter()
        .map(|pr| format!("#{pr}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn pr_of(ledger: &Ledger, change: ChangeId) -> u64 {
    ledger.change(change).map_or(0, |c| c.pr)
}

fn candidate(ledger: &Ledger, c: &Candidate) -> Value {
    json!({
        "candidate": c.id.to_string(),
        "state": serde_json::to_value(&c.state).expect("a state serializes"),
        "prs": c.changes.iter().map(|m| pr_of(ledger, m.change)).collect::<Vec<_>>(),
        "landed": c.landed.iter().map(|id| pr_of(ledger, *id)).collect::<Vec<_>>(),
        "base": c.base.to_string(),
        "commit": c.commit.to_string(),
        "of": c.of.map(|id| id.to_string()),
        "alone": c.alone,
        "same_tree": c.same_tree(),
    })
}

fn show(ledger: &Ledger, repo: &Repo) -> Value {
    let Some(t) = ledger.train(repo) else {
        return json!({"joined": [], "in_flight": null, "red_alone": [], "candidates": []});
    };
    json!({
        "joined": t.joined().iter().map(|m| json!({
            "pr": pr_of(ledger, m.change),
            "change": m.change.to_string(),
            "revision": m.revision.to_string(),
            "alone": t.alone(m.change),
        })).collect::<Vec<_>>(),
        "in_flight": t.in_flight().map(|id| id.to_string()),
        // A train with any of these has a step to take however idle it is.
        "red_alone": ledger.red_alone(repo).iter()
            .filter_map(|id| ledger.candidate(*id))
            .map(|c| pr_of(ledger, c.changes[0].change))
            .collect::<Vec<_>>(),
        "candidates": t.candidates().iter()
            .filter_map(|id| ledger.candidate(*id))
            .map(|c| candidate(ledger, c))
            .collect::<Vec<_>>(),
    })
}

fn human_show(ledger: &Ledger, repo: &Repo) -> String {
    let Some(t) = ledger.train(repo) else {
        return format!("{repo}: no train");
    };
    let joined: Vec<u64> = t.joined().iter().map(|m| pr_of(ledger, m.change)).collect();
    let mut lines = vec![format!("{repo}: in the train {}", list(&joined))];
    for c in t.candidates().iter().filter_map(|id| ledger.candidate(*id)) {
        let prs: Vec<u64> = c.changes.iter().map(|m| pr_of(ledger, m.change)).collect();
        let state = serde_json::to_value(&c.state).expect("a state serializes");
        let state = state["state"].as_str().unwrap_or_default().to_owned();
        lines.push(format!("  {} {state:<8} {}", c.id, list(&prs)));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use crate::Cli;

    // Whose CI signs evidence is the machine's to say too, with no default:
    // a step can't count a pass without it, nor a join a negative.
    #[test]
    fn the_signer_workflow_is_a_machine_setting_that_a_step_and_a_negative_need() {
        use clap::CommandFactory;
        let cli = Cli::command();
        let train = cli.find_subcommand("train").expect("cn train");
        for name in ["step", "join"] {
            let signer = train
                .find_subcommand(name)
                .and_then(|c| {
                    c.get_arguments()
                        .find(|a| a.get_long() == Some("signer-workflow"))
                })
                .unwrap_or_else(|| panic!("cn train {name} --signer-workflow"));
            assert_eq!(
                signer.get_env().and_then(|e| e.to_str()),
                Some("CONARY_SIGNER_WORKFLOW"),
                "{name}"
            );
            assert!(signer.get_default_values().is_empty(), "{name}");
        }
        let parse = |args: &[&str]| {
            Cli::try_parse_from(
                ["cn", "--ledger", "/l", "train"]
                    .iter()
                    .chain(args)
                    .chain(&["--anchor-repo", "o/a"]),
            )
            .map(|_| ())
            .map_err(|e| e.kind())
        };
        let signer = ["--signer-workflow", "o/ci/.github/workflows/g.yml"];
        let step = ["step", "o/r", "--require", "check"];
        assert_eq!(
            parse(&step),
            Err(clap::error::ErrorKind::MissingRequiredArgument)
        );
        assert_eq!(parse(&[&step[..], &signer].concat()), Ok(()));
        let join = ["join", "o/r", "1", "--head", "h", "--policy", "/p"];
        assert_eq!(parse(&join), Ok(()));
        let negative = [&join[..], &["--negative", "check / negative"]].concat();
        assert_eq!(
            parse(&negative),
            Err(clap::error::ErrorKind::MissingRequiredArgument)
        );
        assert_eq!(parse(&[&negative[..], &signer].concat()), Ok(()));
    }
}
