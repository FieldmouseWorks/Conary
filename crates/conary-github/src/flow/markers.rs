//! Sealed judge and dependency-sweep verdicts. A quoted marker, even posted
//! by the shared author account, is not the job's attested answer.
use super::{Basis, Judged, Judgment, Major, Revision, Settings};
use crate::api::{Comment, PullRequest};
use ring::hmac;
use std::fmt;
use subtle::ConstantTimeEq;

/// Deserialized only through [`SealKey::from_hex`], so a malformed key in the
/// flow config is refused when the config loads.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct SealKey(String);
impl fmt::Debug for SealKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SealKey([redacted])")
    }
}
impl schemars::JsonSchema for SealKey {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SealKey".into()
    }
    fn inline_schema() -> bool {
        true
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": "string", "pattern": "^[0-9a-f]{64}$"})
    }
}
impl TryFrom<String> for SealKey {
    type Error = &'static str;
    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::from_hex(&text)
    }
}
impl SealKey {
    pub fn from_hex(text: &str) -> Result<Self, &'static str> {
        if text.len() != 64
            || !text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("seal key must be 64 lowercase hexadecimal characters");
        }
        Ok(Self(text.into()))
    }
    /// The key a file holds, its surrounding whitespace ignored. Errors name
    /// the file, never what it holds.
    pub fn read(path: &std::path::Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("{} can't be read: {}", path.display(), e.kind()))?;
        Self::from_hex(text.trim()).map_err(|e| format!("{}: {e}", path.display()))
    }
    /// Same MAC format as burrow's seal.py. The key is the hexadecimal
    /// text, not its decoded bytes; only the first sixteen tag bytes travel.
    pub fn seal(
        &self,
        repo: &str,
        pr: u64,
        name: &str,
        verdict: &str,
        head: &str,
        on: &str,
    ) -> String {
        let k = hmac::Key::new(hmac::HMAC_SHA256, self.0.as_bytes());
        let text = format!("{repo}#{pr} {name} {verdict} {head} {on}");
        hmac::sign(&k, text.as_bytes()).as_ref()[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
    /// Issue a v2 decision. The trusted producer must allocate a strictly
    /// increasing generation per repo/PR/decision kind and persist it before
    /// publishing. Comment order, edits and copied tokens carry no authority.
    pub fn decision(
        &self,
        repo: &str,
        pr: u64,
        name: &str,
        verdict: &str,
        revision: &Revision,
        generation: u64,
    ) -> String {
        let issued = Issued {
            generation,
            revision: revision.clone(),
            verdict: verdict.into(),
            provenance: None,
            why: None,
            context: None,
        };
        self.issue(repo, pr, name, Version::V2, issued)
    }
    /// A producer's new judgment, as a v3 issuance: it retains actual
    /// execution, not requested policy, and seals the `why` and `context` it
    /// was judged under, which `judgment_receipt_by` binds too. Each
    /// argument is a sealed field.
    #[allow(clippy::too_many_arguments)]
    pub fn judgment_by(
        &self,
        repo: &str,
        pr: u64,
        verdict: Judgment,
        revision: &Revision,
        generation: u64,
        provenance: conary_core::plugin::Provenance,
        basis: Basis,
    ) -> Result<String, &'static str> {
        if !provenance.valid() {
            return Err("invalid judge provenance");
        }
        if !basis.valid() {
            return Err("a judgment needs a nonempty, unique why and its context digest");
        }
        Ok(self.issue(
            repo,
            pr,
            "autoland-judgment",
            Version::V3,
            Issued {
                generation,
                revision: revision.clone(),
                verdict: verdict.word().into(),
                provenance: Some(provenance),
                why: Some(
                    serde_json::to_value(&basis.why)
                        .and_then(serde_json::from_value)
                        .expect("triggers are words"),
                ),
                context: Some(basis.context),
            },
        ))
    }
    fn issue(&self, repo: &str, pr: u64, name: &str, version: Version, issued: Issued) -> String {
        let tag = self.issued_tag(repo, pr, name, version, &issued);
        let signed = Signed { issued, tag };
        format!(
            "<!-- {name}:{} {} -->",
            version.word(),
            serde_json::to_string(&signed).expect("serializable verdict")
        )
    }
    /// The version is inside the sealed text, so an issuance can't be read
    /// as another version than the one it was sealed as.
    fn issued_tag(
        &self,
        repo: &str,
        pr: u64,
        name: &str,
        version: Version,
        issued: &Issued,
    ) -> String {
        self.seal(
            &repo.to_lowercase(),
            pr,
            &format!("{name}:{}", version.word()),
            &issued.verdict,
            &issued.revision.head,
            &serde_json::to_string(issued).expect("serializable verdict"),
        )
    }
}

/// The issued format. v2 is a verdict on a revision, with a judgment's
/// provenance when it has one. v3, judgments only, adds what it was judged
/// on, and requires it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Version {
    V2,
    V3,
}
impl Version {
    fn word(self) -> &'static str {
        match self {
            Self::V2 => "v2",
            Self::V3 => "v3",
        }
    }
}

pub(super) struct Markers {
    pub judgment: Option<Judged>,
    pub judgment_generation: Option<u64>,
    pub major_generation: Option<u64>,
    pub judge_asked: bool,
    pub major: Option<Major>,
    /// Why a verdict mark the settings give a key for, by an account they
    /// trust for verdicts, didn't parse: it can't be authenticated, so it
    /// may be a newer generation than any that did ([`super::degraded`]).
    pub unparsed: Option<&'static str>,
    /// The newest judgment of another head under the base and description
    /// now, at its revision's latest generation, when it may carry to the
    /// head ([`super::carry::Carried::of`]): an older one never does.
    pub earlier: Option<super::carry::Carried>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Issued {
    generation: u64,
    revision: Revision,
    verdict: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provenance: Option<conary_core::plugin::Provenance>,
    /// v3 only. Words as sealed, not triggers: a word this Conary no
    /// longer knows (a retired trigger's) must still authenticate, so its
    /// issuance supersedes older ones as a tombstone ([`Issued::basis`])
    /// instead of being skipped unread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    why: Option<Vec<String>>,
    /// v3 only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<String>,
}
impl Issued {
    /// What a judgment says it was judged on: always for v3, never for v2.
    /// Err is an authenticated issuance that breaks its version's format.
    fn basis(&self, version: Version) -> Result<Option<Basis>, ()> {
        match (version, &self.why, &self.context) {
            (Version::V2, None, None) => Ok(None),
            (Version::V3, Some(why), Some(context)) if self.provenance.is_some() => {
                let basis = Basis {
                    why: why
                        .iter()
                        .map(|w| serde_json::from_value(serde_json::Value::String(w.clone())))
                        .collect::<Result<_, _>>()
                        .map_err(|_| ())?,
                    context: context.clone(),
                };
                if basis.valid() {
                    Ok(Some(basis))
                } else {
                    Err(())
                }
            }
            _ => Err(()),
        }
    }
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    issued: Issued,
    tag: String,
}

pub(super) fn read(
    repo: &str,
    pull: &PullRequest,
    comments: &[Comment],
    settings: &Settings,
) -> Markers {
    use std::collections::{BTreeMap, BTreeSet};
    let mut result = Markers {
        judgment: None,
        judgment_generation: None,
        major_generation: None,
        judge_asked: false,
        major: None,
        unparsed: None,
        earlier: None,
    };
    let current = Revision::from(pull);
    let pat =
        regex::Regex::new(r"(?m)^<!-- (autoland-judgment|major-verdict):(v2|v3) ([^\n]*) -->$")
            .expect("constant regex");
    // A judgment's words are its issued JSON, or None for an authenticated
    // issuance that breaks its version's format: a tombstone. By the
    // revision it judged: the PR's now, or an earlier one's it may carry.
    let mut judges = BTreeMap::<Revision, Words>::new();
    let mut majors = BTreeMap::<u64, BTreeSet<String>>::new();
    for c in comments
        .iter()
        .filter(|c| settings.verdict_authors.has(c.user.as_ref()))
    {
        let body = c.body.as_deref().unwrap_or("");
        for m in pat.captures_iter(body) {
            let name = &m[1];
            let version = if &m[2] == "v3" {
                Version::V3
            } else {
                Version::V2
            };
            let Some(key) = (match (name, version) {
                ("major-verdict", Version::V2) => settings.major_key.as_ref(),
                ("autoland-judgment", _) => settings.judge_key.as_ref(),
                _ => None,
            }) else {
                continue;
            };
            let Ok(signed) = serde_json::from_str::<Signed>(&m[3]) else {
                result.unparsed = Some("it isn't a signed issuance");
                continue;
            };
            let issued = &signed.issued;
            if issued.generation == 0
                || !verified(
                    key.issued_tag(repo, pull.number, name, version, issued),
                    &signed.tag,
                )
            {
                continue;
            }
            if name == "autoland-judgment"
                && issued.revision.head == current.head
                && issued.revision.base == current.base
            {
                result.judge_asked = true;
            }
            // An authenticated newer generation supersedes older words even
            // when its verdict or format is unsupported: decoding it then
            // fails closed.
            if name == "major-verdict" {
                if issued.revision != current {
                    continue;
                }
                majors
                    .entry(issued.generation)
                    .or_default()
                    .insert(issued.verdict.clone());
            } else {
                judges
                    .entry(issued.revision.clone())
                    .or_default()
                    .entry(issued.generation)
                    .or_default()
                    .insert(
                        issued
                            .basis(version)
                            .is_ok()
                            .then(|| serde_json::to_string(issued).expect("issued JSON")),
                    );
            }
        }
    }
    let own = judges.remove(&current).unwrap_or_default();
    result.judgment_generation = own.last_key_value().map(|(g, _)| *g);
    result.major_generation = majors.last_key_value().map(|(g, _)| *g);
    result.major = latest(majors).and_then(|v| match v.as_str() {
        "ok" => Some(Major::Cleared),
        "held" => Some(Major::Held),
        _ => None,
    });
    result.judgment = judged(own, current.clone());
    // Of the other heads' judgments under the base and description now, the
    // one at the newest generation; two revisions at it carry nothing.
    let earlier: Vec<_> = judges
        .into_iter()
        .filter(|(r, _)| super::carry::under(r, &current))
        .filter_map(|(r, words)| Some((*words.last_key_value()?.0, r, words)))
        .collect();
    let newest = earlier.iter().map(|(g, ..)| *g).max();
    let mut at_newest = earlier.into_iter().filter(|(g, ..)| Some(*g) == newest);
    result.earlier = match (at_newest.next(), at_newest.next()) {
        (Some((generation, revision, words)), None) => {
            judged(words, revision).and_then(|j| super::carry::Carried::of(j, generation, &current))
        }
        _ => None,
    };
    result
}

/// One revision's authenticated judgments, by generation: each one's
/// words, or None for a tombstone.
type Words = std::collections::BTreeMap<u64, std::collections::BTreeSet<Option<String>>>;

/// What `revision`'s judgments say at their latest generation, when that
/// is one judgment that decodes: conflicting words, a tombstone or a word
/// this Conary doesn't know say nothing.
fn judged(words: Words, revision: Revision) -> Option<Judged> {
    let issued = serde_json::from_str::<Issued>(&latest(words).flatten()?).ok()?;
    if issued.provenance.as_ref().is_some_and(|p| !p.valid()) {
        return None;
    }
    // Only a v3 issuance carries why, and every v3 one does.
    let version = if issued.why.is_some() {
        Version::V3
    } else {
        Version::V2
    };
    let basis = issued.basis(version).ok()?;
    let verdict = Judgment::from_word(&issued.verdict)?;
    Some(Judged {
        revision,
        verdict,
        provenance: issued.provenance,
        basis,
    })
}

/// The words at the latest generation. Duplicates are idempotent;
/// conflicting authenticated words at one generation fail closed, rather
/// than allowing comment order to choose.
fn latest<T: Ord>(
    map: std::collections::BTreeMap<u64, std::collections::BTreeSet<T>>,
) -> Option<T> {
    map.into_iter().next_back().and_then(|(_, words)| {
        (words.len() == 1).then(|| words.into_iter().next().expect("one verdict"))
    })
}

fn verified(expected: String, tag: &str) -> bool {
    bool::from(expected.as_bytes().ct_eq(tag.as_bytes()))
}
