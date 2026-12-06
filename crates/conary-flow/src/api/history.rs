//! The complete comparison's commits, not the PR endpoint's 250-commit list.
use super::Commit;

#[derive(Debug, Clone)]
pub struct History {
    pub commits: Vec<Commit>,
    /// GitHub may stop short of its own count. This is a permanent cut of
    /// the fixed commit range, distinct from a failed or inconsistent read.
    pub complete: bool,
}
