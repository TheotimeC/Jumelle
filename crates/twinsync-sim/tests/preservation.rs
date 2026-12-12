use twinsync_core::{
    path::TreePath,
    reconcile::{Disposition, Entry},
};
use twinsync_fs::{ApplyError, MemoryTree};

#[test]
fn editor_save_before_overwrite_or_deletion() {
    let path = TreePath::parse(b"draft", 255).unwrap();
    let scanned = Entry::File([1; 32]);
    let saved = Entry::File([2; 32]);
    for next in [None, Some(Entry::File([3; 32]))] {
        for store in [Disposition::Trash, Disposition::Conflicts] {
            let mut tree = MemoryTree::default();
            tree.external_edit(&path, Some(scanned));
            let expected = tree.get(&path);
            tree.external_edit(&path, Some(saved));
            assert_eq!(
                tree.replace(&path, expected, next, store),
                Err(ApplyError::Changed)
            );
            assert_eq!(tree.get(&path), Some(saved));
            assert!(tree.preserved().is_empty());

            tree.set_preservation_unavailable(true);
            assert_eq!(
                tree.replace(&path, Some(saved), next, store),
                Err(ApplyError::PreservationUnavailable)
            );
            assert_eq!(tree.get(&path), Some(saved));
            assert!(tree.preserved().is_empty());

            tree.set_preservation_unavailable(false);
            tree.replace(&path, Some(saved), next, store).unwrap();
            assert_eq!(tree.preserved(), &[(path.clone(), saved, store)]);
            assert_eq!(tree.get(&path), next);
        }
    }
}

#[test]
fn publish_to_a_previously_empty_path_cannot_displace_an_editor_save() {
    let path = TreePath::parse(b"new-file", 255).unwrap();
    let mut tree = MemoryTree::default();
    let expected = tree.get(&path);
    let saved = Some(Entry::File([4; 32]));
    tree.external_edit(&path, saved);
    assert_eq!(
        tree.replace(
            &path,
            expected,
            Some(Entry::File([5; 32])),
            Disposition::Trash
        ),
        Err(ApplyError::Changed)
    );
    assert_eq!(tree.get(&path), saved);
}
