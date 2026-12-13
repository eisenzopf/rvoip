use users_core::{ScimGroupMember, ScimGroupRecord, ScimGroupStore, SqliteUserStore};

/// Store contract shared by the SQLite and PostgreSQL implementations.
/// `provider` must be unique to the run so a shared database stays isolated.
async fn exercise_store(store: &dyn ScimGroupStore, provider: &str) {
    let other_provider = format!("{provider}-other");
    assert!(store.list_scim_groups(provider).await.unwrap().is_empty());
    assert!(store
        .get_scim_group(provider, "g1")
        .await
        .unwrap()
        .is_none());

    let created = store
        .upsert_scim_group(
            ScimGroupRecord::new(provider, "g2", "Admins")
                .with_external_id(Some("ext-admins".to_string()))
                .with_schemas(vec![
                    "urn:ietf:params:scim:schemas:core:2.0:Group".to_string()
                ])
                .with_members(vec![
                    ScimGroupMember::new("user-1", Some("Alice".to_string())),
                    ScimGroupMember::new("user-2", None),
                ]),
        )
        .await
        .unwrap();
    assert_eq!(created.provider_id, provider);
    assert_eq!(created.group_id, "g2");
    assert_eq!(created.external_id.as_deref(), Some("ext-admins"));
    assert_eq!(created.display_name, "Admins");
    assert_eq!(created.members.len(), 2);
    assert_eq!(created.members[0].display.as_deref(), Some("Alice"));
    assert_eq!(created.members[1].display, None);
    assert_eq!(
        store.get_scim_group(provider, "g2").await.unwrap(),
        Some(created.clone())
    );

    store
        .upsert_scim_group(ScimGroupRecord::new(provider, "g1", "Users"))
        .await
        .unwrap();
    // Same group id under another provider is a different group.
    store
        .upsert_scim_group(ScimGroupRecord::new(&other_provider, "g2", "Other"))
        .await
        .unwrap();

    let listed = store.list_scim_groups(provider).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|g| g.group_id.as_str())
            .collect::<Vec<_>>(),
        vec!["g1", "g2"]
    );
    assert_eq!(
        store
            .get_scim_group(&other_provider, "g2")
            .await
            .unwrap()
            .unwrap()
            .display_name,
        "Other"
    );

    // Replace keeps created_at and rewrites everything else.
    let replaced = store
        .upsert_scim_group(
            ScimGroupRecord::new(provider, "g2", "Administrators")
                .with_members(vec![ScimGroupMember::new("user-3", None)]),
        )
        .await
        .unwrap();
    assert_eq!(replaced.display_name, "Administrators");
    assert_eq!(replaced.external_id, None);
    assert!(replaced.schemas.is_empty());
    assert_eq!(replaced.members, vec![ScimGroupMember::new("user-3", None)]);
    assert_eq!(
        replaced.created_at.timestamp_millis(),
        created.created_at.timestamp_millis()
    );
    assert!(replaced.updated_at >= created.updated_at);

    assert!(store.delete_scim_group(provider, "g2").await.unwrap());
    assert!(!store.delete_scim_group(provider, "g2").await.unwrap());
    assert!(store
        .get_scim_group(provider, "g2")
        .await
        .unwrap()
        .is_none());
    assert!(store
        .get_scim_group(&other_provider, "g2")
        .await
        .unwrap()
        .is_some());

    assert!(store.delete_scim_group(provider, "g1").await.unwrap());
    assert!(store
        .delete_scim_group(&other_provider, "g2")
        .await
        .unwrap());
}

#[tokio::test]
async fn sqlite_scim_group_store_round_trips() {
    let temp = tempfile::tempdir().unwrap();
    let db_url = format!(
        "sqlite://{}?mode=rwc",
        temp.path().join("users.db").display()
    );
    let store = SqliteUserStore::new(&db_url).await.unwrap();
    exercise_store(&store, "scim").await;
}

#[tokio::test]
async fn sqlite_scim_groups_survive_reopening_the_database() {
    let temp = tempfile::tempdir().unwrap();
    let db_url = format!(
        "sqlite://{}?mode=rwc",
        temp.path().join("users.db").display()
    );
    {
        let store = SqliteUserStore::new(&db_url).await.unwrap();
        store
            .upsert_scim_group(
                ScimGroupRecord::new("scim", "g1", "Users")
                    .with_members(vec![ScimGroupMember::new("user-1", None)]),
            )
            .await
            .unwrap();
    }
    let reopened = SqliteUserStore::new(&db_url).await.unwrap();
    let group = reopened
        .get_scim_group("scim", "g1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(group.members, vec![ScimGroupMember::new("user-1", None)]);
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_scim_group_store_round_trips_when_configured() {
    let Ok(url) = std::env::var("RVOIP_USERS_POSTGRES_URL") else {
        return;
    };
    let store = users_core::PostgresUserStore::new(&url).await.unwrap();
    let provider = format!(
        "scim-test-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    exercise_store(&store, &provider).await;
}
