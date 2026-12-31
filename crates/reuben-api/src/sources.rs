//! Where a source a document references resolves: beside the document first, then under each library
//! root. One rule for every host whose sources are paths, whatever stands behind them.

use std::path::{Component, Path, PathBuf};

/// The winning path for `source`, referenced from a document in the directory `base`, lexically
/// normalized. `exists` says whether a path names a file.
///
/// Sibling-first: a file beside the document wins. If there is none, `roots` are searched, the
/// first existing file winning:
///
/// 1. when `base` lies under a root at relative directory `d`, `<root>/d/` in each root, in order,
///    so a document copied from one root to another still finds the siblings it left behind;
/// 2. then each root itself, in order.
///
/// A miss everywhere is the sibling path, so an error names the path the author most likely meant.
///
/// Only a relative source that stays under its directory falls back to the roots. One that climbs
/// out (`../x.json`) or is absolute names a place relative to its document and nowhere else: under
/// a root it would name a file outside the root, chosen by whether something exists beside the
/// document.
///
/// Nothing is made absolute, so `base` and `roots` must be spelled alike: a relative `base` is
/// under no absolute root.
pub fn resolve(
    source: &str,
    base: &Path,
    roots: &[PathBuf],
    exists: &dyn Fn(&Path) -> bool,
) -> PathBuf {
    let sibling = normalize(&base.join(source));
    if roots.is_empty() || !stays_under(source) || exists(&sibling) {
        return sibling;
    }
    let base = normalize(base);
    let within = roots
        .iter()
        .find_map(|root| under(&base, root))
        .filter(|dir| !dir.as_os_str().is_empty());
    let in_dir = within
        .iter()
        .flat_map(|dir| roots.iter().map(move |root| root.join(dir)));
    in_dir
        .chain(roots.iter().cloned())
        .map(|dir| normalize(&dir.join(source)))
        .find(|candidate| exists(candidate))
        .unwrap_or(sibling)
}

/// `base` relative to `root`, when it lies under it. `base` is already normalized.
fn under(base: &Path, root: &Path) -> Option<PathBuf> {
    let dir = base.strip_prefix(normalize(root)).ok()?;
    // The root `.` normalizes to nothing, which every path starts with.
    match dir.components().next() {
        None | Some(Component::Normal(_)) => Some(dir.to_path_buf()),
        _ => None,
    }
}

/// Lexical normalization: fold `.` away and resolve `..` against the path built so far.
/// Pure string work — no IO, so it holds for missing files.
pub(crate) fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                // Above a relative start: every step is kept.
                _ => out.push(c),
            },
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Whether `source` is relative and, with `.` and `..` folded, never climbs above the directory it
/// is joined to.
fn stays_under(source: &str) -> bool {
    let mut depth = 0usize;
    for c in Path::new(source).components() {
        match c {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return false,
            },
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolve against the roots `user` then `builtin`, where only `files` exist.
    fn resolved(source: &str, base: &str, files: &[&str]) -> PathBuf {
        let roots = [PathBuf::from("user"), PathBuf::from("builtin")];
        resolve(source, Path::new(base), &roots, &|path| {
            files.iter().any(|file| Path::new(file) == path)
        })
    }

    #[test]
    fn a_sibling_wins_over_a_root() {
        let files = ["user/songs/a.json", "user/a.json", "builtin/a.json"];
        assert_eq!(
            resolved("a.json", "user/songs", &files),
            Path::new("user/songs/a.json")
        );
    }

    #[test]
    fn a_source_only_under_a_later_root_resolves_there() {
        assert_eq!(
            resolved("voices/kick.json", "user", &["builtin/voices/kick.json"]),
            Path::new("builtin/voices/kick.json")
        );
    }

    #[test]
    fn a_documents_own_directory_is_searched_in_every_root() {
        let files = ["builtin/patches/b.json", "user/b.json"];
        assert_eq!(
            resolved("b.json", "user/patches", &files),
            Path::new("builtin/patches/b.json")
        );
    }

    #[test]
    fn a_root_and_base_spelled_alike_match_however_they_are_spelled() {
        for prefix in ["./", "x/../"] {
            let root = |name| PathBuf::from(alloc::format!("{prefix}{name}"));
            let base = root("user/patches");
            let found = resolve("b.json", &base, &[root("user"), root("builtin")], &|path| {
                path == Path::new("builtin/patches/b.json")
            });
            assert_eq!(found, Path::new("builtin/patches/b.json"), "{prefix}");
        }
    }

    #[test]
    fn a_document_above_the_root_dot_is_not_under_it() {
        let roots = [PathBuf::from("."), PathBuf::from("lib/builtin")];
        let found = resolve("b.json", Path::new("../other"), &roots, &|path| {
            path == Path::new("lib/other/b.json")
        });
        assert_eq!(found, Path::new("../other/b.json"));
    }

    #[test]
    fn the_root_dot_does_not_hide_the_root_a_document_is_under() {
        let roots = [PathBuf::from("."), PathBuf::from("../lib")];
        let found = resolve("b.json", Path::new("../lib/voices"), &roots, &|path| {
            path == Path::new("voices/b.json")
        });
        assert_eq!(found, Path::new("voices/b.json"));
    }

    #[test]
    fn a_source_that_climbs_out_never_falls_back_to_a_root() {
        let files = ["user/x.json", "builtin/x.json"];
        assert_eq!(
            resolved("../x.json", "user/a/b", &files),
            Path::new("user/a/x.json")
        );
    }

    #[test]
    fn a_source_climbing_above_a_relative_base_keeps_every_step() {
        assert_eq!(
            resolved("../../../x.json", "user", &["user/x.json"]),
            Path::new("../../x.json")
        );
    }

    #[cfg(unix)]
    #[test]
    fn climbing_above_the_filesystem_root_stays_at_it() {
        for source in ["../../x.json", "../../../x.json"] {
            assert_eq!(
                resolved(source, "/user", &[]),
                Path::new("/x.json"),
                "{source}"
            );
        }
    }

    #[test]
    fn a_miss_is_the_sibling_path() {
        assert_eq!(
            resolved("./gone.json", "user/patches", &[]),
            Path::new("user/patches/gone.json")
        );
    }
}
