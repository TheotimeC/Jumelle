#[cfg(test)]
mod tests {
    use twinsync_core::{path::TreePath, reconcile::*};
    use twinsync_fs::MemoryTree;

    #[test]
    fn exhaustive_single_path_cycles() {
        let path = TreePath::parse(b"project/file", 4096).unwrap();
        let states = [
            None,
            Some(Entry::Directory),
            Some(Entry::File([1; 32])),
            Some(Entry::File([2; 32])),
        ];
        for base in states {
            for alpha in states {
                for beta in states {
                    for policy in [Policy::AlphaWins, Policy::BetaWins, Policy::Freeze] {
                        let mut trees = [MemoryTree::default(), MemoryTree::default()];
                        for (tree, state) in trees.iter_mut().zip([alpha, beta]) {
                            tree.replace(&path, None, state, Disposition::Trash)
                                .unwrap();
                        }
                        match decide(base, alpha, beta, policy) {
                            Decision::Frozen => {
                                assert_eq!(policy, Policy::Freeze);
                                assert_ne!(alpha, beta);
                                continue;
                            }
                            Decision::Agreed => assert_eq!(alpha, beta),
                            Decision::Apply { source, preserve } => {
                                let (idx, old, new) = match source {
                                    Side::Alpha => (1, beta, alpha),
                                    Side::Beta => (0, alpha, beta),
                                };
                                trees[idx].replace(&path, old, new, preserve).unwrap();
                                if let Some(entry) = old {
                                    assert_eq!(
                                        trees[idx].preserved(),
                                        &[(path.clone(), entry, preserve)]
                                    );
                                }
                            }
                        }
                        let agreed = trees[0].get(&path);
                        assert_eq!(agreed, trees[1].get(&path));
                        assert_eq!(decide(agreed, agreed, agreed, policy), Decision::Agreed);
                    }
                }
            }
        }
    }
}
