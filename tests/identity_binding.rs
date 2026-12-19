mod common;

use common::Store;

#[tokio::test]
async fn identity_migration_cannot_reassign_a_subject_or_link_two_google_accounts_to_one_person() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(&temp.path().join("identity-fixture.db")).await.unwrap();
    let db = store.connection();
    let owner = db.first_user().await.unwrap();
    let other = ondaero_hub::tasks::add_user(db, "Other").await.unwrap().0;
    let canonical = "https://accounts.google.com";
    let subject = "0".repeat(64);
    let other_subject = "1".repeat(64);
    let mut put = async |iss: &str, sub: &str, person: &str| {
        db.execute(
            "INSERT INTO external_identity_bindings(issuer,subject_digest,person_id,created_ms) VALUES (?,?,?,1)",
            [iss, sub, person],
        )
        .await
    };
    assert!(put(canonical, &subject, &owner).await.is_ok());
    assert!(put(canonical, &subject, &other).await.is_err());
    assert!(put(canonical, &other_subject, &owner).await.is_err());
    assert!(put("https://untrusted.invalid", &other_subject, &other).await.is_err());
    assert!(put(canonical, "not-a-digest", &other).await.is_err());
    assert!(put(canonical, &"z".repeat(64), &other).await.is_err());
    assert!(put(canonical, &other_subject, "nonexistent-person").await.is_err());
    assert!(put(canonical, &other_subject, &other).await.is_ok());
}
