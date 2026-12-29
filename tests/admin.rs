//! The operator's commands.

mod common;

use common::*;
use intelicraft_marketplace::{admin, db};

#[tokio::test]
async fn a_backup_is_a_database_of_its_own() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_version("hello", "1.0.0").await;
    db::set_rating(&harness.state.db, "hello", "7", 4)
        .await
        .unwrap();

    let target = harness.directory.path().join("backups").join("one.sqlite");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    admin::backup(&harness.state.db, &target).await.unwrap();
    // A backup never replaces a file.
    assert!(admin::backup(&harness.state.db, &target).await.is_err());

    // Changes after the backup are not in it.
    db::set_rating(&harness.state.db, "hello", "8", 1)
        .await
        .unwrap();
    let copy = db::open(&target).await.unwrap();
    let plugin = db::plugin(&copy, "hello").await.unwrap().unwrap();
    assert_eq!((plugin.rating_count, plugin.rating_sum), (1, 4));
    assert!(
        db::version(&copy, "hello", "1.0.0")
            .await
            .unwrap()
            .is_some()
    );
    copy.close().await;
}

#[tokio::test]
async fn stats_count_what_is_there() {
    let harness = Harness::start().await;
    harness.seed_plugin("hello", "octo/hello", 1).await;
    harness.seed_version("hello", "1.0.0").await;
    harness.seed_version("hello", "1.1.0").await;
    admin::yank(&harness.state.db, "hello", "1.0.0")
        .await
        .unwrap();
    db::set_rating(&harness.state.db, "hello", "7", 4)
        .await
        .unwrap();

    let stats = admin::stats(&harness.state.db).await.unwrap();
    assert!(stats.contains("plugins   1 (0 hidden)"), "{stats}");
    assert!(stats.contains("versions  2 (1 yanked)"), "{stats}");
    assert!(stats.contains("ratings   1 by 1 users"), "{stats}");
}

#[tokio::test]
async fn an_owner_verified_by_hand_stays_verified_through_a_sync() {
    let harness = Harness::start().await;
    mock_registry(&harness.github, &[("hello", "octo/hello")], &[]).await;
    mock_repository(&harness.github, "octo/hello", 1001, "octo/hello").await;
    harness.state.sync_registry(None).await.unwrap();
    assert!(
        !db::plugin(&harness.state.db, "hello")
            .await
            .unwrap()
            .unwrap()
            .verified
    );

    admin::verify_owner(&harness.state.db, "Octo")
        .await
        .unwrap();
    assert!(
        db::plugin(&harness.state.db, "hello")
            .await
            .unwrap()
            .unwrap()
            .verified
    );
    // `owners.toml` does not name them; the admin's word still counts.
    harness.state.sync_registry(None).await.unwrap();
    assert!(
        db::plugin(&harness.state.db, "hello")
            .await
            .unwrap()
            .unwrap()
            .verified
    );
    assert!(
        admin::verify_owner(&harness.state.db, "not a login")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_release_is_imported_without_a_token_but_not_without_an_attestation() {
    let harness = Harness::start().await;
    mock_registry(&harness.github, &[("hello", "octo/hello")], &[]).await;
    mock_repository(&harness.github, "octo/hello", 1001, "octo/hello").await;
    let data = plugin_zip("hello", "0.2.1", "build");
    let sha256 = mock_release(
        &harness.github,
        "octo/hello",
        "v0.2.1",
        "hello-0.2.1.zip",
        &data,
    )
    .await;
    let import =
        || admin::import_release(&harness.state.db, &harness.state.github, "hello", "v0.2.1");

    // The database is fresh: the import syncs the registry first. Without
    // an attestation it stops there.
    let error = import().await.unwrap_err();
    assert!(error.to_string().contains("attestation"), "{error}");
    assert!(
        db::plugin(&harness.state.db, "hello")
            .await
            .unwrap()
            .is_some()
    );
    assert!(harness.index_plugin("hello").await.is_none());

    mock_attestation(&harness.github, "octo/hello", &sha256, "octo/hello").await;
    let message = import().await.unwrap();
    assert!(message.contains("imported hello 0.2.1"), "{message}");
    let plugin = harness.index_plugin("hello").await.unwrap();
    let version = &plugin["versions"][0];
    assert_eq!(version["version"], "0.2.1");
    assert_eq!(version["sha256"], sha256.as_str());
    assert_eq!(version["attested"], true);
    // No CI run vouched for it.
    assert!(version.get("provenance").is_none());

    let again = import().await.unwrap();
    assert!(again.contains("already published"), "{again}");
    let unknown =
        admin::import_release(&harness.state.db, &harness.state.github, "nope", "v1.0.0").await;
    assert!(unknown.is_err());
}
