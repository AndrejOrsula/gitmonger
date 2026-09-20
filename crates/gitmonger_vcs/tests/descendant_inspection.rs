#![forbid(unsafe_code)]
//! Bounded descendant evidence for non-head targets.

#[cfg(test)]
mod tests {
    use gitmonger_fixtures::GitRepository;
    use gitmonger_vcs::GitBackend;

    fn commit(repository: &GitRepository, text: &str, time: i64) -> String {
        repository
            .write_file("file", text.as_bytes())
            .expect("fixture file");
        repository.add_all().expect("fixture index");
        repository.commit_at(text, time).expect("fixture commit")
    }

    #[test]
    fn linear_suffix_is_chronological_and_inspection_preserves_state() {
        let repository = GitRepository::new().expect("fixture");
        commit(&repository, "base", 1_700_000_000);
        let target = commit(&repository, "target", 1_700_000_001);
        let first = commit(&repository, "first", 1_700_000_002);
        let last = commit(&repository, "last", 1_700_000_003);
        let refs = repository.git(&["show-ref"]).expect("refs");
        let backend = GitBackend::open(repository.path()).expect("backend");
        let snapshot = backend.inspect(&target, "auto").expect("target");
        assert_eq!(snapshot.descendants, Some(vec![first, last.clone()]));
        assert_eq!(snapshot.head.as_deref(), Some(last.as_str()));
        assert!(
            backend
                .inspect("HEAD", "auto")
                .expect("tip")
                .descendants
                .is_none()
        );
        assert_eq!(repository.git(&["show-ref"]).expect("refs"), refs);
        assert_eq!(
            repository.git(&["status", "--porcelain"]).expect("status"),
            ""
        );
    }

    #[test]
    fn merge_and_nonancestor_suffixes_have_no_replay_evidence() {
        let repository = GitRepository::new().expect("fixture");
        let base = commit(&repository, "base", 1_700_000_000);
        let target = commit(&repository, "target", 1_700_000_001);
        repository
            .git(&["checkout", "--quiet", "-b", "side", &base])
            .expect("side");
        repository.write_file("side", b"side").expect("side file");
        repository.add_all().expect("stage");
        let side = repository
            .commit_at("side", 1_700_000_002)
            .expect("side commit");
        repository
            .git(&["checkout", "--quiet", "main"])
            .expect("main");
        let backend = GitBackend::open(repository.path()).expect("backend");
        assert!(
            backend
                .inspect(&side, "auto")
                .expect("unrelated")
                .descendants
                .is_none()
        );
        repository
            .git(&["merge", "--quiet", "--no-ff", "--no-edit", "side"])
            .expect("merge");
        assert!(
            backend
                .inspect(&target, "auto")
                .expect("merged suffix")
                .descendants
                .is_none()
        );
    }
}
