//! The line between the flow and GitHub's HTTP (FieldmouseWorks/Conary#620):
//! the landing flow, the merge train, undo and attestation are conary-flow,
//! a workspace crate of their own that reaches GitHub only through traits,
//! so it links no HTTP client. conary-github is the REST client that
//! implements them, over conary-flow.
//!
//! Read from the workspace's `Cargo.lock`: every dependency of every kind,
//! on every target and under every feature, wider than what a build of
//! conary-flow links, so nothing `cargo tree -p conary-flow` would show
//! slips by. An HTTP crate wanted only by conary-flow's tests fails it too:
//! a test that needs HTTP is conary-github's.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Crates that speak HTTP, or the TLS under it: none belongs to conary-flow.
const HTTP: &[&str] = &[
    "attohttpc",
    "curl",
    "curl-sys",
    "h2",
    "h3",
    "http",
    "http-body",
    "http-body-util",
    "httparse",
    "hyper",
    "hyper-rustls",
    "hyper-tls",
    "hyper-util",
    "isahc",
    "minreq",
    "native-tls",
    "openssl",
    "openssl-sys",
    "reqwest",
    "rustls",
    "rustls-native-certs",
    "rustls-platform-verifier",
    "rustls-webpki",
    "surf",
    "ureq",
    "ureq-proto",
    "webpki-roots",
];

#[derive(Deserialize)]
struct Lock {
    package: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    /// None for a crate of this workspace: a path, not a registry or git.
    source: Option<String>,
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Deserialize)]
struct Manifest {
    workspace: Option<Workspace>,
    package: Option<Named>,
}

#[derive(Deserialize)]
struct Workspace {
    members: Vec<String>,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> T {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{} doesn't read: {e}", path.display()));
    toml::from_str(&text).unwrap_or_else(|e| panic!("{} doesn't parse: {e}", path.display()))
}

/// The lock's packages, by name and then version.
fn packages() -> BTreeMap<String, BTreeMap<String, Package>> {
    let mut packages: BTreeMap<String, BTreeMap<String, Package>> = BTreeMap::new();
    for package in read::<Lock>(&root().join("Cargo.lock")).package {
        packages
            .entry(package.name.clone())
            .or_default()
            .insert(package.version.clone(), package);
    }
    packages
}

/// The one package a lock dependency names: by its name alone when only
/// one version is locked, else by `name version`.
fn named<'a>(
    packages: &'a BTreeMap<String, BTreeMap<String, Package>>,
    dependency: &str,
) -> &'a Package {
    let mut words = dependency.split(' ');
    let name = words.next().expect("a dependency names a crate");
    let versions = &packages[name];
    match words.next() {
        Some(version) => &versions[version],
        None => {
            assert_eq!(versions.len(), 1, "{dependency} names one version");
            versions.values().next().unwrap()
        }
    }
}

/// Every crate `name` depends on, however far down: its name with each
/// version's.
fn under(packages: &BTreeMap<String, BTreeMap<String, Package>>, name: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut next = vec![named(packages, name)];
    while let Some(package) = next.pop() {
        if seen.insert((package.name.as_str(), package.version.as_str())) {
            next.extend(package.dependencies.iter().map(|d| named(packages, d)));
        }
    }
    seen.into_iter().map(|(name, _)| name.to_owned()).collect()
}

#[test]
fn conary_flow_is_a_workspace_crate_of_its_own() {
    let manifest = root().join("crates/conary-flow/Cargo.toml");
    assert!(
        manifest.is_file(),
        "the flow is a crate of its own at crates/conary-flow"
    );
    let name = read::<Manifest>(&manifest).package.map(|p| p.name);
    assert_eq!(name.as_deref(), Some("conary-flow"));
    let members = read::<Manifest>(&root().join("Cargo.toml"))
        .workspace
        .expect("the root manifest is the workspace's")
        .members;
    assert!(
        members
            .iter()
            .any(|m| m == "crates/conary-flow" || m == "crates/*"),
        "crates/conary-flow is a workspace member: {members:?}"
    );
    let packages = packages();
    let flow = named_once(&packages, "conary-flow");
    assert_eq!(
        flow.source, None,
        "conary-flow is built from this workspace"
    );
    let github = named_once(&packages, "conary-github");
    assert!(
        github.dependencies.iter().any(|d| d == "conary-flow"),
        "conary-github is the REST client over conary-flow: {:?}",
        github.dependencies
    );
}

#[test]
fn conary_flow_links_no_http_client() {
    let packages = packages();
    assert!(
        packages.contains_key("conary-flow"),
        "conary-flow is locked in this workspace"
    );
    let http = |name: &str| -> Vec<String> {
        under(&packages, name)
            .into_iter()
            .filter(|c| HTTP.contains(&c.as_str()))
            .collect()
    };
    let flow = http("conary-flow");
    assert!(flow.is_empty(), "conary-flow reaches HTTP through {flow:?}");
    // The same walk finds the client conary-github is: it sees HTTP where
    // there is some.
    assert!(
        http("conary-github").iter().any(|c| c == "ureq"),
        "conary-github's REST client is ureq"
    );
}

/// The workspace's one locked `name`.
fn named_once<'a>(
    packages: &'a BTreeMap<String, BTreeMap<String, Package>>,
    name: &str,
) -> &'a Package {
    let versions = packages
        .get(name)
        .unwrap_or_else(|| panic!("{name} is locked in this workspace"));
    assert_eq!(versions.len(), 1, "{name} is locked once");
    versions.values().next().unwrap()
}
