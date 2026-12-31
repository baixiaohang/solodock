use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    process::Command,
};

use solodock::{
    app_store::{
        AppStore,
        cleanup::{CleanupArtifact, CleanupTempLocation, DetachResult},
        releases::ReleaseTrigger,
    },
    db::Database,
    domain::{
        BindMountInput, DesiredState, DraftInput, EnvironmentInput, ExistingSecrets, HealthPolicy,
        ManagedFileContent, ManagedFileInput, PublicFileContent, SecretOperation, normalize_draft,
    },
    mutation::{ClaimResult, IdempotencyService},
    registry::{CredentialStore, Platform, ResolvedImage},
    security::secret::SecretValue,
    storage_cleanup::{CleanupCandidate, CleanupPlan, canonical_plan_json, plan_hash},
    webhook::WebhookStore,
};
use tempfile::tempdir;
use uuid::Uuid;

#[tokio::test]
async fn webhook_transition_proof_survives_gc_until_restart_recovery_converges() {
    let root = tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let database = Database::open(&root.path().join("state.sqlite3"))
        .await
        .unwrap();
    let service = IdempotencyService::initialize(database.clone(), root.path()).unwrap();
    let integrity_key = service.integrity_key();
    let apps =
        AppStore::initialize_managed(root.path().join("apps"), integrity_key.clone(), vec![])
            .unwrap();
    let credentials = CredentialStore::initialize(
        root.path().join("registry-credentials"),
        integrity_key.clone(),
    )
    .unwrap();
    let draft = normalize_draft(
        DraftInput {
            security_profile: None,
            display_name: "Webhook recovery".into(),
            discovery_image_ref: "registry.example/app:stable".into(),
            credential_ref: None,
            auto_deploy_enabled: false,
            auto_deploy_acknowledged: false,
            poll_interval_seconds: 300,
            stop_grace_period_seconds: 10,
            environment: EnvironmentInput::default(),
            files: vec![],
            ports: vec![],
            volumes: vec![],
            binds: vec![],
            owned_default_network: true,
            service_discovery_enabled: false,
            networks: vec![],
            health: HealthPolicy::default(),
        },
        &ExistingSecrets::default(),
        &integrity_key,
        &[],
    )
    .unwrap();
    let app_id = Uuid::new_v4();
    apps.create_app(
        app_id,
        "webhook-recovery",
        Uuid::new_v4(),
        Some((Uuid::new_v4(), &draft)),
        time::OffsetDateTime::now_utc(),
    )
    .unwrap();
    let webhooks = WebhookStore::new(apps.clone(), integrity_key);
    let route = format!("/api/v1/apps/{app_id}/webhook");
    let first_key = "recovery-first-webhook-key";
    let first_operation = match service
        .claim(&route, first_key, b"first", Uuid::new_v4())
        .await
        .unwrap()
    {
        ClaimResult::New(operation) => operation,
        _ => unreachable!(),
    };
    let first = webhooks
        .configure(
            app_id,
            None,
            first_operation,
            &SecretValue::new("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8".into()),
        )
        .unwrap();
    service
        .finish(
            &route,
            first_key,
            200,
            &serde_json::json!({
                "configured": true,
                "metadata_revision": first.metadata_revision,
                "secret_revision": first.secret_revision,
            })
            .to_string(),
            None,
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    sqlx::query("DELETE FROM idempotency_records WHERE operation_id=?")
        .bind(first_operation.to_string())
        .execute(database.pool())
        .await
        .unwrap();

    let transition_key = "recovery-rotate-webhook-key";
    let transition = match service
        .claim(&route, transition_key, b"rotate", Uuid::new_v4())
        .await
        .unwrap()
    {
        ClaimResult::New(operation) => operation,
        _ => unreachable!(),
    };
    let rotated = webhooks
        .configure(
            app_id,
            Some(first.metadata_revision),
            transition,
            &SecretValue::new("Hx4dHBsaGRgXFhUUExIREA8ODQwLCgkIBwYFBAMCAQA".into()),
        )
        .unwrap();
    service
        .finish(
            &route,
            transition_key,
            200,
            &serde_json::json!({
                "configured": true,
                "metadata_revision": Uuid::new_v4(),
                "secret_revision": rotated.secret_revision,
            })
            .to_string(),
            None,
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    assert!(
        service
            .finalize_succeeded_webhook_revisions(&webhooks)
            .await
            .is_err()
    );
    let stale = apps
        .app_directory(app_id)
        .join("webhook-secret-revisions")
        .join(first_operation.to_string());
    assert!(stale.exists());

    sqlx::query(
        "UPDATE idempotency_records SET updated_at='2020-01-01T00:00:00Z' WHERE operation_id=?",
    )
    .bind(transition.to_string())
    .execute(database.pool())
    .await
    .unwrap();
    assert_eq!(
        service
            .gc_with_artifact_inventory(&apps, &credentials, &webhooks)
            .await
            .unwrap(),
        0
    );
    let proof: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_records WHERE operation_id=?")
            .bind(transition.to_string())
            .fetch_one(database.pool())
            .await
            .unwrap();
    assert_eq!(proof, 1);

    sqlx::query("UPDATE idempotency_records SET response_body=? WHERE operation_id=?")
        .bind(
            serde_json::json!({
                "configured": true,
                "metadata_revision": rotated.metadata_revision,
                "secret_revision": rotated.secret_revision,
            })
            .to_string(),
        )
        .bind(transition.to_string())
        .execute(database.pool())
        .await
        .unwrap();
    let restarted = IdempotencyService::initialize(database, root.path()).unwrap();
    restarted
        .finalize_succeeded_webhook_revisions(&webhooks)
        .await
        .unwrap();
    assert!(!stale.exists());
}

#[tokio::test]
async fn deleted_database_rebuilds_index_without_fabricating_audit() {
    let root = tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let apps = root.path().join("apps");
    fs::create_dir(&apps).unwrap();
    fs::set_permissions(&apps, fs::Permissions::from_mode(0o700)).unwrap();
    let key = vec![9_u8; 32];
    let store = AppStore::initialize_verified(apps, key.clone()).unwrap();
    let draft = normalize_draft(
        DraftInput {
            security_profile: None,
            display_name: "Example".into(),
            discovery_image_ref: "registry.example/image:stable".into(),
            credential_ref: None,
            auto_deploy_enabled: false,
            auto_deploy_acknowledged: false,
            poll_interval_seconds: 300,
            stop_grace_period_seconds: 10,
            environment: EnvironmentInput::default(),
            files: vec![],
            ports: vec![],
            volumes: vec![],
            binds: vec![],
            owned_default_network: true,
            service_discovery_enabled: false,
            networks: vec![],
            health: HealthPolicy::default(),
        },
        &ExistingSecrets::default(),
        &key,
        &[],
    )
    .unwrap();
    let app_id = Uuid::new_v4();
    let revision = Uuid::new_v4();
    let release_id = Uuid::new_v4();
    let metadata = store
        .create_app(
            app_id,
            "example",
            Uuid::new_v4(),
            Some((revision, &draft)),
            time::OffsetDateTime::now_utc(),
        )
        .unwrap();
    let digest = format!("sha256:{}", "b".repeat(64));
    store
        .publish_v2_release(
            &metadata,
            release_id,
            &ResolvedImage {
                source_image_ref: "registry.example/image:stable".into(),
                logical_registry: "registry.example".into(),
                repository: "image".into(),
                source_tag: "stable".into(),
                source_descriptor_digest: digest.clone(),
                index_digest: None,
                manifest_digest: digest.clone(),
                runnable_image_ref: format!("registry.example/image@{digest}"),
                platform: Platform::canonical("linux", "amd64", None).unwrap(),
                local_image_id: digest.clone(),
            },
            ReleaseTrigger::Manual,
            None,
        )
        .unwrap();
    solodock::app_store::atomic::AtomicWriter::switch_release_link(
        &store.app_directory(app_id),
        "active",
        release_id,
    )
    .unwrap();
    let report = store.scan().unwrap();
    let database_path = root.path().join("state.sqlite3");
    let database = Database::open(&database_path).await.unwrap();
    database.refresh_app_index(&report).await.unwrap();
    database.close().await;
    fs::remove_file(&database_path).unwrap();

    let rebuilt = Database::open(&database_path).await.unwrap();
    rebuilt.refresh_app_index(&report).await.unwrap();
    let indexed = rebuilt
        .indexed_active(&app_id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(indexed.0.as_deref(), Some(release_id.to_string().as_str()));
    assert_eq!(
        indexed.1.as_deref(),
        Some(format!("registry.example/image@{digest}").as_str())
    );
    assert_eq!(rebuilt.audit_count().await.unwrap(), 0);
    assert!(!rebuilt.has_admin().await.unwrap());
}

#[tokio::test]
async fn offline_backup_and_restore_preserve_verified_active_and_pending_links() {
    let fixture = tempdir().unwrap();
    fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let package_root = fixture.path().join("root");
    let state = package_root.join("var/lib/solodock");
    let config_directory = package_root.join("etc/solodock");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&config_directory).unwrap();
    for directory in [&package_root, &state, &config_directory] {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let key = vec![7_u8; 32];
    let bind_root = package_root.join("srv");
    let bind_source = bind_root.join("backup-data");
    fs::create_dir_all(&bind_source).unwrap();
    let secrets = state.join("secrets");
    fs::create_dir(&secrets).unwrap();
    fs::set_permissions(&secrets, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(secrets.join("idempotency.key"), &key).unwrap();
    fs::set_permissions(
        secrets.join("idempotency.key"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let store = AppStore::initialize_managed_relocated(
        state.join("apps"),
        std::path::PathBuf::from("/var/lib/solodock/apps"),
        key.clone(),
        vec![bind_root.clone()],
    )
    .unwrap();
    let draft = normalize_draft(
        DraftInput {
            security_profile: None,
            display_name: "Backup fixture".into(),
            discovery_image_ref: "registry.example/app:stable".into(),
            credential_ref: None,
            auto_deploy_enabled: false,
            auto_deploy_acknowledged: false,
            poll_interval_seconds: 300,
            stop_grace_period_seconds: 10,
            environment: EnvironmentInput::default(),
            files: vec![
                ManagedFileInput {
                    logical_name: "public-config".into(),
                    target_path: "/app/config".into(),
                    sensitive: false,
                    readonly: true,
                    content: ManagedFileContent::Public(PublicFileContent {
                        content: "include=/app/secret".into(),
                    }),
                },
                ManagedFileInput {
                    logical_name: "secret-config".into(),
                    target_path: "/app/secret".into(),
                    sensitive: true,
                    readonly: true,
                    content: ManagedFileContent::Secret(SecretOperation::Replace {
                        value: "restore-secret-canary".into(),
                    }),
                },
            ],
            ports: vec![],
            volumes: vec![],
            binds: vec![BindMountInput {
                source: bind_source.display().to_string(),
                target_path: "/app/backup-data".into(),
                readonly: true,
                acknowledge_non_rollbackable: false,
            }],
            owned_default_network: true,
            service_discovery_enabled: false,
            networks: vec![],
            health: HealthPolicy::default(),
        },
        &ExistingSecrets::default(),
        &key,
        std::slice::from_ref(&bind_root),
    )
    .unwrap();
    let app_id = Uuid::new_v4();
    let revision = Uuid::new_v4();
    let now = time::OffsetDateTime::now_utc();
    let metadata = store
        .create_app(
            app_id,
            "backup",
            Uuid::new_v4(),
            Some((revision, &draft)),
            now,
        )
        .unwrap();
    let resolved = |byte: char| {
        let digest = format!("sha256:{}", byte.to_string().repeat(64));
        ResolvedImage {
            source_image_ref: "registry.example/app:stable".into(),
            logical_registry: "registry.example".into(),
            repository: "app".into(),
            source_tag: "stable".into(),
            source_descriptor_digest: digest.clone(),
            index_digest: None,
            manifest_digest: digest.clone(),
            runnable_image_ref: format!("registry.example/app@{digest}"),
            platform: Platform::canonical("linux", "amd64", None).unwrap(),
            local_image_id: format!("sha256:{}", "f".repeat(64)),
        }
    };
    let active = Uuid::new_v4();
    store
        .publish_v2_release(
            &metadata,
            active,
            &resolved('a'),
            ReleaseTrigger::Manual,
            None,
        )
        .unwrap();
    store.set_pending(app_id, active).unwrap();
    store
        .finalize_active(
            app_id,
            None,
            active,
            DesiredState::Running,
            Uuid::new_v4(),
            now,
        )
        .unwrap();
    let pending = Uuid::new_v4();
    let metadata = store.read_metadata(app_id).unwrap();
    store
        .publish_v2_release(
            &metadata,
            pending,
            &resolved('b'),
            ReleaseTrigger::Poll,
            None,
        )
        .unwrap();
    store.set_pending(app_id, pending).unwrap();
    let report = store.scan_read_only().unwrap();
    assert!(report.issues.is_empty(), "{:?}", report.issues);
    let webhook_secret = SecretValue::new("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8".to_owned());
    let webhook_store = WebhookStore::new(store.clone(), key.clone());
    webhook_store
        .configure(app_id, None, Uuid::new_v4(), &webhook_secret)
        .unwrap();
    let cleanup_operation = Uuid::new_v4();
    let cleanup_temp_name = format!(".solodock-tmp-{}", Uuid::new_v4().simple());
    fs::write(
        store.apps_directory().join(&cleanup_temp_name),
        b"cleanup recovery payload",
    )
    .unwrap();
    fs::set_permissions(
        store.apps_directory().join(&cleanup_temp_name),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let cleanup_artifact = CleanupArtifact::Temporary {
        app_id: None,
        location: CleanupTempLocation::AppsRoot,
        name: cleanup_temp_name,
    };
    let cleanup_plan = CleanupPlan {
        candidates: vec![CleanupCandidate {
            artifact: cleanup_artifact.clone(),
            estimated_logical_bytes: b"cleanup recovery payload".len() as u64,
            release_created_at: None,
            release_record: None,
        }],
        protected: Vec::new(),
        estimated_logical_bytes: b"cleanup recovery payload".len() as u64,
    };
    let cleanup_plan_json = canonical_plan_json(&cleanup_plan).unwrap();
    let cleanup_plan_hash = plan_hash(&cleanup_plan_json);
    let encoded_cleanup_plan_hash = cleanup_plan_hash
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    store
        .prepare_cleanup_tombstone(
            cleanup_operation,
            &cleanup_plan_hash,
            std::slice::from_ref(&cleanup_artifact),
        )
        .unwrap();
    assert_eq!(
        store
            .detach_cleanup_artifact(cleanup_operation, 0, &cleanup_artifact)
            .unwrap(),
        DetachResult::Detached
    );
    let database = Database::open(&state.join("state.sqlite3")).await.unwrap();
    let cleanup_time = solodock::db::format_time(time::OffsetDateTime::now_utc()).unwrap();
    let cleanup_response = serde_json::json!({
        "operation_id": cleanup_operation,
        "plan_hash": encoded_cleanup_plan_hash,
        "status": "completed",
        "items": [{
            "app_id": null,
            "artifact_kind": "temporary",
            "artifact_id": "temporary-1",
            "status": "deleted"
        }],
        "idempotency_replayed": false
    })
    .to_string();
    sqlx::query("INSERT INTO idempotency_records (actor,route,key_hmac,request_hmac,operation_id,status,response_status,response_body,created_at,updated_at) VALUES ('admin','/api/v1/system/storage-cleanup/apply',x'31',x'32',?,'succeeded',200,?,?,?)")
        .bind(cleanup_operation.to_string())
        .bind(cleanup_response)
        .bind(&cleanup_time)
        .bind(&cleanup_time)
        .execute(database.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO storage_cleanup_operations (operation_id,cleanup_kind,plan_hash,plan_json,status,created_at,completed_at) VALUES (?,'artifacts',?,?,'completed',?,?)")
        .bind(cleanup_operation.to_string())
        .bind(&cleanup_plan_hash)
        .bind(&cleanup_plan_json)
        .bind(&cleanup_time)
        .bind(&cleanup_time)
        .execute(database.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO storage_cleanup_items (operation_id,ordinal,artifact_kind,artifact_id,status) VALUES (?,0,'temporary',?,'detached')")
        .bind(cleanup_operation.to_string())
        .bind(cleanup_artifact.public_id())
        .execute(database.pool())
        .await
        .unwrap();
    database.close().await;

    let config = config_directory.join("config.toml");
    fs::write(
        &config,
        format!(
            "schema_version=1\nlisten_address='127.0.0.1:8080'\npublic_origin='https://solodock.example.invalid'\nwebhook_public_origin='https://hooks.example.invalid'\nstate_directory='{}'\nruntime_directory='/run/solodock'\nallowed_bind_roots=['{}']\n",
            "/var/lib/solodock",
            bind_root.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let archive = fixture.path().join("backup.tar");
    let backup = Command::new(manifest.join("packaging/solodock-backup"))
        .current_dir(manifest)
        .args([
            "--root",
            package_root.to_str().unwrap(),
            "--validator",
            env!("CARGO_BIN_EXE_solodock"),
            "--output",
        ])
        .arg(&archive)
        .output()
        .unwrap();
    assert!(
        backup.status.success(),
        "{}",
        String::from_utf8_lossy(&backup.stderr)
    );
    let restored = fixture.path().join("restored");
    let identity_bin = fixture.path().join("identity-bin");
    fs::create_dir(&identity_bin).unwrap();
    fs::set_permissions(&identity_bin, fs::Permissions::from_mode(0o700)).unwrap();
    let invoking_uid = fs::metadata(fixture.path()).unwrap().uid();
    let invoking_gid = fs::metadata(fixture.path()).unwrap().gid();
    // Root-capable CI must prove the same identity drop as the production
    // helper; ordinary developer runs validate the already-non-root path.
    let (uid, gid) = if invoking_uid == 0 {
        (999, 999)
    } else {
        (invoking_uid, invoking_gid)
    };
    let getent = identity_bin.join("getent");
    fs::write(
        &getent,
        format!(
            "#!/bin/sh\ncase \"$1:$2\" in\npasswd:solodock) printf 'solodock:x:{uid}:{gid}::/nonexistent:/usr/sbin/nologin\\n';;\ngroup:{gid}) printf 'solodock:x:{gid}:\\n';;\n*) exit 2;;\nesac\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&getent, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        identity_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    fs::remove_dir(&bind_source).unwrap();
    let rejected = fixture.path().join("missing-bind-restore");
    let failed = Command::new(manifest.join("packaging/solodock-restore"))
        .current_dir(manifest)
        .env("PATH", &path)
        .arg("--archive")
        .arg(&archive)
        .arg("--checksum")
        .arg(format!("{}.sha256", archive.display()))
        .arg("--output")
        .arg(&rejected)
        .args(["--validator", env!("CARGO_BIN_EXE_solodock")])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("restored application state is degraded")
    );
    assert!(!rejected.exists());
    fs::create_dir(&bind_source).unwrap();

    let restore = Command::new(manifest.join("packaging/solodock-restore"))
        .current_dir(manifest)
        .env("PATH", path)
        .args(["--archive"])
        .arg(&archive)
        .args(["--checksum"])
        .arg(format!("{}.sha256", archive.display()))
        .args(["--output"])
        .arg(&restored)
        .args(["--validator", env!("CARGO_BIN_EXE_solodock")])
        .output()
        .unwrap();
    assert!(
        restore.status.success(),
        "{}",
        String::from_utf8_lossy(&restore.stderr)
    );
    assert_eq!(fs::metadata(&restored).unwrap().uid(), uid);
    assert_eq!(fs::metadata(&restored).unwrap().gid(), gid);
    assert_eq!(
        fs::metadata(restored.join("var/lib/solodock"))
            .unwrap()
            .uid(),
        uid
    );
    assert_eq!(
        fs::metadata(restored.join("etc/solodock/config.toml"))
            .unwrap()
            .uid(),
        uid
    );
    let restored_app = restored
        .join("var/lib/solodock/apps")
        .join(app_id.to_string());
    for path in [
        restored_app
            .join("config-revisions")
            .join(revision.to_string())
            .join("files/public/public-config"),
        restored_app
            .join("config-revisions")
            .join(revision.to_string())
            .join("files/secret/secret-config"),
    ] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o444
        );
    }
    assert_eq!(
        fs::read_link(restored_app.join("active")).unwrap(),
        std::path::PathBuf::from(format!("releases/{active}"))
    );
    assert_eq!(
        fs::read_link(restored_app.join("pending")).unwrap(),
        std::path::PathBuf::from(format!("releases/{pending}"))
    );
    let restored_cleanup = restored
        .join("var/lib/solodock/apps/.cleanup-trash")
        .join(cleanup_operation.to_string());
    assert!(restored_cleanup.join("marker.toml").is_file());
    assert!(restored_cleanup.join("payload/0").is_file());
    if invoking_uid != 0 {
        let restored_database = Database::open(&restored.join("var/lib/solodock/state.sqlite3"))
            .await
            .unwrap();
        let restored_store = AppStore::initialize_managed_relocated(
            restored.join("var/lib/solodock/apps"),
            std::path::PathBuf::from("/var/lib/solodock/apps"),
            key.clone(),
            vec![bind_root],
        )
        .unwrap();
        assert_eq!(
            restored_store.cleanup_tombstones().unwrap(),
            vec![cleanup_operation]
        );
        assert_eq!(
            solodock::storage_cleanup::pending_operation_count(
                &restored_store,
                &restored_database,
            )
            .await
            .unwrap(),
            1
        );
        solodock::storage_cleanup::finalize_succeeded(&restored_store, &restored_database)
            .await
            .unwrap();
        assert!(restored_store.cleanup_tombstones().unwrap().is_empty());
        assert_eq!(restored_store.scan().unwrap().valid_apps.len(), 1);
        assert_eq!(
            restored_store.read_release_link(app_id, "active").unwrap(),
            Some(active)
        );
        assert_eq!(
            restored_store.read_release_link(app_id, "pending").unwrap(),
            Some(pending)
        );
        restored_database.close().await;
        let restored_webhook = WebhookStore::new(restored_store, key);
        assert!(
            restored_webhook
                .load_current(app_id)
                .unwrap()
                .secret
                .constant_time_eq(webhook_secret.expose())
        );
    }
}
