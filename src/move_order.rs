//! The order in which entries move to a backup when one may resolve
//! through another (`skiman import`, `skiman adopt`): an entry that passes
//! through another moves first, so a run that stops between the two still
//! finds it where it was when it is run again.

use std::path::{Path, PathBuf};

/// An entry that moves: where it is, and the paths it passes through.
pub trait Passing {
    /// Its real path: the realpath of its folder plus its name.
    fn real(&self) -> &Path;
    /// The [`resolution`] of [`Passing::real`].
    fn resolution(&self) -> &[PathBuf];
}

/// The paths `path` passes through when it is resolved like realpath,
/// component by component from the root: each link met, at its path with
/// the folders above it already resolved, before its target is resolved in
/// turn; the folder each `..` leaves, before going up; and where the path
/// ends. A path with no link and no `..` on the way gives just itself.
/// After 40 links (links followed, not paths met: a `..` adds a path too)
/// the rest is taken as it is; canonicalize fails before that, so such an
/// entry is never a skill.
pub fn resolution(path: &Path) -> Vec<PathBuf> {
    let mut left: Vec<PathBuf> = path
        .components()
        .rev()
        .map(|c| c.as_os_str().into())
        .collect();
    let mut at = PathBuf::new();
    let mut hops = Vec::new();
    let mut links = 0;
    while let Some(part) = left.pop() {
        if part.as_os_str() == ".." {
            hops.push(at.clone());
            at.pop();
            continue;
        }
        at.push(&part);
        if links < 40
            && let Ok(target) = std::fs::read_link(&at)
        {
            links += 1;
            hops.push(at.clone());
            at.pop();
            left.extend(target.components().rev().map(|c| c.as_os_str().into()));
        }
    }
    hops.push(at);
    hops
}

/// The order to move the tool-directory entries in, as indexes into
/// `entries`. An entry passes through another when a path of its
/// [`resolution`] equals or is below the other's real path; it moves first,
/// so a run that stops between the two still finds it a skill when it is
/// run again. Each step takes the first entry left, in the given order (by
/// tool, then name), that no entry left passes through: a topological
/// order. Reads no file system. Entries that resolve always leave a next
/// one, since what each passes through is finite and has no cycle; `None`
/// when none is left to take, which only a file system changed between the
/// classification and the resolution can cause.
pub fn order<T: Passing>(entries: &[T]) -> Option<Vec<usize>> {
    let passes = |e: usize, m: usize| {
        e != m
            && entries[e]
                .resolution()
                .iter()
                .any(|hop| hop.starts_with(entries[m].real()))
    };
    let mut left: Vec<usize> = (0..entries.len()).collect();
    let mut order = Vec::new();
    while !left.is_empty() {
        let next = left
            .iter()
            .position(|&m| !left.iter().any(|&e| passes(e, m)))?;
        order.push(left.remove(next));
    }
    Some(order)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{Passing, order, resolution};

    struct Entry {
        real: PathBuf,
        resolution: Vec<PathBuf>,
    }

    impl Passing for Entry {
        fn real(&self) -> &Path {
            &self.real
        }

        fn resolution(&self) -> &[PathBuf] {
            &self.resolution
        }
    }

    fn entry(path: &str, hops: &[&str]) -> Entry {
        Entry {
            real: path.into(),
            resolution: hops.iter().map(PathBuf::from).collect(),
        }
    }

    #[test]
    fn a_link_to_a_link_to_a_folder_moves_before_both_and_an_entry_nothing_passes_through_moves_first()
     {
        // gemini/notes -> agents/notes -> claude/notes
        let entries = [
            entry("/h/claude/notes", &["/h/claude/notes"]),
            entry("/h/claude/old", &["/h/claude/old"]),
            entry("/h/agents/notes", &["/h/agents/notes", "/h/claude/notes"]),
            entry(
                "/h/gemini/notes",
                &["/h/gemini/notes", "/h/agents/notes", "/h/claude/notes"],
            ),
        ];
        assert_eq!(order(&entries), Some(vec![1, 3, 2, 0]));
    }

    #[test]
    fn a_link_through_an_alias_moves_before_the_alias_and_the_alias_before_its_folder() {
        // agents/notes -> claude/alias -> claude/notes
        let entries = [
            entry("/h/claude/alias", &["/h/claude/alias", "/h/claude/notes"]),
            entry("/h/claude/notes", &["/h/claude/notes"]),
            entry(
                "/h/agents/notes",
                &["/h/agents/notes", "/h/claude/alias", "/h/claude/notes"],
            ),
        ];
        assert_eq!(order(&entries), Some(vec![2, 0, 1]));
    }

    #[test]
    fn a_link_into_a_folder_inside_another_entry_moves_before_that_entry() {
        let entries = [
            entry("/h/claude/notes", &["/h/claude/notes"]),
            entry("/h/agents/deep", &["/h/agents/deep", "/h/claude/notes/sub"]),
            entry(
                "/h/agents/outside",
                &["/h/agents/outside", "/h/elsewhere/x"],
            ),
        ];
        assert_eq!(order(&entries), Some(vec![1, 0, 2]));
    }

    #[test]
    fn a_link_into_a_folder_below_another_moving_link_moves_before_that_link() {
        // eee -> mmm/sub, mmm -> nnn -> ddd
        let entries = [
            entry("/h/c/ddd", &["/h/c/ddd"]),
            entry("/h/c/mmm", &["/h/c/mmm", "/h/c/nnn", "/h/c/ddd"]),
            entry("/h/c/nnn", &["/h/c/nnn", "/h/c/ddd"]),
            entry(
                "/h/x/eee",
                &["/h/x/eee", "/h/c/mmm", "/h/c/nnn", "/h/c/ddd/sub"],
            ),
        ];
        assert_eq!(order(&entries), Some(vec![3, 1, 2, 0]));
    }

    #[test]
    fn entries_nothing_passes_through_keep_their_order() {
        let entries = [
            entry("/h/c/bbb", &["/h/c/bbb"]),
            entry("/h/c/aaa", &["/h/c/aaa", "/h/elsewhere/aaa"]),
            entry("/h/x/ccc", &["/h/x/ccc"]),
        ];
        assert_eq!(order(&entries), Some(vec![0, 1, 2]));
    }

    #[test]
    fn entries_that_pass_through_each_other_have_no_order() {
        let entries = [
            entry("/h/c/aaa", &["/h/c/aaa", "/h/c/bbb/x"]),
            entry("/h/c/bbb", &["/h/c/bbb", "/h/c/aaa/y"]),
            entry("/h/c/ccc", &["/h/c/ccc"]),
        ];
        assert_eq!(order(&entries), None);
    }

    fn root() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        (temp, root)
    }

    #[test]
    fn a_link_whose_target_goes_into_a_folder_and_back_out_passes_through_that_folder() {
        let (_temp, root) = root();
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir_all(root.join("notes")).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(root.join("real/../notes"), &link).unwrap();
        let hops = resolution(&link);
        assert!(hops.contains(&root.join("real")), "{hops:?}");
        assert_eq!(hops.last(), Some(&root.join("notes")));
    }

    #[test]
    fn a_link_after_forty_one_dot_dots_in_a_target_is_still_among_the_paths_passed_through() {
        let (_temp, root) = root();
        std::fs::create_dir_all(root.join("pad")).unwrap();
        std::fs::create_dir_all(root.join("real/notes")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("bridge")).unwrap();
        let target = format!("{}/{}bridge/notes", root.display(), "pad/../".repeat(41));
        let link = root.join("link");
        std::os::unix::fs::symlink(Path::new(&target), &link).unwrap();
        let hops = resolution(&link);
        assert!(hops.contains(&root.join("bridge")), "{hops:?}");
        assert_eq!(hops.last(), Some(&root.join("real/notes")));
    }
}
