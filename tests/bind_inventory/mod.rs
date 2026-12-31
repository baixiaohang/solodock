use super::*;

use solodock::{
    deploy::{DeploymentPhase, DeploymentStatus, DeploymentTrigger},
    docker::models::{DockerNetworkResource, DockerResource},
};
use std::{
    os::unix::fs::symlink,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Default)]
struct BindDocker {
    current: Mutex<Vec<ContainerRecord>>,
    candidate: Mutex<Option<ContainerRecord>>,
    actions: Mutex<Arc<Mutex<Vec<ComposeAction>>>>,
}

impl BindDocker {
    fn observed(&self) -> Vec<ContainerRecord> {
        let actions = self.actions.lock().unwrap();
        let actions = actions.lock().unwrap();
        if actions.contains(&ComposeAction::Remove) {
            return Vec::new();
        }
        let mut records = self.current.lock().unwrap().clone();
        let lifecycle = actions
            .iter()
            .rev()
            .find(|action| matches!(action, ComposeAction::Start | ComposeAction::Stop));
        for record in &mut records {
            if record.labels[PROJECT_LABEL] == "solodock-example" {
                match lifecycle {
                    Some(ComposeAction::Start) => record.status = ContainerStatus::Running,
                    Some(ComposeAction::Stop) => record.status = ContainerStatus::Exited,
                    _ => {}
                }
            }
        }
        if actions.contains(&ComposeAction::DeployCandidate)
            && let Some(candidate) = self.candidate.lock().unwrap().clone()
        {
            records
                .retain(|record| record.labels[PROJECT_LABEL] != candidate.labels[PROJECT_LABEL]);
            records.push(candidate);
        }
        records
    }

    async fn harness(self: &Arc<Self>, puller: Arc<dyn ImagePuller>) -> Harness {
        let harness = Harness::new_with_components(self.clone(), None, Some(puller)).await;
        *self.actions.lock().unwrap() = harness.compose_actions.clone();
        harness
    }
}

#[async_trait]
impl DockerReadApi for BindDocker {
    async fn probe(&self) -> Result<ProbeSnapshot, DockerError> {
        Ok(ProbeSnapshot {
            docker_root_directory: Some("/var/lib/docker".into()),
            ..ready_probe()
        })
    }

    async fn list_managed_containers(&self) -> Result<Vec<ContainerRecord>, DockerError> {
        Ok(self.observed())
    }

    async fn list_compose_app_containers(
        &self,
        project: &str,
    ) -> Result<Vec<ContainerRecord>, DockerError> {
        Ok(self
            .observed()
            .into_iter()
            .filter(|record| record.labels[PROJECT_LABEL] == project)
            .collect())
    }

    async fn inspect_container(&self, id: &str) -> Result<ContainerRecord, DockerError> {
        self.observed()
            .into_iter()
            .find(|record| record.id == id)
            .ok_or_else(|| {
                DockerError::new(solodock::docker::models::DockerErrorKind::ContainerChanged)
            })
    }

    async fn inspect_volume(&self, _: &str) -> Result<Option<DockerResource>, DockerError> {
        Ok(None)
    }

    async fn inspect_network(&self, _: &str) -> Result<Option<DockerNetworkResource>, DockerError> {
        Ok(None)
    }

    async fn events(&self) -> Result<DockerStream<RawDockerEvent>, DockerError> {
        Ok(Box::pin(futures_util::stream::empty()))
    }

    async fn logs(&self, _: &str, _: LogRequest) -> Result<DockerStream<LogChunk>, DockerError> {
        Ok(Box::pin(futures_util::stream::empty()))
    }

    async fn stats(&self, _: &str) -> Result<DockerStream<RawStats>, DockerError> {
        Ok(Box::pin(futures_util::stream::empty()))
    }
}

#[derive(Default)]
struct CountPulls(AtomicUsize);

#[async_trait]
impl ImagePuller for CountPulls {
    async fn pull(
        &self,
        _: Uuid,
        _: &solodock::registry::ResolvedImage,
        _: Option<&solodock::registry::LoadedCredential>,
        _: Vec<Vec<u8>>,
    ) -> Result<(), PullError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn bind(source: &Path, target: &str, readonly: bool) -> Value {
    json!({
        "source": source,
        "target_path": target,
        "readonly": readonly,
        "acknowledge_non_rollbackable": !readonly
    })
}

fn image() -> String {
    format!("registry.example/app@sha256:{}", "a".repeat(64))
}

async fn json_response(response: axum::response::Response, expected: StatusCode) -> Value {
    let (status, body) = body(response).await;
    assert_eq!(status, expected, "{body}");
    serde_json::from_str(&body).unwrap()
}

fn id(value: &Value) -> Uuid {
    value.as_str().unwrap().parse().unwrap()
}

async fn create(h: &Harness, input: &Value) -> (Uuid, Uuid) {
    let response = json_response(
        h.create(Some(&Uuid::new_v4().to_string()), input).await,
        StatusCode::CREATED,
    )
    .await;
    (
        id(&response["app"]["id"]),
        id(&response["app"]["config_revision"]),
    )
}

async fn save(h: &Harness, app: Uuid, revision: Uuid, input: Value, expected: StatusCode) -> Value {
    json_response(
        h.mutate(
            "PUT",
            &format!("/api/v1/apps/{app}/draft"),
            Some(&Uuid::new_v4().to_string()),
            &json!({"expected_revision": revision, "draft": mutable(input)}),
        )
        .await,
        expected,
    )
    .await
}

async fn lifecycle_start(h: &Harness, app: Uuid, expected: StatusCode) -> Value {
    let response = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/apps/{app}/actions/start"))
                .header(header::HOST, "solodock.example.com")
                .header(header::ORIGIN, "https://solodock.example.com")
                .header(header::COOKIE, &h.cookie)
                .header("x-csrf-token", &h.csrf)
                .header("idempotency-key", Uuid::new_v4().to_string())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    json_response(response, expected).await
}

fn assert_clean_scan(h: &Harness, apps: usize) {
    for report in [h.store.scan_read_only().unwrap(), h.store.scan().unwrap()] {
        assert!(report.issues.is_empty(), "{:?}", report.issues);
        assert_eq!(report.valid_apps.len(), apps);
    }
}

fn record(
    h: &Harness,
    app: Uuid,
    release: Uuid,
    marker: char,
    status: ContainerStatus,
) -> ContainerRecord {
    let release = h.store.load_v2_release(app, release).unwrap();
    let mut record = release_container(marker, app, &release);
    let project = h
        .store
        .read_metadata(app)
        .unwrap()
        .resource_names()
        .project_name;
    record.labels.insert(PROJECT_LABEL.into(), project);
    record.status = status;
    record.health = HealthStatus::Healthy;
    record
}

#[tokio::test]
async fn missing_bind_in_each_stored_scope_allows_an_independent_application_to_deploy() {
    for scope in ["draft", "active", "pending", "history"] {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("missing");
        fs::create_dir(&source).unwrap();
        let docker = Arc::new(BindDocker::default());
        let pulls = Arc::new(CountPulls::default());
        let h = docker.harness(pulls.clone()).await;
        h.store
            .replace_allowed_bind_roots(vec![root.path().to_path_buf()]);

        let mut former = draft("former-canary");
        former["slug"] = json!("former");
        former["binds"] = json!([bind(&source, "/data", false)]);
        let (former_id, former_revision) = create(&h, &former).await;
        let release = Uuid::new_v4();
        let mut corrected = former.clone();
        corrected["binds"] = json!([]);
        match scope {
            "draft" => {}
            "pending" => {
                h.publish_pending(former_id, release, &image(), None);
            }
            "active" | "history" => h.publish_active(former_id, release, &image()),
            _ => unreachable!(),
        }
        if scope == "history" {
            save(
                &h,
                former_id,
                former_revision,
                corrected.clone(),
                StatusCode::OK,
            )
            .await;
            h.publish_active(former_id, Uuid::new_v4(), &image());
        }
        if scope == "active" {
            docker.current.lock().unwrap().push(record(
                &h,
                former_id,
                release,
                'a',
                ContainerStatus::Exited,
            ));
        }

        let mut independent = draft("independent-canary");
        independent["health"] = json!({"policy": "healthy"});
        let (app, revision) = create(&h, &independent).await;
        let active = Uuid::new_v4();
        h.publish_active(app, active, &image());
        let previous = record(&h, app, active, 'b', ContainerStatus::Exited);
        let previous_id = previous.id.clone();
        docker.current.lock().unwrap().push(previous);
        fs::remove_dir(&source).unwrap();

        assert_clean_scan(&h, 2);
        if scope == "active" {
            assert_eq!(
                lifecycle_start(&h, former_id, StatusCode::CONFLICT).await["code"],
                "CONFIG_INVALID"
            );
            docker.current.lock().unwrap()[0].status = ContainerStatus::Running;
            assert_eq!(
                lifecycle_start(&h, app, StatusCode::CONFLICT).await["code"],
                "BIND_INVENTORY_INCOMPLETE"
            );
            symlink(root.path(), &source).unwrap();
            assert_eq!(
                lifecycle_start(&h, app, StatusCode::CONFLICT).await["code"],
                "BIND_INVENTORY_INCOMPLETE"
            );
            fs::remove_file(&source).unwrap();
            docker.current.lock().unwrap()[0].status = ContainerStatus::Exited;
        }
        if matches!(scope, "draft" | "active") {
            assert_eq!(
                save(
                    &h,
                    former_id,
                    former_revision,
                    former,
                    StatusCode::UNPROCESSABLE_ENTITY
                )
                .await["code"],
                "CONFIG_INVALID"
            );
        }

        let updated = save(&h, app, revision, independent.clone(), StatusCode::OK).await;
        let revision = id(&updated["app"]["config_revision"]);
        json_response(
            h.mutate(
                "POST",
                &format!("/api/v1/apps/{app}/validate"),
                None,
                &json!({"draft": mutable(independent)}),
            )
            .await,
            StatusCode::OK,
        )
        .await;
        h.compose_actions.lock().unwrap().clear();
        lifecycle_start(&h, app, StatusCode::OK).await;
        assert!(
            h.compose_actions
                .lock()
                .unwrap()
                .contains(&ComposeAction::Start)
        );

        // Resume a verified pending target to exercise the worker without an external registry.
        let pending = Uuid::new_v4();
        h.publish_pending(app, pending, &image(), None);
        *docker.candidate.lock().unwrap() =
            Some(record(&h, app, pending, 'c', ContainerStatus::Running));
        let scheduled = json_response(
            h.mutate(
                "POST",
                &format!("/api/v1/apps/{app}/deployments"),
                Some("bind-independent-deployment"),
                &json!({
                    "expected_draft_revision": revision,
                    "expected_active_release_id": active,
                    "expected_pending_release_id": pending,
                    "expected_actual_release_id": active,
                    "expected_actual_container_id": previous_id,
                    "acknowledge_non_rollbackable_data": true
                }),
            )
            .await,
            StatusCode::ACCEPTED,
        )
        .await;
        let terminal = wait_for_deployment(&h, id(&scheduled["deployment_id"])).await;
        assert_eq!(
            terminal.status,
            DeploymentStatus::Succeeded,
            "{scope}: {terminal:?}"
        );
        assert_eq!(pulls.0.load(Ordering::SeqCst), 1);
        if matches!(scope, "draft" | "active") {
            save(&h, former_id, former_revision, corrected, StatusCode::OK).await;
        }
        assert!(!source.exists());
    }
}

#[tokio::test]
async fn stored_bind_probe_checks_every_row_and_retains_missing_path_conflicts() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("parent");
    let child = parent.join("missing");
    let other = root.path().join("other");
    let nested = other.join("nested");
    let outside = tempfile::tempdir().unwrap();
    let docker = Arc::new(BindDocker::default());
    let mut h = docker.harness(Arc::new(NoopPuller)).await;
    h.store
        .replace_allowed_bind_roots(vec![root.path().to_path_buf()]);

    for reverse in [false, true] {
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&nested).unwrap();
        let dangerous = if reverse { &nested } else { &other };
        let mut input = draft("former-canary");
        input["slug"] = json!(if reverse { "former-two" } else { "former-one" });
        let (first, second) = if reverse {
            (dangerous, &child)
        } else {
            (&child, dangerous)
        };
        input["binds"] = json!([bind(first, "/a", true), bind(second, "/b", true)]);
        let (former, _) = create(&h, &input).await;
        let release = Uuid::new_v4();
        h.publish_active(former, release, &image());
        fs::remove_dir(&child).unwrap();

        let (app, revision) = create(&h, &draft("test-canary")).await;
        let check = |input, expected| save(&h, app, revision, input, expected);
        let mut writer = draft("test-canary");
        writer["binds"] = json!([bind(&parent, "/data", false)]);
        assert_eq!(
            check(writer, StatusCode::UNPROCESSABLE_ENTITY).await["code"],
            "BIND_SOURCE_ANCESTOR_CONFLICT"
        );

        // Test both an ancestor and a leaf, each with existing and dangling targets.
        fs::remove_dir_all(&other).unwrap();
        for destination in [outside.path().to_path_buf(), outside.path().join("missing")] {
            symlink(destination, &other).unwrap();
            assert_eq!(
                check(draft("test-canary"), StatusCode::UNPROCESSABLE_ENTITY).await["issues"][0]["code"],
                "BIND_INVENTORY_INCOMPLETE"
            );
            fs::remove_file(&other).unwrap();
        }
        fs::write(&other, b"not a directory").unwrap();
        assert_eq!(
            check(draft("test-canary"), StatusCode::UNPROCESSABLE_ENTITY).await["issues"][0]["code"],
            "BIND_INVENTORY_INCOMPLETE"
        );
        fs::remove_file(&other).unwrap();
        fs::create_dir_all(&nested).unwrap();
        if reverse {
            fs::set_permissions(&other, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::symlink_metadata(&nested)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
            {
                assert_eq!(
                    check(draft("test-canary"), StatusCode::UNPROCESSABLE_ENTITY).await["issues"]
                        [0]["code"],
                    "BIND_INVENTORY_INCOMPLETE"
                );
            }
            fs::set_permissions(&other, fs::Permissions::from_mode(0o700)).unwrap();
        }
        h.store.replace_allowed_bind_roots(vec![parent.clone()]);
        assert_eq!(
            check(draft("test-canary"), StatusCode::UNPROCESSABLE_ENTITY).await["issues"][0]["code"],
            "BIND_INVENTORY_INCOMPLETE"
        );
        h.store
            .replace_allowed_bind_roots(vec![root.path().to_path_buf()]);

        h.state.observer.supervisor = DockerSupervisor::from_snapshot(ProbeSnapshot {
            docker_root_directory: Some(other.to_string_lossy().into_owned()),
            ..ready_probe()
        });
        h.app = router(h.state.clone());
        assert_eq!(
            save(
                &h,
                app,
                revision,
                draft("test-canary"),
                StatusCode::UNPROCESSABLE_ENTITY
            )
            .await["issues"][0]["code"],
            "BIND_INVENTORY_INCOMPLETE"
        );
        h.state.observer.supervisor = DockerSupervisor::from_snapshot(ready_probe());
        h.app = router(h.state.clone());

        let sibling = parent.join("sibling");
        fs::create_dir(&sibling).unwrap();
        let mut allowed = draft("test-canary");
        allowed["binds"] = json!([
            bind(dangerous, "/same", false),
            bind(&sibling, "/sibling", false)
        ]);
        save(&h, app, revision, allowed, StatusCode::OK).await;

        // Use independent application slugs and artifacts for each row order.
        if !reverse {
            h = docker.harness(Arc::new(NoopPuller)).await;
            h.store
                .replace_allowed_bind_roots(vec![root.path().to_path_buf()]);
            fs::remove_dir(&sibling).unwrap();
        }
    }
}

async fn deletion_preview(h: &Harness, app: Uuid, remove: bool, expected: StatusCode) -> Value {
    json_response(
        h.mutate(
            "POST",
            &format!("/api/v1/apps/{app}/deletion-preview"),
            None,
            &json!({"remove_container": remove}),
        )
        .await,
        expected,
    )
    .await
}

async fn delete(
    h: &Harness,
    app: Uuid,
    preview: &Value,
    remove: bool,
    expected: StatusCode,
) -> Value {
    json_response(h.mutate(
        "DELETE", &format!("/api/v1/apps/{app}"), Some(&Uuid::new_v4().to_string()),
        &json!({
            "confirmation_token": preview["confirmation_token"], "expected_revision": preview["expected_revision"],
            "slug": "example", "remove_container": remove
        }),
    ).await, expected).await
}

#[tokio::test]
async fn deletion_accepts_missing_directories_and_rechecks_token_facts() {
    for (remove, observed) in [(false, false), (false, true), (true, false), (true, true)] {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("missing");
        let kept = root.path().join("kept");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&kept).unwrap();
        fs::write(kept.join("payload"), b"retained data").unwrap();
        let docker = Arc::new(BindDocker::default());
        let h = docker.harness(Arc::new(NoopPuller)).await;
        h.store
            .replace_allowed_bind_roots(vec![root.path().to_path_buf()]);
        let mut input = draft("delete-canary");
        input["binds"] = json!([bind(&source, "/data", false), bind(&kept, "/keep", false)]);
        let (app, _) = create(&h, &input).await;
        let active = Uuid::new_v4();
        h.publish_active(app, active, &image());
        let container = record(&h, app, active, 'a', ContainerStatus::Exited);
        if observed {
            *docker.current.lock().unwrap() = vec![container.clone()];
        }
        let compose_path = h.store.release_compose_path(app, active);
        let compose = fs::read(&compose_path).unwrap();
        fs::remove_dir(&source).unwrap();
        h.compose_actions.lock().unwrap().clear();

        let preview = deletion_preview(&h, app, remove, StatusCode::OK).await;
        let binds = preview["retained"]["binds"].as_array().unwrap();
        for (path, exists) in [(&source, false), (&kept, true)] {
            let fact = binds
                .iter()
                .find(|fact| fact["source"] == json!(path))
                .unwrap();
            assert_eq!(fact["exists"], exists);
            assert_eq!(fact["configured_in"], "active_and_draft");
        }
        fs::create_dir(&source).unwrap();
        assert_eq!(
            delete(&h, app, &preview, remove, StatusCode::CONFLICT).await["code"],
            "DELETION_PREVIEW_STALE"
        );
        let present = deletion_preview(&h, app, remove, StatusCode::OK).await;
        fs::remove_dir(&source).unwrap();
        assert_eq!(
            delete(&h, app, &present, remove, StatusCode::CONFLICT).await["code"],
            "DELETION_PREVIEW_STALE"
        );

        let preview = deletion_preview(&h, app, remove, StatusCode::OK).await;
        let mut replacement = container.clone();
        replacement.id = "b".repeat(64);
        *docker.current.lock().unwrap() = vec![replacement];
        assert_eq!(
            delete(&h, app, &preview, remove, StatusCode::CONFLICT).await["code"],
            "DELETION_PREVIEW_STALE"
        );
        *docker.current.lock().unwrap() = if observed { vec![container] } else { vec![] };

        let preview = deletion_preview(&h, app, remove, StatusCode::OK).await;
        fs::write(&compose_path, b"# changed").unwrap();
        assert_eq!(
            delete(&h, app, &preview, remove, StatusCode::CONFLICT).await["code"],
            "DELETION_PREVIEW_STALE"
        );
        fs::write(&compose_path, &compose).unwrap();

        symlink(root.path(), &source).unwrap();
        assert_eq!(
            deletion_preview(&h, app, remove, StatusCode::CONFLICT).await["code"],
            "BIND_SYMLINK"
        );
        fs::remove_file(&source).unwrap();
        assert!(h.compose_actions.lock().unwrap().is_empty());

        let preview = deletion_preview(&h, app, remove, StatusCode::OK).await;
        let result = delete(&h, app, &preview, remove, StatusCode::OK).await;
        assert_eq!(result["unregistered"], true);
        assert_eq!(result["container_removed"], observed && remove);
        let actions = h.compose_actions.lock().unwrap();
        if observed && remove {
            assert_eq!(*actions, [ComposeAction::Stop, ComposeAction::Remove]);
        } else {
            assert!(actions.is_empty());
        }
        assert!(!h.store.app_directory(app).exists());
        assert!(!source.exists());
        assert_eq!(fs::read(kept.join("payload")).unwrap(), b"retained data");
    }
}

#[tokio::test]
async fn pending_only_container_can_be_unregistered_but_cannot_be_removed() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("missing");
    fs::create_dir(&source).unwrap();
    let docker = Arc::new(BindDocker::default());
    let h = docker.harness(Arc::new(NoopPuller)).await;
    h.store
        .replace_allowed_bind_roots(vec![root.path().to_path_buf()]);
    let mut input = draft("pending-delete-canary");
    input["binds"] = json!([bind(&source, "/data", true)]);
    let (app, _) = create(&h, &input).await;
    let pending = Uuid::new_v4();
    h.publish_pending(app, pending, &image(), None);
    *docker.current.lock().unwrap() = vec![record(&h, app, pending, 'a', ContainerStatus::Exited)];
    fs::remove_dir(&source).unwrap();
    h.compose_actions.lock().unwrap().clear();

    assert_eq!(
        deletion_preview(&h, app, true, StatusCode::CONFLICT).await["code"],
        "APP_CONTAINER_INVALID"
    );
    let preview = deletion_preview(&h, app, false, StatusCode::OK).await;
    delete(&h, app, &preview, false, StatusCode::OK).await;
    assert!(h.compose_actions.lock().unwrap().is_empty());
    assert!(!source.exists());
}

#[tokio::test]
async fn missing_historical_bind_keeps_root_references_and_rejects_rollback_before_effects() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("missing");
    fs::create_dir(&source).unwrap();
    let docker = Arc::new(BindDocker::default());
    let pulls = Arc::new(CountPulls::default());
    let h = docker.harness(pulls.clone()).await;
    let settings = solodock::settings::SettingsStore::new(h.database.clone());
    let initial = settings.load().await.unwrap();
    let configured = json_response(h.mutate(
        "PUT", "/api/v1/settings", Some("historical-bind-configure-root"),
        &json!({"expected_revision": initial.revision, "display_timezone": "UTC", "allowed_bind_roots": [root.path()]}),
    ).await, StatusCode::OK).await;
    let mut input = draft("historical-canary");
    input["binds"] = json!([bind(&source, "/data", true)]);
    let (app, historical_revision) = create(&h, &input).await;
    let historical = Uuid::new_v4();
    h.publish_active(app, historical, &image());
    let historical_deployment = Uuid::new_v4();
    let ledger = &h.state.m4.as_ref().unwrap().ledger;
    ledger
        .create(
            historical_deployment,
            app,
            DeploymentTrigger::Manual,
            historical_revision,
            None,
            None,
            None,
            Uuid::new_v4(),
        )
        .await
        .unwrap();
    ledger
        .transition(
            historical_deployment,
            DeploymentPhase::Resolving,
            DeploymentStatus::Running,
            "started",
            None,
        )
        .await
        .unwrap();
    let digest = format!("sha256:{}", "a".repeat(64));
    ledger
        .resolved(
            historical_deployment,
            historical,
            None,
            "registry.example/app:stable",
            &digest,
            &digest,
            "linux/amd64",
        )
        .await
        .unwrap();
    ledger
        .transition(
            historical_deployment,
            DeploymentPhase::Terminal,
            DeploymentStatus::Succeeded,
            "committed",
            None,
        )
        .await
        .unwrap();

    save(
        &h,
        app,
        historical_revision,
        draft("current-canary"),
        StatusCode::OK,
    )
    .await;
    let active = Uuid::new_v4();
    h.publish_active(app, active, &image());
    let container = record(&h, app, active, 'b', ContainerStatus::Running);
    *docker.current.lock().unwrap() = vec![container.clone()];
    h.compose_actions.lock().unwrap().clear();

    let detail_route = format!("/api/v1/deployments/{historical_deployment}");
    let detail = json_response(
        h.mutate("GET", &detail_route, None, &Value::Null).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(detail["available_actions"], json!(["rollback"]));
    fs::remove_dir(&source).unwrap();
    assert_clean_scan(&h, 1);
    let restore = solodock::app_store::recovery::scan_read_only_relocated(
        &h.apps,
        &h.apps,
        Some(h.store.integrity_key().unwrap()),
        &[root.path().to_path_buf()],
    )
    .unwrap();
    assert_eq!(restore.issues[0].code, "RELEASE_CONFIG_REVISION_INVALID");

    let detail = json_response(
        h.mutate("GET", &detail_route, None, &Value::Null).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(detail["available_actions"], json!([]));
    let proposed = json_response(h.mutate(
        "PUT", "/api/v1/settings", Some("historical-bind-remove-root"),
        &json!({"expected_revision": configured["revision"], "display_timezone": "UTC", "allowed_bind_roots": []}),
    ).await, StatusCode::CONFLICT).await;
    assert_eq!(proposed["code"], "BIND_ROOT_IN_USE");
    assert_eq!(proposed["referenced_by_apps"], json!(["example"]));
    assert_clean_scan(&h, 1);

    let scheduled = json_response(
        h.mutate(
            "POST",
            &format!("{detail_route}/rollback"),
            Some("historical-bind-rollback"),
            &json!({
                "expected_active_release_id": active,
                "expected_pending_release_id": null,
                "expected_actual_release_id": active,
                "expected_actual_container_id": container.id,
                "acknowledge_non_rollbackable_data": true
            }),
        )
        .await,
        StatusCode::ACCEPTED,
    )
    .await;
    let terminal = wait_for_deployment(&h, id(&scheduled["deployment_id"])).await;
    assert_eq!(terminal.status, DeploymentStatus::Failed);
    assert_eq!(
        terminal.error_code.as_deref(),
        Some("ROLLBACK_TARGET_INVALID")
    );
    assert_eq!(h.store.read_release_link(app, "pending").unwrap(), None);
    assert_eq!(pulls.0.load(Ordering::SeqCst), 0);
    assert!(h.compose_actions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn missing_bind_preserves_cleanup_inventory_and_redaction_while_corruption_fails_closed() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("missing");
    fs::create_dir(&source).unwrap();
    let docker = Arc::new(BindDocker::default());
    let mut h = docker.harness(Arc::new(NoopPuller)).await;
    h.state.image_cleanup = Arc::new(app_unregistration::EmptyImages::default());
    h.app = router(h.state.clone());
    h.store
        .replace_allowed_bind_roots(vec![root.path().to_path_buf()]);
    let mut input = draft("missing-bind-app-canary");
    input["binds"] = json!([bind(&source, "/data", true)]);
    input["auto_deploy_enabled"] = json!(true);
    input["auto_deploy_acknowledged"] = json!(true);
    let (app, _) = create(&h, &input).await;
    let active = Uuid::new_v4();
    h.publish_active(app, active, &image());

    let webhook_bytes = [65; 32];
    let webhook_secret = URL_SAFE_NO_PAD.encode(webhook_bytes);
    json_response(
        h.mutate(
            "PUT",
            &format!("/api/v1/apps/{app}/webhook"),
            Some("missing-bind-webhook-config"),
            &json!({"expected_metadata_revision": null, "secret": webhook_secret}),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    let webhook = |counter| {
        let nonce = URL_SAFE_NO_PAD.encode([counter; 16]);
        let time = time::OffsetDateTime::now_utc().unix_timestamp();
        let body = br#"{"event":"registry.push"}"#;
        let message = solodock::webhook::protocol::signing_input(app, body, time, &nonce);
        let mut mac = Hmac::<Sha256>::new_from_slice(&webhook_bytes).unwrap();
        mac.update(message.as_bytes());
        h.app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/hooks/v1/apps/{app}/registry"))
                .header(header::HOST, "hooks.example.com")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-solodock-timestamp", time.to_string())
                .header("x-solodock-nonce", nonce)
                .header(
                    "x-solodock-signature",
                    format!("v1={:x}", mac.finalize().into_bytes()),
                )
                .body(Body::from(body.as_slice()))
                .unwrap(),
        )
    };
    let mut independent = draft("independent-canary");
    independent["slug"] = json!("independent");
    let (other, revision) = create(&h, &independent).await;
    h.publish_active(other, Uuid::new_v4(), &image());
    fs::remove_dir(&source).unwrap();
    assert_clean_scan(&h, 2);
    let verify_redaction = || {
        for canary in [
            b"missing-bind-app-canary".as_slice(),
            webhook_secret.as_bytes(),
        ] {
            assert_ne!(h.state.redactor.redact(canary), canary);
        }
    };

    for corrupt in [false, true] {
        if corrupt {
            fs::write(
                h.store.release_compose_path(app, active),
                b"invalid compose",
            )
            .unwrap();
            // Refresh through Stop because a new draft cannot be saved while the catalog is degraded.
            let request = Request::builder()
                .method("POST")
                .uri(format!("/api/v1/apps/{other}/actions/stop"))
                .header(header::HOST, "solodock.example.com")
                .header(header::ORIGIN, "https://solodock.example.com")
                .header(header::COOKIE, &h.cookie)
                .header("x-csrf-token", &h.csrf)
                .header("idempotency-key", "degraded-catalog-refresh")
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                h.app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::OK
            );
            assert!(!h.store.scan_read_only().unwrap().issues.is_empty());
            assert!(h.catalog.get(app).is_none());
        } else {
            save(&h, other, revision, independent.clone(), StatusCode::OK).await;
        }
        verify_redaction();
        for kind in ["storage", "image"] {
            let result = json_response(
                h.mutate(
                    "POST",
                    &format!("/api/v1/system/{kind}-cleanup/preview"),
                    None,
                    &json!({}),
                )
                .await,
                if corrupt {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::OK
                },
            )
            .await;
            if corrupt {
                assert_eq!(result["code"], "CLEANUP_INVENTORY_INCOMPLETE");
            }
        }
        assert_eq!(
            webhook(if corrupt { 2 } else { 1 }).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
    }
}

#[cfg(feature = "docker-e2e")]
#[tokio::test]
async fn manual_and_poll_deployments_with_missing_active_binds_do_not_report_no_op() {
    use solodock::deploy::{
        ScheduleCommand, ScheduleFacts, ScheduleResult, ScheduledResolvedTarget,
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = listener.local_addr().unwrap();
    let media = "application/vnd.oci.image.manifest.v1+json";
    let config_digest = format!("sha256:{}", "a".repeat(64));
    let manifest = json!({
        "schemaVersion": 2, "mediaType": media, "layers": [],
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config_digest}
    })
    .to_string();
    let digest = format!("sha256:{:x}", Sha256::digest(&manifest));
    let server = tokio::spawn(
        axum::serve(
            listener,
            axum::Router::new().route(
                "/v2/app/manifests/stable",
                axum::routing::get(
                    move || async move { ([(header::CONTENT_TYPE, media)], manifest) },
                ),
            ),
        )
        .into_future(),
    );

    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("missing");
    fs::create_dir(&source).unwrap();
    let docker = Arc::new(BindDocker::default());
    let pulls = Arc::new(CountPulls::default());
    let mut h = docker.harness(pulls.clone()).await;
    let old = h.state.m4.as_ref().unwrap();
    let mut engine = old.engine.clone();
    engine.resolver = RegistryResolver::for_test_http().unwrap();
    h.state.m4 = Some(Arc::new(M4Services {
        credentials: old.credentials.clone(),
        ledger: old.ledger.clone(),
        scheduler: DeploymentScheduler::new(engine.clone()),
        engine,
        poller: old.poller.clone(),
    }));
    h.app = router(h.state.clone());
    h.store
        .replace_allowed_bind_roots(vec![root.path().to_path_buf()]);
    let mut input = draft("missing-active-canary");
    input["binds"] = json!([bind(&source, "/data", true)]);
    input["health"] = json!({"policy": "healthy"});
    input["auto_deploy_enabled"] = json!(true);
    input["auto_deploy_acknowledged"] = json!(true);
    input["discovery_image_ref"] = json!(format!("{registry}/app:stable"));
    let (app, revision) = create(&h, &input).await;
    let active = Uuid::new_v4();
    let metadata = h.store.read_metadata(app).unwrap();
    let target = solodock::registry::ResolvedImage {
        source_image_ref: format!("{registry}/app:stable"),
        logical_registry: registry.to_string(),
        repository: "app".into(),
        source_tag: "stable".into(),
        source_descriptor_digest: digest.clone(),
        index_digest: None,
        manifest_digest: digest.clone(),
        runnable_image_ref: format!("{registry}/app@{digest}"),
        platform: solodock::registry::Platform::canonical("linux", "amd64", None).unwrap(),
        local_image_id: config_digest,
    };
    h.store
        .publish_v2_release(
            &metadata,
            active,
            &target,
            solodock::app_store::releases::ReleaseTrigger::Manual,
            None,
        )
        .unwrap();
    h.store.set_pending(app, active).unwrap();
    h.store.commit_active(app, None, active).unwrap();
    h.catalog.replace(&h.store.scan_read_only().unwrap());
    let container = record(&h, app, active, 'a', ContainerStatus::Running);
    *docker.current.lock().unwrap() = vec![container.clone()];
    h.compose_actions.lock().unwrap().clear();
    fs::remove_dir(&source).unwrap();

    let scheduled = json_response(
        h.mutate(
            "POST",
            &format!("/api/v1/apps/{app}/deployments"),
            Some("manual-missing-active-noop"),
            &json!({
                "expected_draft_revision": revision,
                "expected_active_release_id": active,
                "expected_pending_release_id": null,
                "expected_actual_release_id": active,
                "expected_actual_container_id": container.id,
                "acknowledge_non_rollbackable_data": true
            }),
        )
        .await,
        StatusCode::ACCEPTED,
    )
    .await;
    let terminal = wait_for_deployment(&h, id(&scheduled["deployment_id"])).await;
    assert_eq!(terminal.status, DeploymentStatus::Failed);
    assert_eq!(terminal.error_code.as_deref(), Some("RELEASE_INVALID"));

    let m4 = h.state.m4.as_ref().unwrap();
    let generation =
        solodock::registry::poller::poll_generation(&h.store, &m4.credentials, &metadata).unwrap();
    let polled = m4
        .scheduler
        .schedule(
            h.state.clone(),
            h.state.m3.as_ref().unwrap().clone(),
            ScheduleCommand {
                route: format!("poll/{app}"),
                idempotency_key: "poll-missing-active-noop".into(),
                fingerprint: h.idempotency.fingerprint(b"poll-missing-active-noop"),
                request_id: Uuid::new_v4(),
                app_id: app,
                trigger: DeploymentTrigger::Poll,
                facts: ScheduleFacts {
                    draft_revision: revision,
                    active_release_id: Some(active),
                    pending_release_id: None,
                    actual_release_id: Some(active),
                    actual_container_id: Some(container.id),
                    acknowledge_non_rollbackable_data: true,
                },
                rollback_target: None,
                rollback_of: None,
                scheduled: Some(ScheduledResolvedTarget {
                    image: target,
                    generation,
                    target_key: digest,
                }),
            },
        )
        .await
        .unwrap();
    let ScheduleResult::Scheduled(id) = polled else {
        panic!("expected poll deployment")
    };
    let terminal = wait_for_deployment(&h, id).await;
    assert_eq!(terminal.status, DeploymentStatus::Failed);
    assert_eq!(terminal.error_code.as_deref(), Some("RELEASE_INVALID"));
    assert_eq!(h.store.read_release_link(app, "pending").unwrap(), None);
    assert_eq!(pulls.0.load(Ordering::SeqCst), 0);
    assert!(h.compose_actions.lock().unwrap().is_empty());
    server.abort();
}
