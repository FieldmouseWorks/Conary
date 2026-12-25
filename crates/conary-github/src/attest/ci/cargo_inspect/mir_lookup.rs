//! Validated Cargo artifact-to-MIR path resolution.
//!
//! Binds each Cargo `compiler-artifact` JSON message to the exact `.mir` file
//! logged by `mir-wrap.sh`, rejecting unlogged siblings, symlinks, and
//! ambiguous multi-record matches.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::super::Result;
use super::model::TargetKey;
use super::parse::{MirLogKey, artifact_mir_file, artifact_src_rel};
use super::tree::hash_file_blake3;

pub(super) fn lookup_mir_path(
    mir_map: &BTreeMap<MirLogKey, Vec<PathBuf>>,
    msg: &serde_json::Value,
    key: &TargetKey,
    profile_test: bool,
    is_test_flag: bool,
    canonical_root: &Path,
) -> Result<Option<PathBuf>> {
    let crate_name = key.name.replace('-', "_");
    let Some(src_rel) = artifact_src_rel(msg, canonical_root) else {
        return Ok(None);
    };
    let is_bin_like = key.kind.iter().any(|k| k == "bin")
        || (key.kind.iter().any(|k| k == "example")
            && msg
                .pointer("/target/crate_types")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| arr.iter().any(|c| c.as_str() == Some("bin"))));
    let bin_name = if is_bin_like {
        key.name.clone()
    } else {
        String::new()
    };
    let crate_types = if profile_test {
        Vec::new()
    } else {
        let mut types: Vec<String> = msg
            .pointer("/target/crate_types")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        types.sort();
        types.dedup();
        types
    };
    let lookup = MirLogKey {
        manifest_rel: key.manifest_rel.clone(),
        bin_name,
        crate_name,
        is_test: is_test_flag,
        crate_types,
        src_rel,
    };
    let candidates = mir_map.get(&lookup);
    let artifacts: Vec<&Path> = msg
        .get("filenames")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(Path::new))
                .collect()
        })
        .unwrap_or_default();

    if let Some(sib) = artifact_mir_file(msg) {
        if !std::fs::symlink_metadata(&sib).is_ok_and(|m| m.file_type().is_file()) {
            return Err(format!(
                "MIR sibling `{}` for target `{}` is not a regular file",
                sib.display(),
                key.name
            )
            .into());
        }
        let canon_sib = std::fs::canonicalize(&sib)?;
        let Some(cands) = candidates.filter(|c| c.contains(&canon_sib)) else {
            return Err(format!(
                "MIR sibling `{}` for target `{}` was not recorded by the compiler wrapper",
                canon_sib.display(),
                key.name
            )
            .into());
        };
        let conflicting = cands.iter().any(|other| {
            *other != canon_sib
                && compiled_siblings_for_mir(other).iter().any(|compiled| {
                    artifacts.iter().any(|art| same_hardlink(art, compiled))
                        || (artifacts.iter().any(|art| same_file_hash(art, compiled))
                            && !narrow_mir_by_target_kind(std::slice::from_ref(other), key)
                                .is_empty())
                })
        });
        if conflicting {
            return Err(format!(
                "ambiguous MIR log lookup for target `{}` ({}): sibling `{}` conflicts with another compiled artifact record",
                key.name,
                key.manifest_rel,
                canon_sib.display()
            )
            .into());
        }
        return Ok(Some(canon_sib));
    }

    let Some(candidates) = candidates else {
        return Ok(None);
    };
    if artifacts.is_empty() {
        return Ok(None);
    }

    // Bind to the exact compiled Cargo artifact emitted beside each `.mir` file
    // (works across both Cargo <1.100 `deps/`/`examples/` and Cargo 1.100+
    // `build/<pkg>/<hash>/out/` layouts). Prefer exact hardlink `(dev, ino)`
    // match, falling back to identical BLAKE3 content match on copy-only FS.
    let mut hardlink_matches: Vec<PathBuf> = Vec::new();
    let mut hash_matches: Vec<PathBuf> = Vec::new();
    for mir in candidates {
        let compiled_list = compiled_siblings_for_mir(mir);
        if compiled_list.is_empty() {
            continue;
        }
        if compiled_list
            .iter()
            .any(|compiled| artifacts.iter().any(|art| same_hardlink(art, compiled)))
        {
            hardlink_matches.push(mir.clone());
        } else if compiled_list
            .iter()
            .any(|compiled| artifacts.iter().any(|art| same_file_hash(art, compiled)))
        {
            hash_matches.push(mir.clone());
        }
    }

    if hardlink_matches.len() > 1 {
        return Err(format!(
            "ambiguous MIR log lookup for target `{}` ({}): {} hardlinked records matched artifact",
            key.name,
            key.manifest_rel,
            hardlink_matches.len()
        )
        .into());
    }
    let mut matched = if !hardlink_matches.is_empty() {
        hardlink_matches
    } else {
        hash_matches
    };
    if matched.len() > 1 {
        let narrowed = narrow_mir_by_target_kind(&matched, key);
        if narrowed.len() == 1 {
            matched = narrowed;
        }
    }
    match matched.len() {
        0 => Ok(None),
        1 => Ok(matched.into_iter().next()),
        n => Err(format!(
            "ambiguous MIR log lookup for target `{}` ({}): {n} records matched artifact",
            key.name, key.manifest_rel
        )
        .into()),
    }
}

fn compiled_siblings_for_mir(mir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(parent) = mir.parent() else {
        return out;
    };
    let Some(stem) = mir.file_stem().and_then(|s| s.to_str()) else {
        return out;
    };
    let mut push_if_regular = |p: PathBuf| {
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) {
            out.push(p);
        }
    };
    push_if_regular(parent.join(stem));
    push_if_regular(parent.join(format!("{stem}.exe")));
    for ext in ["rlib", "rmeta", "so", "dylib", "a", "dll"] {
        push_if_regular(parent.join(format!("lib{stem}.{ext}")));
        push_if_regular(parent.join(format!("{stem}.{ext}")));
    }
    out
}

fn same_hardlink(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
            return ma.file_type().is_file()
                && mb.file_type().is_file()
                && ma.dev() == mb.dev()
                && ma.ino() == mb.ino();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
    }
    false
}

fn same_file_hash(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
        return false;
    };
    if !ma.file_type().is_file() || !mb.file_type().is_file() || ma.len() != mb.len() {
        return false;
    }
    hash_file_blake3(a)
        .zip(hash_file_blake3(b))
        .is_some_and(|(ha, hb)| ha == hb)
}

fn narrow_mir_by_target_kind(candidates: &[PathBuf], key: &TargetKey) -> Vec<PathBuf> {
    let is_example = key.kind.iter().any(|k| k == "example");
    let kind_prefix = if is_example { "example" } else { "bin" };
    let fp_name = format!("{kind_prefix}-{}", key.name);
    candidates
        .iter()
        .filter(|mir| {
            let Some(out_dir) = mir.parent() else {
                return false;
            };
            if let Some(unit_dir) = out_dir.parent() {
                let fp_dir = unit_dir.join("fingerprint");
                if std::fs::symlink_metadata(&fp_dir).is_ok_and(|m| m.file_type().is_dir()) {
                    return std::fs::symlink_metadata(fp_dir.join(&fp_name))
                        .is_ok_and(|m| m.file_type().is_file());
                }
            }
            let in_examples = out_dir.file_name().and_then(|n| n.to_str()) == Some("examples");
            in_examples == is_example
        })
        .cloned()
        .collect()
}
