//! The keys of the ledger's lookup maps, a change by its PR and by the
//! trunk commit its landing made. Each entry owns its key, kept with the
//! spelling it was recorded under ([`super::snapshot`] writes it back), but
//! a lookup borrows its parts: asking copies no repository or commit.
//!
//! A map's key borrows as a trait object of its parts, which hashes and
//! compares exactly as the owned key does, so `HashMap::get` takes one
//! made of references.

use std::borrow::Borrow;
use std::hash::{Hash, Hasher};

use crate::id::CommitId;
use crate::op::Repo;

/// A change's PR, owned or borrowed.
pub(super) trait PrKey {
    fn parts(&self) -> (&Repo, u64);
}

impl PrKey for (Repo, u64) {
    fn parts(&self) -> (&Repo, u64) {
        (&self.0, self.1)
    }
}

impl PrKey for (&Repo, u64) {
    fn parts(&self) -> (&Repo, u64) {
        (self.0, self.1)
    }
}

impl<'a> Borrow<dyn PrKey + 'a> for (Repo, u64) {
    fn borrow(&self) -> &(dyn PrKey + 'a) {
        self
    }
}

/// As `(Repo, u64)` hashes: a tuple of references hashes as what they
/// refer to.
impl Hash for dyn PrKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}

impl PartialEq for dyn PrKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

impl Eq for dyn PrKey + '_ {}

/// The trunk commit a landing made in a repository, owned or borrowed.
pub(super) trait TrunkKey {
    fn parts(&self) -> (&Repo, &CommitId);
}

impl TrunkKey for (Repo, CommitId) {
    fn parts(&self) -> (&Repo, &CommitId) {
        (&self.0, &self.1)
    }
}

impl TrunkKey for (&Repo, &CommitId) {
    fn parts(&self) -> (&Repo, &CommitId) {
        (self.0, self.1)
    }
}

impl<'a> Borrow<dyn TrunkKey + 'a> for (Repo, CommitId) {
    fn borrow(&self) -> &(dyn TrunkKey + 'a) {
        self
    }
}

/// As `(Repo, CommitId)` hashes.
impl Hash for dyn TrunkKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}

impl PartialEq for dyn TrunkKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

impl Eq for dyn TrunkKey + '_ {}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::hash::{BuildHasher, RandomState};

    use super::*;

    fn repo(text: &str) -> Repo {
        text.parse().unwrap()
    }

    fn commit(c: char) -> CommitId {
        c.to_string().repeat(40).parse().unwrap()
    }

    #[test]
    fn a_borrowed_key_hashes_and_compares_as_the_owned_one() {
        let hasher = RandomState::new();
        for (owned, asked) in [("o/r", "o/r"), ("Owner/Repo", "owner/REPO")] {
            let (owned, asked) = (repo(owned), repo(asked));
            let by_pr = (owned.clone(), 7);
            let borrowed: &dyn PrKey = &(&asked, 7);
            assert_eq!(hasher.hash_one(&by_pr), hasher.hash_one(borrowed));
            assert!(<(Repo, u64) as Borrow<dyn PrKey>>::borrow(&by_pr) == borrowed);
            let trunk = (owned.clone(), commit('a'));
            let c = commit('a');
            let borrowed: &dyn TrunkKey = &(&asked, &c);
            assert_eq!(hasher.hash_one(&trunk), hasher.hash_one(borrowed));
            assert!(<(Repo, CommitId) as Borrow<dyn TrunkKey>>::borrow(&trunk) == borrowed);
        }
    }

    #[test]
    fn a_map_answers_a_borrowed_key_for_any_spelling_and_no_other_key() {
        let mut by_pr: HashMap<(Repo, u64), u8> = HashMap::new();
        by_pr.insert((repo("Owner/Repo"), 1), 1);
        by_pr.insert((repo("owner/other"), 1), 2);
        let asked = repo("OWNER/repo");
        assert_eq!(by_pr.get::<dyn PrKey>(&(&asked, 1)), Some(&1));
        assert_eq!(by_pr.get::<dyn PrKey>(&(&asked, 2)), None);
        let mut by_trunk: HashMap<(Repo, CommitId), u8> = HashMap::new();
        by_trunk.insert((repo("o/r"), commit('a')), 3);
        let (a, b) = (commit('a'), commit('b'));
        assert_eq!(by_trunk.get::<dyn TrunkKey>(&(&repo("O/R"), &a)), Some(&3));
        assert_eq!(by_trunk.get::<dyn TrunkKey>(&(&repo("O/R"), &b)), None);
    }
}
