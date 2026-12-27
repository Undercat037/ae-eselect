//! `eselect profile` — list / set / show
//!
//! Tree root: `/var/db/portage/profiles` only.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::out;
use crate::paths::{self, MAKE_PROFILE, PROFILE_ROOT};
use crate::util::fs::{ensure_dir, relative_from};
use crate::util::root::{confirm, require_root};

/// Leaf profiles: (root, relative path from that root).
///
/// Same semantics as `emerge --list-profiles`: every dir with profile
/// files is listed - even when specialized subdirs hang below it (e.g.
/// `desktop/` with `desktop/wm/...` below). `layers/` holds shared
/// DE/GPU components, not selectable configurations: excluded at any
/// depth (still usable as a parent, and by explicit path).
pub fn list_profiles() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let root = PROFILE_ROOT;
    let root_p = Path::new(root);
    if !root_p.is_dir() {
        return out;
    }
    let mut q = VecDeque::from([root_p.to_path_buf()]);
    while let Some(dir) = q.pop_front() {
        let kids: Vec<PathBuf> = subdirs(&dir)
            .into_iter()
            .filter(|k| {
                // `layers/` is not selectable, at any depth.
                !k.file_name().map(|n| n == "layers").unwrap_or(false)
            })
            .collect();
        if has_profile_files(&dir) {
            if let Ok(rel) = dir.strip_prefix(root_p) {
                let s = rel.display().to_string();
                if !s.is_empty() {
                    out.push((root.to_string(), s));
                }
            }
        }
        q.extend(kids);
    }
    out.sort();
    out.dedup();
    out
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|s| !s.starts_with('.') && s != "files")
                .unwrap_or(false)
        })
        .collect();
    v.sort();
    v
}

fn has_profile_files(dir: &Path) -> bool {
    [
        "packages",
        "package.profile",
        "package.mask",
        "make.defaults",
        "parent",
    ]
    .iter()
    .any(|f| dir.join(f).is_file())
}

pub fn list_numbered() -> Vec<(usize, String, String, bool)> {
    let current =
        paths::make_profile_target().and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)));
    let mut out = Vec::new();
    for (i, (root, rel)) in list_profiles().into_iter().enumerate() {
        let full = PathBuf::from(&root).join(&rel);
        let full_c = std::fs::canonicalize(&full).unwrap_or_else(|_| full.clone());
        let is_cur = current.as_ref().map(|c| c == &full_c).unwrap_or(false);
        out.push((i + 1, root, rel, is_cur));
    }
    out
}

pub fn cmd_list() {
    let rows = list_numbered();
    out::write_list_start("Available profile symlink targets:");
    if rows.is_empty() {
        out::write_none_found("(none found)");
        return;
    }
    for (n, _root, rel, cur) in &rows {
        if *cur {
            out::write_numbered_list_entry(*n, &out::highlight_marker(rel));
        } else {
            out::write_numbered_list_entry(*n, rel);
        }
    }
}

pub fn cmd_show() {
    out::write_list_start(&format!("Current {} symlink:", MAKE_PROFILE));
    match paths::make_profile_target() {
        Some(p) => match p.strip_prefix(PROFILE_ROOT) {
            Ok(rel) => println!("  {}", rel.display()),
            Err(_) => println!("  {}", p.display()),
        },
        None => println!("  (unset)"),
    }
}

pub fn cmd_set(spec: &str) -> Result<()> {
    let target = resolve_spec(spec)?;
    if !target.is_dir() {
        bail!("not a profile directory: {}", target.display());
    }
    if !is_listed_leaf(&target) {
        bail!(
            "not a leaf profile of the tree: {} (try `eselect profile list`)",
            target.display()
        );
    }

    // The init-aware switch lives in aura-emerge (`emerge --set-profile`):
    // when the target profile runs another INIT=, the old init stack has
    // to be removed before the new one is installed and services/sockets
    // have to migrate. Delegate instead of just swapping the symlink.
    let current_leaf = paths::make_profile_target()
        .and_then(|p| std::fs::canonicalize(&p).ok());
    let cur = current_leaf.as_deref().and_then(profile_init);
    let new = profile_init(&target);
    if let (Some(cur), Some(new)) = (cur, new)
        && !cur.eq_ignore_ascii_case(&new)
    {
        out::write_warning_msg(&format!(
            "init change {} -> {}: delegating to emerge --set-profile (service migration)",
            cur, new
        ));
        let st = std::process::Command::new("emerge")
            .arg("--set-profile")
            .arg(spec)
            .status()
            .map_err(|e| anyhow::anyhow!("cannot run emerge --set-profile: {e}"))?;
        std::process::exit(st.code().unwrap_or(1));
    }

    require_root("eselect profile set")?;

    let link_path = Path::new(MAKE_PROFILE);
    let parent = link_path.parent().unwrap_or(Path::new(paths::PORTAGE_DIR));
    ensure_dir(parent)?;
    let link_val = relative_from(parent, &target).unwrap_or_else(|| target.clone());

    // A real dir/file here is user data: back it up, never delete it.
    if let Ok(md) = link_path.symlink_metadata() {
        if !md.file_type().is_symlink() {
            let bak = format!("{}.bak", MAKE_PROFILE);
            if Path::new(&bak).symlink_metadata().is_ok() {
                bail!(
                    "{} is not a symlink and {} already exists",
                    MAKE_PROFILE,
                    bak
                );
            }
            if !confirm(&format!(
                "{} is not a symlink. Move it to {}?",
                MAKE_PROFILE, bak
            )) {
                bail!("aborted");
            }
            std::fs::rename(link_path, &bak)
                .with_context(|| format!("cannot move {} -> {}", MAKE_PROFILE, bak))?;
            out::write_warning_msg(&format!("moved {} -> {}", MAKE_PROFILE, bak));
        }
    }

    // Atomic swap: build the new link next to the old one, then rename.
    let tmp = parent.join(".make.profile.new");
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(&link_val, &tmp)
        .with_context(|| format!("cannot create {} -> {}", tmp.display(), link_val.display()))?;
    std::fs::rename(&tmp, link_path)
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
        .with_context(|| format!("cannot replace {}", MAKE_PROFILE))?;

    Ok(())
}

fn is_listed_leaf(target: &Path) -> bool {
    let t = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    list_profiles().into_iter().any(|(root, rel)| {
        let full = PathBuf::from(root).join(rel);
        std::fs::canonicalize(&full).unwrap_or(full) == t
    })
}

fn resolve_spec(spec: &str) -> Result<PathBuf> {
    let spec = spec.trim();
    if let Ok(n) = spec.parse::<usize>() {
        return list_numbered()
            .into_iter()
            .find(|(i, _, _, _)| *i == n)
            .map(|(_, root, rel, _)| PathBuf::from(root).join(rel))
            .ok_or_else(|| anyhow::anyhow!("Target \"{}\" doesn't appear to be valid!", n));
    }
    let p = PathBuf::from(spec);
    if p.is_dir() {
        return Ok(std::fs::canonicalize(&p).unwrap_or(p));
    }
    let cand = Path::new(PROFILE_ROOT).join(spec);
    if cand.is_dir() {
        return Ok(std::fs::canonicalize(&cand).unwrap_or(cand));
    }
    bail!("Target \"{}\" doesn't appear to be valid!", spec)
}

/// `INIT=` of a profile chain (later profiles override parents).
/// `None` when the profile carries no INIT at all.
fn profile_init(leaf: &Path) -> Option<String> {
    let chain = expand_parents(leaf).ok()?;
    let mut init = None;
    for dir in chain {
        let Ok(text) = std::fs::read_to_string(dir.join("make.defaults")) else {
            continue;
        };
        for line in text.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = t.split_once('=')
                && k.trim() == "INIT"
            {
                init = Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    init
}

#[allow(dead_code)]
pub fn expand_parents(leaf: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    expand_rec(leaf, &mut out, &mut seen, 0)?;
    Ok(out)
}

fn expand_rec(
    dir: &Path,
    out: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    depth: usize,
) -> Result<()> {
    if depth > 64 {
        bail!("profile parent depth > 64");
    }
    let key = dir.to_string_lossy().to_string();
    if !seen.insert(key) {
        bail!("cycle involving {}", dir.display());
    }
    let parent_file = dir.join("parent");
    if parent_file.is_file() {
        let text = std::fs::read_to_string(&parent_file)
            .with_context(|| parent_file.display().to_string())?;
        for line in text.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let p = if let Some((_repo, path)) = t.split_once(':') {
                Path::new(PROFILE_ROOT).join(path)
            } else {
                dir.join(t)
            };
            let p = std::fs::canonicalize(&p).unwrap_or(p);
            expand_rec(&p, out, seen, depth + 1)?;
        }
    }
    if !out.iter().any(|d| d == dir) {
        out.push(dir.to_path_buf());
    }
    Ok(())
}
