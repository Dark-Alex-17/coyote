//! Fold keys over any tree: h folds or climbs, l unfolds or descends,
//! Space flips a fold.

use super::thread_tree::{Tree, TreeItem};
use std::collections::HashSet;
use std::hash::Hash;

/// What the fold keys need from a tree.
pub(super) trait FoldTree {
    type At: Copy;
    type Key: Hash + Eq;
    fn fold_key(&self, at: Self::At) -> Self::Key;
    fn parent(&self, at: Self::At) -> Option<Self::At>;
    fn first_child(&self, at: Self::At) -> Option<Self::At>;
}

/// Folds `at` when it has children and is open; otherwise returns its
/// parent for the caller to move the highlight to.
pub(super) fn fold<T: FoldTree>(tree: &T, folds: &mut HashSet<T::Key>, at: T::At) -> Option<T::At> {
    let key = tree.fold_key(at);
    if tree.first_child(at).is_some() && !folds.contains(&key) {
        folds.insert(key);
        None
    } else {
        tree.parent(at)
    }
}

/// Unfolds `at` when folded; when already open returns its first child to
/// move to. A leaf: None.
pub(super) fn unfold<T: FoldTree>(
    tree: &T,
    folds: &mut HashSet<T::Key>,
    at: T::At,
) -> Option<T::At> {
    let child = tree.first_child(at)?;
    (!folds.remove(&tree.fold_key(at))).then_some(child)
}

/// Flips `at`'s fold when it has children.
pub(super) fn toggle<T: FoldTree>(tree: &T, folds: &mut HashSet<T::Key>, at: T::At) {
    if tree.first_child(at).is_none() {
        return;
    }
    let key = tree.fold_key(at);
    if !folds.remove(&key) {
        folds.insert(key);
    }
}

impl<T: TreeItem> FoldTree for Tree<T> {
    type At = usize;
    type Key = String;

    fn fold_key(&self, at: usize) -> String {
        self.key(at).to_string()
    }

    fn parent(&self, at: usize) -> Option<usize> {
        Tree::parent(self, at)
    }

    fn first_child(&self, at: usize) -> Option<usize> {
        Tree::first_child(self, at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Parents(Vec<Option<usize>>);

    impl FoldTree for Parents {
        type At = usize;
        type Key = usize;

        fn fold_key(&self, at: usize) -> usize {
            at
        }

        fn parent(&self, at: usize) -> Option<usize> {
            self.0[at]
        }

        fn first_child(&self, at: usize) -> Option<usize> {
            self.0.iter().position(|&parent| parent == Some(at))
        }
    }

    /// 0 holds 1, 1 holds 2; 3 stands alone at the top.
    fn tree() -> Parents {
        Parents(vec![None, Some(0), Some(1), None])
    }

    #[test]
    fn fold_on_an_open_parent_folds_it_and_stays() {
        let mut folds = HashSet::new();
        assert_eq!(fold(&tree(), &mut folds, 1), None);
        assert_eq!(folds, HashSet::from([1]));
    }

    #[test]
    fn fold_on_a_folded_parent_returns_its_parent() {
        let mut folds = HashSet::from([1]);
        assert_eq!(fold(&tree(), &mut folds, 1), Some(0));
        assert_eq!(folds, HashSet::from([1]));
    }

    #[test]
    fn fold_on_a_leaf_returns_its_parent() {
        let mut folds = HashSet::new();
        assert_eq!(fold(&tree(), &mut folds, 2), Some(1));
        assert!(folds.is_empty());
    }

    #[test]
    fn fold_on_a_top_level_leaf_returns_none() {
        let mut folds = HashSet::new();
        assert_eq!(fold(&tree(), &mut folds, 3), None);
        assert!(folds.is_empty());
    }

    #[test]
    fn unfold_on_a_folded_parent_unfolds_it_and_stays() {
        let mut folds = HashSet::from([1]);
        assert_eq!(unfold(&tree(), &mut folds, 1), None);
        assert!(folds.is_empty());
    }

    #[test]
    fn unfold_on_an_open_parent_returns_its_first_child() {
        let mut folds = HashSet::new();
        assert_eq!(unfold(&tree(), &mut folds, 0), Some(1));
        assert!(folds.is_empty());
    }

    #[test]
    fn unfold_on_a_leaf_returns_none() {
        let mut folds = HashSet::new();
        assert_eq!(unfold(&tree(), &mut folds, 2), None);
        assert!(folds.is_empty());
    }

    #[test]
    fn toggle_on_a_leaf_changes_nothing() {
        let mut folds = HashSet::from([2]);
        toggle(&tree(), &mut folds, 2);
        assert_eq!(folds, HashSet::from([2]));
    }

    #[test]
    fn toggle_on_a_parent_flips_its_fold() {
        let mut folds = HashSet::new();
        toggle(&tree(), &mut folds, 0);
        assert_eq!(folds, HashSet::from([0]));
        toggle(&tree(), &mut folds, 0);
        assert!(folds.is_empty());
    }
}
