use super::*;

#[test]
fn final_handle_releases_exclusion_even_with_an_inherited_descriptor() {
    let path = std::env::temp_dir().join(format!(
        "htlk-lock-{}-{}",
        std::process::id(),
        getrandom::u64().unwrap()
    ));
    let local = Local::open(path.clone(), "lock".into(), true).unwrap();
    let inherited = local.directory.try_clone().unwrap();
    let other = || Local::open(path.clone(), "lock".into(), false);
    assert!(matches!(other(), Err(StoreError::Conflict)));
    drop(local);
    let reopened = other().unwrap();
    drop(inherited);
    assert!(matches!(other(), Err(StoreError::Conflict)));
    drop(reopened);
    fs::remove_dir_all(path).unwrap();
}
