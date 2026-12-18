//! Owner repository discovery for `cn sync --owner`: lists every non-archived,
//! non-fork repository owned by a GitHub user or organization.
//!
//! Works with both GitHub App installation tokens (via
//! `GET /installation/repositories`, which returns every repository the
//! installation covers, private ones included) and personal access tokens (via
//! `GET /orgs/{owner}/repos`, `GET /user/repos`, or `GET /users/{owner}/repos`).

use std::collections::BTreeSet;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;

use conary_core::op::Repo;

use super::{Api, ApiCause, ApiError, PER_PAGE, Page, paged, parse, read, unreachable};

#[derive(Debug, Deserialize)]
struct RepoOwner {
    login: String,
}

#[derive(Debug, Deserialize)]
struct RepoItem {
    full_name: String,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    fork: bool,
    owner: RepoOwner,
}

#[derive(Debug, Deserialize)]
struct InstallationRepos {
    repositories: Vec<RepoItem>,
}

#[derive(Debug, Deserialize)]
struct AuthenticatedUser {
    login: String,
}

/// Validates a GitHub account login before putting it into a request URL or
/// passing it to a token command.
fn valid_owner(owner: &str) -> bool {
    (1..=39).contains(&owner.len())
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && !owner.contains("--")
}

impl Api {
    /// Non-archived, non-fork repositories owned by `owner`, sorted
    /// case-insensitively by `owner/name`.
    pub fn owner_repos(&self, owner: &str) -> Result<Vec<Repo>, ApiError> {
        let owner = owner.trim();
        if !valid_owner(owner) {
            return Err(ApiError::new(format!("invalid GitHub owner {owner:?}")));
        }

        // GitHub App installation tokens list every repo the installation
        // covers (public and private, org and user) through one endpoint.
        let items = match self.installation_repos(owner) {
            Ok(Some(items)) => items,
            Ok(None) => self.pat_owner_repos(owner)?,
            Err(e) => return Err(e),
        };

        let mut seen = BTreeSet::new();
        let mut repos = Vec::new();
        for item in items {
            if item.archived || item.fork || !item.owner.login.eq_ignore_ascii_case(owner) {
                continue;
            }
            let repo: Repo = item.full_name.parse().map_err(|e| {
                ApiError::new(format!(
                    "GitHub returned invalid repo {:?}: {e}",
                    item.full_name
                ))
            })?;
            let key = repo.to_string().to_ascii_lowercase();
            if seen.insert(key) {
                repos.push(repo);
            }
        }
        repos.sort_by_key(|r| r.to_string().to_ascii_lowercase());
        Ok(repos)
    }

    /// Reads `GET /installation/repositories` using `owner`'s token. Returns
    /// `Ok(None)` when the endpoint rejects the token as not an installation
    /// token (plain 403/404, never a rate limit).
    fn installation_repos(&self, owner: &str) -> Result<Option<Vec<RepoItem>>, ApiError> {
        let path = "/installation/repositories";
        match self.owner_get_within::<InstallationRepos>(
            owner,
            &format!("{path}?per_page={PER_PAGE}&page=1"),
            self.call_for,
        ) {
            Ok(None) => Ok(None),
            Err(e) if !e.unavailable && matches!(e.cause(), Some(ApiCause::HttpStatus(403))) => {
                Ok(None)
            }
            Err(e) => Err(e),
            Ok(Some(first)) => {
                let mut all = first.repositories;
                if all.len() < PER_PAGE {
                    return Ok(Some(all));
                }
                let rest = paged(path, self.read_for, |page, left| {
                    let page = page + 1;
                    let got: InstallationRepos = self
                        .owner_get_within(
                            owner,
                            &format!("{path}?per_page={PER_PAGE}&page={page}"),
                            left,
                        )?
                        .ok_or_else(|| {
                            ApiError::new(format!("{}{path}: not found", self.base))
                                .with_cause(ApiCause::HttpStatus(404))
                        })?;
                    let more = got.repositories.len() == PER_PAGE;
                    Ok(Page {
                        items: got.repositories,
                        more,
                    })
                })?;
                all.extend(rest);
                Ok(Some(all))
            }
        }
    }

    /// Lists `owner`'s repositories with a non-installation token (e.g. PAT).
    fn pat_owner_repos(&self, owner: &str) -> Result<Vec<RepoItem>, ApiError> {
        // Organizations first: returns public and private org repos the token
        // can read. Returns 404 when `owner` is a personal user account.
        if let Some(items) =
            self.owner_pages(owner, &format!("/orgs/{owner}/repos?type=sources"))?
        {
            return Ok(items);
        }

        // If the token belongs to `owner`, `/user/repos?affiliation=owner`
        // includes private repositories; otherwise fall back to public repos.
        let is_self =
            match self.owner_get_within::<AuthenticatedUser>(owner, "/user", self.call_for) {
                Ok(Some(me)) => me.login.eq_ignore_ascii_case(owner),
                Ok(None) => false,
                Err(e)
                    if !e.unavailable && matches!(e.cause(), Some(ApiCause::HttpStatus(403))) =>
                {
                    false
                }
                Err(e) => return Err(e),
            };
        if is_self && let Some(items) = self.owner_pages(owner, "/user/repos?affiliation=owner")? {
            return Ok(items);
        }

        self.owner_pages(owner, &format!("/users/{owner}/repos?type=owner"))?
            .ok_or_else(|| {
                ApiError::new(format!("{}/users/{owner}/repos: not found", self.base))
                    .with_cause(ApiCause::HttpStatus(404))
            })
    }

    /// Pages an owner-level list endpoint. Returns `Ok(None)` if page 1 is 404.
    fn owner_pages(&self, owner: &str, path: &str) -> Result<Option<Vec<RepoItem>>, ApiError> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let Some(first) = self.owner_get_within::<Vec<RepoItem>>(
            owner,
            &format!("{path}{sep}per_page={PER_PAGE}&page=1"),
            self.call_for,
        )?
        else {
            return Ok(None);
        };
        if first.len() < PER_PAGE {
            return Ok(Some(first));
        }
        let mut all = first;
        let rest = paged(path, self.read_for, |page, left| {
            let page = page + 1;
            let items: Vec<RepoItem> = self
                .owner_get_within(
                    owner,
                    &format!("{path}{sep}per_page={PER_PAGE}&page={page}"),
                    left,
                )?
                .ok_or_else(|| {
                    ApiError::new(format!("{}{path}: not found", self.base))
                        .with_cause(ApiCause::HttpStatus(404))
                })?;
            let more = items.len() == PER_PAGE;
            Ok(Page { items, more })
        })?;
        all.extend(rest);
        Ok(Some(all))
    }

    /// One GET of an owner-level endpoint, authenticating with `self.token(owner)`.
    /// Returns `Ok(None)` on 404.
    fn owner_get_within<T: DeserializeOwned>(
        &self,
        owner: &str,
        path: &str,
        left: Duration,
    ) -> Result<Option<T>, ApiError> {
        let url = format!("{}{path}", self.base);
        let token = self.token(owner)?;
        let mut response = self
            .agent
            .get(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .config()
            .timeout_global(self.cut(left))
            .build()
            .call()
            .map_err(|e| unreachable(&url, e))?;
        match response.status().as_u16() {
            404 => Ok(None),
            200..=299 => {
                let bytes = read(&url, &mut response)?;
                parse(&url, &bytes).map(Some)
            }
            _ => Err(self.failed(&url, &mut response)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    use crate::Tokens;
    use crate::api::{Api, ApiCause};

    fn serve(
        answers: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for (status, headers, body) in answers {
                let (mut conn, _) = listener.accept().unwrap();
                let mut head = String::new();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    head.push_str(&line);
                }
                _ = tx.send(head);
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                _ = conn.write_all(resp.as_bytes());
            }
        });
        (base, rx)
    }

    #[test]
    fn installation_token_lists_and_filters_owner_repos() {
        let body = r#"{
            "repositories": [
                {"full_name": "Acme/zeta", "archived": false, "fork": false, "owner": {"login": "Acme"}},
                {"full_name": "Acme/old", "archived": true, "fork": false, "owner": {"login": "Acme"}},
                {"full_name": "Acme/forked", "archived": false, "fork": true, "owner": {"login": "Acme"}},
                {"full_name": "Other/nope", "archived": false, "fork": false, "owner": {"login": "Other"}},
                {"full_name": "Acme/alpha", "archived": false, "fork": false, "owner": {"login": "acme"}}
            ]
        }"#;
        let (base, reqs) = serve(vec![("200 OK", "", body)]);
        let api = Api::new(&base, Tokens::given("t"));
        let repos = api.owner_repos("Acme").unwrap();
        let names: Vec<String> = repos.into_iter().map(|r| r.to_string()).collect();
        assert_eq!(names, vec!["Acme/alpha", "Acme/zeta"]);
        assert!(
            reqs.recv()
                .unwrap()
                .starts_with("GET /installation/repositories?per_page=100&page=1 ")
        );
    }

    #[test]
    fn pat_falls_back_to_org_repos_when_installation_endpoint_returns_403() {
        let org_body = r#"[
            {"full_name": "Acme/app", "archived": false, "fork": false, "owner": {"login": "Acme"}},
            {"full_name": "Acme/forked", "archived": false, "fork": true, "owner": {"login": "Acme"}}
        ]"#;
        let (base, reqs) = serve(vec![
            (
                "403 Forbidden",
                "",
                r#"{"message":"Resource not accessible by personal access token"}"#,
            ),
            ("200 OK", "", org_body),
        ]);
        let api = Api::new(&base, Tokens::given("pat"));
        let repos = api.owner_repos("Acme").unwrap();
        let names: Vec<String> = repos.into_iter().map(|r| r.to_string()).collect();
        assert_eq!(names, vec!["Acme/app"]);
        assert!(
            reqs.recv()
                .unwrap()
                .starts_with("GET /installation/repositories")
        );
        assert!(
            reqs.recv()
                .unwrap()
                .starts_with("GET /orgs/Acme/repos?type=sources")
        );
    }

    #[test]
    fn pat_uses_user_repos_for_authenticated_user_and_users_repos_for_other() {
        let self_body = r#"[
            {"full_name": "alice/private", "archived": false, "fork": false, "owner": {"login": "alice"}},
            {"full_name": "other/ignore", "archived": false, "fork": false, "owner": {"login": "other"}}
        ]"#;
        let (base, reqs) = serve(vec![
            ("403 Forbidden", "", r#"{"message":"not an installation"}"#),
            ("404 Not Found", "", r#"{"message":"Not Found"}"#),
            ("200 OK", "", r#"{"login":"alice"}"#),
            ("200 OK", "", self_body),
        ]);
        let api = Api::new(&base, Tokens::given("pat"));
        let repos = api.owner_repos("Alice").unwrap();
        let names: Vec<String> = repos.into_iter().map(|r| r.to_string()).collect();
        assert_eq!(names, vec!["alice/private"]);
        let _ = reqs.recv().unwrap();
        let _ = reqs.recv().unwrap();
        assert!(reqs.recv().unwrap().starts_with("GET /user "));
        assert!(
            reqs.recv()
                .unwrap()
                .starts_with("GET /user/repos?affiliation=owner")
        );

        let other_body = r#"[
            {"full_name": "bob/pub", "archived": false, "fork": false, "owner": {"login": "bob"}}
        ]"#;
        let (base2, reqs2) = serve(vec![
            ("403 Forbidden", "", r#"{"message":"not an installation"}"#),
            ("404 Not Found", "", r#"{"message":"Not Found"}"#),
            ("200 OK", "", r#"{"login":"alice"}"#),
            ("200 OK", "", other_body),
        ]);
        let api2 = Api::new(&base2, Tokens::given("pat"));
        let repos2 = api2.owner_repos("bob").unwrap();
        let names2: Vec<String> = repos2.into_iter().map(|r| r.to_string()).collect();
        assert_eq!(names2, vec!["bob/pub"]);
        let _ = reqs2.recv().unwrap();
        let _ = reqs2.recv().unwrap();
        let _ = reqs2.recv().unwrap();
        assert!(
            reqs2
                .recv()
                .unwrap()
                .starts_with("GET /users/bob/repos?type=owner")
        );
    }

    #[test]
    fn rate_limit_403_does_not_fall_through_and_reports_unavailable() {
        let (base, _reqs) = serve(vec![(
            "403 Forbidden",
            "X-RateLimit-Remaining: 0\r\n",
            r#"{"message":"API rate limit exceeded"}"#,
        )]);
        let api = Api::new(&base, Tokens::given("t"));
        let err = api.owner_repos("Acme").unwrap_err();
        assert!(err.unavailable, "{err}");
        assert_eq!(err.cause(), Some(&ApiCause::PrimaryRateLimit(403)));
    }

    #[test]
    fn rejects_invalid_owner_names() {
        let api = Api::new("http://127.0.0.1:1", Tokens::given("t"));
        for bad in ["", "a/b", "../x", "-bad", "bad-", "a--b", "bad owner"] {
            let err = api.owner_repos(bad).unwrap_err();
            assert!(!err.unavailable, "{bad:?}: {err}");
        }
    }
}
