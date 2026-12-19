//! Negative CI attestation lookups cached by `(repo, check_run_id, tree, trust_hash)`.
//!
//! When a completed successful GitHub Actions check run cleanly fails
//! attestation verification under the current CI trust configuration (no
//! attestation artifact, untrusted signer, mismatched tree, unverified runner,
//! etc.), remembering that refusal lets repeat syncs skip repeating `job` and
//! `artifacts` calls until the tree, trust configuration, or TTL changes.
//!
//! Transient API errors and service producer statements are never recorded here.

use conary_core::op::Repo;
use rusqlite::OptionalExtension;

use super::bases::is_commit;
use super::{Cache, now_ms};
use crate::attest::Trust;

/// Domain tag for [`trust_fingerprint`].
const TRUST_DOMAIN: &[u8] = b"conary attest miss trust v1";

/// Deterministic BLAKE3 lowercase-hex fingerprint over sorted, deduplicated,
/// canonicalized `trust.signers` and `trust.fresh`, using explicit
/// length-prefixed framing so field boundaries are unambiguous.
///
/// Signer repos and workflow paths are ASCII-lowercased to match
/// `attest::asked_by`'s case-insensitive matching. `trust.producers` is
/// excluded because service producer statements are never cached as misses.
pub(crate) fn trust_fingerprint(trust: &Trust) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(TRUST_DOMAIN);

    let mut signers: Vec<String> = trust
        .signers
        .iter()
        .map(|s| format!("{}/{}", s.repo.canonical(), s.workflow.to_ascii_lowercase()))
        .collect();
    signers.sort();
    signers.dedup();

    hasher.update(&(signers.len() as u64).to_le_bytes());
    for signer in &signers {
        hasher.update(&(signer.len() as u64).to_le_bytes());
        hasher.update(signer.as_bytes());
    }

    match &trust.fresh {
        None => {
            hasher.update(&[0u8]);
        }
        Some(fresh) => {
            hasher.update(&[1u8]);
            hasher.update(&(fresh.len() as u64).to_le_bytes());
            hasher.update(fresh.as_bytes());
        }
    }

    hasher.finalize().to_hex().to_string()
}

impl Cache {
    /// Whether `(repo, check_run_id, tree, trust_hash)` has an unexpired
    /// cached attestation miss. A cache failure is only a miss.
    pub fn has_attest_miss(
        &self,
        repo: &Repo,
        check_run_id: u64,
        tree: &str,
        trust_hash: &str,
    ) -> bool {
        self.has_attest_miss_at(repo, check_run_id, tree, trust_hash, now_ms())
    }

    pub(crate) fn has_attest_miss_at(
        &self,
        repo: &Repo,
        check_run_id: u64,
        tree: &str,
        trust_hash: &str,
        now: i64,
    ) -> bool {
        let Ok(run_id) = i64::try_from(check_run_id) else {
            return false;
        };
        if !is_commit(tree) || trust_hash.is_empty() {
            return false;
        }
        let repo = repo.canonical();
        let since = now.saturating_sub(self.limits().ttl_ms());
        self.run(|conn| {
            conn.prepare_cached(
                "SELECT 1 FROM attest_misses
                 WHERE repo = ?1 AND check_run_id = ?2 AND tree = ?3 AND trust_hash = ?4
                   AND checked_at >= ?5",
            )?
            .query_row(
                rusqlite::params![&repo, run_id, tree, trust_hash, since],
                |_| Ok(()),
            )
            .optional()
        })
        .ok()
        .flatten()
        .is_some()
    }

    /// Records that `(repo, check_run_id, tree, trust_hash)` cleanly failed CI
    /// attestation verification at `now`. Only whole 40-hex trees and non-empty
    /// trust hashes are kept; failing to keep one only means re-checking next
    /// time.
    pub fn keep_attest_miss(
        &self,
        repo: &Repo,
        check_run_id: u64,
        tree: &str,
        trust_hash: &str,
        now: i64,
    ) -> bool {
        let Ok(run_id) = i64::try_from(check_run_id) else {
            return false;
        };
        if !is_commit(tree) || trust_hash.is_empty() {
            return false;
        }
        let repo = repo.canonical();
        self.run(|conn| {
            conn.prepare_cached(
                "INSERT INTO attest_misses (repo, check_run_id, tree, trust_hash, checked_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (repo, check_run_id, tree, trust_hash) DO UPDATE SET
                    checked_at = excluded.checked_at",
            )?
            .execute(rusqlite::params![&repo, run_id, tree, trust_hash, now])
        })
        .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attest::{Signer, service};

    fn signer(spec: &str) -> Signer {
        spec.parse().unwrap()
    }

    fn trust(signers: Vec<Signer>, fresh: Option<&str>) -> Trust {
        Trust {
            signers,
            fresh: fresh.map(str::to_owned),
            producers: service::Producers::default(),
        }
    }

    #[test]
    fn trust_fingerprint_is_order_case_and_duplicate_invariant() {
        let a = signer("FieldmouseWorks/Conary/.github/workflows/Gate.yml");
        let b = signer("fieldmouseworks/burrow/.github/workflows/ci.yml");

        let h1 = trust_fingerprint(&trust(vec![a.clone(), b.clone()], Some("fresh-")));
        let h2 = trust_fingerprint(&trust(
            vec![
                b,
                signer("fieldmouseworks/conary/.github/workflows/gate.yml"),
                a,
            ],
            Some("fresh-"),
        ));
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);
    }

    #[test]
    fn trust_fingerprint_distinguishes_signers_fresh_and_boundaries() {
        let a = signer("o/r/.github/workflows/a.yml");
        let b = signer("o/r/.github/workflows/b.yml");

        let h_none = trust_fingerprint(&trust(vec![a.clone()], None));
        let h_empty = trust_fingerprint(&trust(vec![a.clone()], Some("")));
        let h_fresh = trust_fingerprint(&trust(vec![a.clone()], Some("fresh-")));
        let h_other_fresh = trust_fingerprint(&trust(vec![a.clone()], Some("other-")));
        let h_two = trust_fingerprint(&trust(vec![a.clone(), b], None));
        let h_joined = trust_fingerprint(&trust(
            vec![signer("o/r/.github/workflows/a.ymlb.yml")],
            None,
        ));

        for (left, right) in [
            (&h_none, &h_empty),
            (&h_none, &h_fresh),
            (&h_fresh, &h_other_fresh),
            (&h_none, &h_two),
            (&h_two, &h_joined),
        ] {
            assert_ne!(left, right);
        }
    }

    #[test]
    fn miss_round_trip_case_insensitive_repo_and_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let upper: Repo = "FieldmouseWorks/Conary".parse().unwrap();
        let lower: Repo = "fieldmouseworks/conary".parse().unwrap();
        let tree = "a".repeat(40);
        let hash = "b".repeat(64);
        let now = now_ms();
        let day = 24 * 3600 * 1000;

        assert!(!cache.has_attest_miss_at(&upper, 42, &tree, &hash, now));
        assert!(cache.keep_attest_miss(&upper, 42, &tree, &hash, now));
        assert!(cache.has_attest_miss_at(&lower, 42, &tree, &hash, now + 13 * day));
        assert!(!cache.has_attest_miss_at(&lower, 42, &tree, &hash, now + 15 * day));

        // Different run, tree, or trust hash are misses.
        assert!(!cache.has_attest_miss_at(&lower, 43, &tree, &hash, now));
        assert!(!cache.has_attest_miss_at(&lower, 42, &"c".repeat(40), &hash, now));
        assert!(!cache.has_attest_miss_at(&lower, 42, &tree, &"d".repeat(64), now));

        // Rejects non-commit trees and empty trust hashes.
        assert!(!cache.keep_attest_miss(&upper, 42, "not-a-sha", &hash, now));
        assert!(!cache.keep_attest_miss(&upper, 42, &tree, "", now));

        // Prune removes expired entries after TTL.
        assert_eq!(cache.prune_at(now + 13 * day).unwrap().expired, 0);
        assert_eq!(cache.prune_at(now + 15 * day).unwrap().expired, 1);
        assert_eq!(cache.stats().unwrap().attest_misses, 0);
    }
}
