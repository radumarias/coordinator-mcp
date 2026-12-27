use coordinator_mcp::model::State;
use coordinator_mcp::store::Store;

#[tokio::test]
async fn state_survives_a_restart_and_only_the_owner_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    store
        .update(|s: &mut State| {
            s.next_approval = 7;
            Ok(())
        })
        .await
        .unwrap();
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.read(|s| s.next_approval).await, 7);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("state.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test]
async fn a_refused_change_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let r: anyhow::Result<()> = store
        .update(|s| {
            s.next_approval = 9;
            anyhow::bail!("no")
        })
        .await;
    assert!(r.is_err());
    assert_eq!(store.read(|s| s.next_approval).await, 0);
}

#[tokio::test]
async fn two_coordinators_cannot_share_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    let _first = Store::open(dir.path()).unwrap();
    let err = Store::open(dir.path()).err().expect("a second one opened").to_string();
    assert!(err.contains("already running"), "{err}");
}

#[test]
fn a_damaged_state_file_is_an_error_not_a_fresh_start() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("state.json"), "{nope").unwrap();
    assert!(Store::open(dir.path()).is_err());
    assert_eq!(std::fs::read_to_string(dir.path().join("state.json")).unwrap(), "{nope");
}
