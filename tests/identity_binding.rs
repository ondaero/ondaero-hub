use ondaero_hub::store::Store;

#[test]
fn identity_migration_cannot_reassign_a_subject_or_link_two_google_accounts_to_one_person() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(&temp.path().join("identity-fixture.db")).unwrap();
    let db = store.connection();
    let owner = store.first_user().unwrap();
    let other = ondaero_hub::tasks::add_user(db, "Other").unwrap().0;
    let canonical = "https://accounts.google.com";
    let subject = "0".repeat(64);
    let other_subject = "1".repeat(64);
    let put = |iss: &str, sub: &str, person: &str| {
        db.execute(
            "INSERT INTO external_identity_bindings(issuer,subject_digest,person_id,created_ms) VALUES (?,?,?,1)",
            [iss, sub, person],
        )
    };
    assert!(put(canonical, &subject, &owner).is_ok());
    assert!(put(canonical, &subject, &other).is_err());
    assert!(put(canonical, &other_subject, &owner).is_err());
    assert!(put("https://untrusted.invalid", &other_subject, &other).is_err());
    assert!(put(canonical, "not-a-digest", &other).is_err());
    assert!(put(canonical, &"z".repeat(64), &other).is_err());
    assert!(put(canonical, &other_subject, "nonexistent-person").is_err());
    assert!(put(canonical, &other_subject, &other).is_ok());
}
