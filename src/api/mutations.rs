use std::{
    collections::BTreeMap,
    path::{Path as FsPath, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json,
    extract::{
        Extension, Path, State,
        rejection::{BytesRejection, JsonRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;
use zeroize::Zeroize;

use super::{AppState, auth::MutationAuthenticated};
use crate::{
    app_store::{AppStore, StoreError, config_revision},
    compose::{
        ComposeAction, ComposeCapability, ComposeInput, ComposeRunner, ComposeStatus, RunContext,
        generate, matches_canonical,
    },
    db::Database,
    docker::{
        AppCatalogEntry,
        models::{ContainerRecord, ContainerStatus},
        ownership::validate_identity,
    },
    domain::{
        BindIdentity, BindSafetySource, BindSourceProbe, ConfigMetadata, DesiredState, DraftInput,
        DraftValidationError, ExistingSecrets, NormalizedDraft, ValidationIssue,
        normalize_draft_with_issues, probe_existing_binds, validate_bind_plan, validate_binds,
        validate_existing_binds, validate_slug,
    },
    error::{ApiError, RequestId},
    mutation::{
        AppMutationCoordinator, ClaimResult, EffectMarker, IdempotencyError, IdempotencyService,
    },
    security::secret::SecretValue,
};

pub struct M3Services {
    pub store: AppStore,
    pub database: Database,
    /// Startup snapshot retained for compatibility with test/service builders.
    /// Runtime validation reads the current SQLite-backed snapshot from `store`.
    pub allowed_bind_roots: Vec<PathBuf>,
    pub runtime_directory: PathBuf,
    pub idempotency: IdempotencyService,
    pub coordinator: AppMutationCoordinator,
    pub compose: Arc<dyn ComposeRunner>,
    pub compose_capability: ComposeCapability,
    pub projection_degraded: Arc<AtomicBool>,
    pub reconcile_notify: Arc<Notify>,
    pub publication_lock: Arc<Mutex<()>>,
}

struct ExactTempDirectory(PathBuf);

impl Drop for ExactTempDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Serialize)]
pub(crate) struct MutationResponse {
    pub(crate) app: AppMutationDetail,
    pub(crate) idempotency_replayed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) projection_warning: Option<&'static str>,
}

#[derive(Serialize)]
pub(crate) struct AppMutationDetail {
    id: Uuid,
    slug: String,
    display_name: String,
    project_name: String,
    config_revision: Option<Uuid>,
    config_sha256: Option<String>,
    desired_state: crate::domain::DesiredState,
    stop_grace_period_seconds: Option<u16>,
    deployment_status: &'static str,
    warnings: Vec<&'static str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateDraftRequest {
    expected_revision: Option<Uuid>,
    draft: DraftInput,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateAppRequest {
    slug: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidateRequest {
    #[serde(default)]
    draft: Option<DraftInput>,
}

pub async fn create(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    MutationAuthenticated(_): MutationAuthenticated,
    payload: Result<Json<CreateAppRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let services = services(&state, request_id)?;
    let Json(input) = payload.map_err(|error| json_error(error, request_id))?;
    validate_slug(&input.slug).map_err(|error| ApiError::domain(error, request_id))?;
    let slug = input.slug;
    let route = "/api/v1/apps";
    let raw_key =
        idempotency_key(&headers).map_err(|error| ApiError::idempotency(error, request_id))?;
    let request_hmac = services.idempotency.fingerprint(
        &serde_json::to_vec(&serde_json::json!({
            "actor": "admin",
            "route": route,
            "slug": slug,
        }))
        .map_err(|_| ApiError::internal(request_id))?,
    );
    let claim = services
        .idempotency
        .claim(route, raw_key, &request_hmac, request_id.0)
        .await
        .map_err(|error| ApiError::idempotency(error, request_id))?;
    if let ClaimResult::Replay { status, body, .. } = claim {
        let _ = refresh(&state, services).await;
        return replay_recorded(status, body);
    }
    let operation_id = match claim {
        ClaimResult::New(id) | ClaimResult::Resume(id) => id,
        ClaimResult::Replay { .. } => unreachable!(),
    };
    let _catalog = services.coordinator.catalog_lock().await;
    if let Ok(existing) = services.store.read_metadata(operation_id)
        && existing.last_operation_id == operation_id
        && existing.draft_revision.is_none()
    {
        let projection_warning = refresh(&state, services).await;
        let response = MutationResponse {
            app: detail(&existing, None),
            idempotency_replayed: false,
            projection_warning,
        };
        return finish_json(
            services,
            route,
            raw_key,
            StatusCode::CREATED,
            &response,
            request_id,
        )
        .await;
    }
    let report = match services.store.scan_read_only() {
        Ok(report) => report,
        Err(_) => return interrupt_internal(services, route, raw_key, request_id).await,
    };
    if report.valid_apps.iter().any(|app| app.slug == slug) {
        return finish_error(
            services,
            route,
            raw_key,
            "APP_SLUG_CONFLICT",
            StatusCode::CONFLICT,
            request_id,
        )
        .await;
    }
    let _app = match services.coordinator.try_app(operation_id) {
        Ok(guard) => guard,
        Err(_) => {
            return finish_error(
                services,
                route,
                raw_key,
                "APP_BUSY",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
    };
    let metadata = match services.store.create_app(
        operation_id,
        &slug,
        operation_id,
        None,
        OffsetDateTime::now_utc(),
    ) {
        Ok(metadata) => metadata,
        Err(StoreError::AppConflict) => {
            let existing = match services.store.read_metadata(operation_id) {
                Ok(existing) => existing,
                Err(_) => {
                    return interrupt_internal(services, route, raw_key, request_id).await;
                }
            };
            if existing.last_operation_id != operation_id {
                return finish_error(
                    services,
                    route,
                    raw_key,
                    "APP_SLUG_CONFLICT",
                    StatusCode::CONFLICT,
                    request_id,
                )
                .await;
            }
            existing
        }
        Err(_) => match services.store.read_metadata(operation_id) {
            Ok(existing)
                if existing.last_operation_id == operation_id
                    && existing.draft_revision.is_none() =>
            {
                if services.store.repair_app_durability(operation_id).is_err() {
                    return interrupt_internal(services, route, raw_key, request_id).await;
                }
                existing
            }
            _ => return interrupt_internal(services, route, raw_key, request_id).await,
        },
    };
    let projection_warning = refresh(&state, services).await;
    let response = MutationResponse {
        app: detail(&metadata, None),
        idempotency_replayed: false,
        projection_warning,
    };
    finish_json(
        services,
        route,
        raw_key,
        StatusCode::CREATED,
        &response,
        request_id,
    )
    .await
}

pub async fn update_draft(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(app_id): Path<Uuid>,
    headers: HeaderMap,
    MutationAuthenticated(_): MutationAuthenticated,
    payload: Result<Json<UpdateDraftRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let services = services(&state, request_id)?;
    let Json(payload) = payload.map_err(|error| json_error(error, request_id))?;
    let route = format!("/api/v1/apps/{app_id}/draft");
    let raw_key =
        idempotency_key(&headers).map_err(|error| ApiError::idempotency(error, request_id))?;
    let mut canonical = serde_json::to_vec(&serde_json::json!({
        "actor":"admin",
        "method":"PUT",
        "route":route,
        "expected_revision":payload.expected_revision,
        "draft":&payload.draft,
    }))
    .map_err(|_| ApiError::internal(request_id))?;
    let request_hmac = services.idempotency.fingerprint(&canonical);
    canonical.zeroize();
    let claim = services
        .idempotency
        .claim(&route, raw_key, &request_hmac, request_id.0)
        .await
        .map_err(|error| ApiError::idempotency(error, request_id))?;
    if let ClaimResult::Replay { status, body, .. } = claim {
        let _ = refresh(&state, services).await;
        return replay_recorded(status, body);
    }
    let operation_id = match claim {
        ClaimResult::New(id) | ClaimResult::Resume(id) => id,
        _ => unreachable!(),
    };
    let _catalog = services.coordinator.catalog_lock().await;
    let _guard = match services.coordinator.try_app(app_id) {
        Ok(guard) => guard,
        Err(_) => {
            return finish_error(
                services,
                &route,
                raw_key,
                "APP_BUSY",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
    };
    let current_metadata = match services.store.read_metadata(app_id) {
        Ok(metadata) => metadata,
        Err(StoreError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return finish_error(
                services,
                &route,
                raw_key,
                "APP_NOT_FOUND",
                StatusCode::NOT_FOUND,
                request_id,
            )
            .await;
        }
        Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
    };
    if !current_metadata.auto_deploy_enabled
        && payload.draft.auto_deploy_enabled
        && !payload.draft.auto_deploy_acknowledged
    {
        return finish_error(
            services,
            &route,
            raw_key,
            "AUTO_DEPLOY_ACK_REQUIRED",
            StatusCode::UNPROCESSABLE_ENTITY,
            request_id,
        )
        .await;
    }
    if current_metadata.last_operation_id == operation_id
        && current_metadata.draft_revision == Some(operation_id)
    {
        let loaded = match load_config(services, app_id, operation_id) {
            Ok(loaded) => loaded,
            Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
        };
        let draft = match loaded.normalize_verified(
            current_metadata.display_name.clone(),
            current_metadata
                .discovery_image_ref
                .clone()
                .ok_or_else(|| ApiError::conflict("APP_UNCONFIGURED", request_id))?,
            current_metadata.credential_ref,
            current_metadata.auto_deploy_enabled,
            current_metadata.poll_interval_seconds,
            &services.idempotency.fingerprint(b"config"),
            &services.store.allowed_bind_roots(),
        ) {
            Ok(draft) => draft,
            _ => return interrupt_internal(services, &route, raw_key, request_id).await,
        };
        let projection_warning = refresh(&state, services).await;
        let response = MutationResponse {
            app: detail(&current_metadata, Some(&draft)),
            idempotency_replayed: false,
            projection_warning,
        };
        return finish_json(
            services,
            &route,
            raw_key,
            StatusCode::OK,
            &response,
            request_id,
        )
        .await;
    }
    match services.store.read_release_link(app_id, "pending") {
        Ok(Some(_)) => {
            return finish_error(
                services,
                &route,
                raw_key,
                "DEPLOYMENT_PENDING",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
        Ok(None) => {}
        Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
    }
    if current_metadata.draft_revision != payload.expected_revision {
        return finish_error(
            services,
            &route,
            raw_key,
            "APP_REVISION_STALE",
            StatusCode::CONFLICT,
            request_id,
        )
        .await;
    }
    let existing = match payload.expected_revision {
        Some(revision) => match load_config(services, app_id, revision) {
            Ok(loaded) => loaded.secrets,
            Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
        },
        None => ExistingSecrets::default(),
    };
    let draft = match normalize_draft_with_issues(
        payload.draft,
        &existing,
        &services.idempotency.fingerprint(b"config"),
        &services.store.allowed_bind_roots(),
    ) {
        Ok(draft) => draft,
        Err(error) => {
            return finish_draft_validation_error(services, &route, raw_key, error, request_id)
                .await;
        }
    };
    validate_registry_credential(&state, &draft, request_id)?;
    if let Err(error) =
        validate_bind_plan_against_stored_apps(&state, services, app_id, &draft.metadata).await
    {
        return finish_draft_validation_error(services, &route, raw_key, error, request_id).await;
    }
    let metadata = match services.store.update_draft(
        app_id,
        payload.expected_revision,
        operation_id,
        operation_id,
        &draft,
        OffsetDateTime::now_utc(),
    ) {
        Ok(metadata) => metadata,
        Err(StoreError::RevisionStale) => {
            return finish_error(
                services,
                &route,
                raw_key,
                "APP_REVISION_STALE",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
        Err(StoreError::ConfigRevisionConflict) => {
            let existing = match services.store.read_metadata(app_id) {
                Ok(existing) => existing,
                Err(_) => {
                    return interrupt_internal(services, &route, raw_key, request_id).await;
                }
            };
            if existing.last_operation_id != operation_id {
                return finish_error(
                    services,
                    &route,
                    raw_key,
                    "APP_REVISION_STALE",
                    StatusCode::CONFLICT,
                    request_id,
                )
                .await;
            }
            existing
        }
        Err(_) => match services.store.read_metadata(app_id) {
            Ok(existing)
                if existing.last_operation_id == operation_id
                    && existing.draft_revision == Some(operation_id) =>
            {
                if services.store.repair_app_durability(app_id).is_err() {
                    return interrupt_internal(services, &route, raw_key, request_id).await;
                }
                existing
            }
            _ => return interrupt_internal(services, &route, raw_key, request_id).await,
        },
    };
    let projection_warning = refresh(&state, services).await;
    let response = MutationResponse {
        app: detail(&metadata, Some(&draft)),
        idempotency_replayed: false,
        projection_warning,
    };
    finish_json(
        services,
        &route,
        raw_key,
        StatusCode::OK,
        &response,
        request_id,
    )
    .await
}

#[derive(Serialize)]
struct ValidateResponse {
    plan: crate::compose::ComposePlan,
    compose_yaml: String,
}

pub async fn validate(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(app_id): Path<Uuid>,
    MutationAuthenticated(_): MutationAuthenticated,
    payload: Result<Json<ValidateRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let services = services(&state, request_id)?;
    let operation_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    if let Some(code) = compose_unready_code(services.compose_capability.current()) {
        return Err(ApiError::compose(code, request_id));
    }
    let app = state
        .observer
        .catalog
        .get(app_id)
        .ok_or_else(|| ApiError::app_not_found(request_id))?;
    let Json(payload) = payload.map_err(|error| json_error(error, request_id))?;
    let loaded = app
        .draft_revision
        .map(|revision| load_config(services, app_id, revision))
        .transpose()
        .map_err(|_| ApiError::internal(request_id))?;
    let input = match (payload.draft, loaded.as_ref()) {
        (Some(input), _) => input,
        (None, Some(loaded)) => current_draft_input(&app, loaded),
        (None, None) => return Err(ApiError::conflict("APP_UNCONFIGURED", request_id)),
    };
    let empty_secrets = ExistingSecrets::default();
    let draft = normalize_draft_with_issues(
        input,
        loaded
            .as_ref()
            .map(|loaded| &loaded.secrets)
            .unwrap_or(&empty_secrets),
        &services.idempotency.fingerprint(b"config"),
        &services.store.allowed_bind_roots(),
    )
    .map_err(|error| ApiError::draft_validation(error, request_id))?;
    validate_registry_credential(&state, &draft, request_id)?;
    validate_bind_plan_against_stored_apps(&state, services, app_id, &draft.metadata)
        .await
        .map_err(|error| ApiError::draft_validation(error, request_id))?;
    let bind_identities = validate_runtime_paths(&state, services, &draft.metadata)
        .await
        .map_err(|code| ApiError::conflict(code, request_id))?;
    let app_container = mutation_container_policy(&state, &app, true)
        .await
        .map_err(|code| ApiError::conflict(code, request_id))?;
    validate_resources(
        &state,
        app_id,
        &draft.metadata,
        app_container
            .as_ref()
            .map(|container| container.id.as_str()),
        request_id,
    )
    .await?;
    for identity in &bind_identities {
        crate::domain::revalidate_bind_identity(identity, &services.store.allowed_bind_roots())
            .map_err(|error| ApiError::domain(error, request_id))?;
    }
    let operation_id = Uuid::new_v4();
    let temp = services
        .runtime_directory
        .join("compose")
        .join(operation_id.to_string());
    crate::security::permissions::ensure_private_directory(&temp)
        .map_err(|_| ApiError::internal(request_id))?;
    let temp_guard = ExactTempDirectory(temp.clone());
    let file = temp.join("compose.yaml");
    let staged = (|| {
        config_revision::publish(&temp, operation_id, &draft)
            .map_err(|_| ApiError::internal(request_id))?;
        let revision_directory = temp.join("config-revisions").join(operation_id.to_string());
        let (runtime_yaml, plan) = generate(
            ComposeInput {
                resource_identity: app.resource_identity(),
                release_id: operation_id,
                image_ref: &draft.discovery_image_ref,
                revision_directory: &revision_directory,
                draft: &draft,
                include_stop_grace_period: true,
            },
            false,
        )
        .map_err(|_| ApiError::internal(request_id))?;
        crate::app_store::atomic::AtomicWriter::write(&file, runtime_yaml.as_bytes(), 0o600)
            .map_err(|_| ApiError::internal(request_id))?;
        Ok::<_, ApiError>((runtime_yaml, plan))
    })();
    let (yaml, plan) = match staged {
        Ok(value) => value,
        Err(error) => return Err(error),
    };
    // Draft secrets are scoped to this validation only. They must not enter
    // the active/draft global provider until a filesystem revision commits.
    for identity in &bind_identities {
        crate::domain::revalidate_bind_identity(identity, &services.store.allowed_bind_roots())
            .map_err(|error| ApiError::domain(error, request_id))?;
    }
    let compose_timeout = operation_deadline
        .checked_duration_since(tokio::time::Instant::now())
        .ok_or_else(|| ApiError::compose("COMPOSE_TIMEOUT", request_id))?;
    let run = services
        .compose
        .run(
            ComposeAction::Validate,
            RunContext {
                project_name: app.project_name,
                project_directory: temp.clone(),
                compose_file: file,
                timeout: compose_timeout,
                stop_grace_period_seconds: draft.stop_grace_period_seconds,
                redaction_patterns: draft.known_secrets(),
            },
        )
        .await;
    run.map_err(|error| ApiError::compose(error.public_code(), request_id))?;
    drop(temp_guard);
    Ok((
        StatusCode::OK,
        Json(ValidateResponse {
            plan,
            compose_yaml: yaml,
        }),
    )
        .into_response())
}

pub(crate) fn services(state: &AppState, request_id: RequestId) -> Result<&M3Services, ApiError> {
    state
        .m3
        .as_deref()
        .ok_or_else(|| ApiError::compose("FEATURE_NOT_AVAILABLE", request_id))
}
fn validate_registry_credential(
    state: &AppState,
    draft: &NormalizedDraft,
    request_id: RequestId,
) -> Result<(), ApiError> {
    let Some(id) = draft.credential_ref else {
        return Ok(());
    };
    let image = crate::registry::ImageReference::parse(&draft.discovery_image_ref)
        .map_err(|_| ApiError::validation(request_id))?;
    let services = state
        .m4
        .as_deref()
        .ok_or_else(|| ApiError::compose("FEATURE_NOT_AVAILABLE", request_id))?;
    let credential = services.credentials.load(id).map_err(|_| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "CREDENTIAL_NOT_FOUND",
            "The registry credential was not found",
            request_id,
        )
    })?;
    if credential.metadata.registry != image.logical_registry {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "REGISTRY_CREDENTIAL_MISMATCH",
            "The registry credential does not match the image registry",
            request_id,
        ));
    }
    Ok(())
}
pub(crate) fn idempotency_key(headers: &HeaderMap) -> Result<&str, IdempotencyError> {
    headers
        .get("idempotency-key")
        .ok_or(IdempotencyError::KeyRequired)?
        .to_str()
        .map_err(|_| IdempotencyError::KeyInvalid)
}
pub(crate) fn detail(
    metadata: &crate::domain::AppMetadata,
    draft: Option<&NormalizedDraft>,
) -> AppMutationDetail {
    AppMutationDetail {
        id: metadata.id,
        slug: metadata.slug.clone(),
        display_name: metadata.display_name.clone(),
        project_name: metadata.resource_names().project_name,
        config_revision: metadata.draft_revision,
        config_sha256: metadata.draft_config_sha256.clone(),
        desired_state: metadata.desired_state,
        stop_grace_period_seconds: draft.map(|value| value.stop_grace_period_seconds),
        deployment_status: if draft.is_some() {
            "DEPLOY_REQUIRED"
        } else {
            "UNCONFIGURED"
        },
        warnings: if draft.is_some_and(|draft| {
            draft.binds.iter().any(|bind| !bind.readonly) || !draft.volumes.is_empty()
        }) {
            vec!["DATA_NOT_ROLLED_BACK"]
        } else {
            vec![]
        },
    }
}
#[derive(Clone, Copy)]
struct PublicationOutcome {
    warning: Option<&'static str>,
    catalog_published: bool,
}

async fn refresh_outcome(state: &AppState, services: &M3Services) -> PublicationOutcome {
    let _publication = services.publication_lock.lock().await;
    let report = match services.store.scan_read_only() {
        Ok(report) => report,
        Err(_) => {
            services.projection_degraded.store(true, Ordering::Release);
            services.reconcile_notify.notify_one();
            return PublicationOutcome {
                warning: Some("FILESYSTEM_RESCAN_FAILED"),
                catalog_published: false,
            };
        }
    };
    let secrets = match collect_secret_inventory(state, services, &report) {
        Ok(values) => values,
        Err(_) => {
            services.projection_degraded.store(true, Ordering::Release);
            services.reconcile_notify.notify_one();
            return PublicationOutcome {
                warning: Some("SECRET_INVENTORY_FAILED"),
                catalog_published: false,
            };
        }
    };
    state.observer.catalog.replace(&report);
    if let Some(m4) = state.m4.as_ref() {
        m4.poller.notify.notify_one();
    }
    // A degraded report may omit an app whose already-running container and
    // log stream still exist. Never remove known patterns until the complete
    // filesystem inventory has been proven readable again.
    if report.issues.is_empty() {
        state.redactor.replace(secrets);
    } else {
        state.redactor.extend(secrets);
    }
    let sqlite_warning = services
        .database
        .refresh_app_index(&report)
        .await
        .err()
        .map(|_| "SQLITE_PROJECTION_DEGRADED");
    let warning = if !report.issues.is_empty() {
        Some("FILESYSTEM_RECOVERY_DEGRADED")
    } else {
        sqlite_warning
    };
    services
        .projection_degraded
        .store(warning.is_some(), Ordering::Release);
    if warning.is_some() {
        services.reconcile_notify.notify_one();
    }
    PublicationOutcome {
        warning,
        catalog_published: true,
    }
}

fn collect_secret_inventory(
    state: &AppState,
    services: &M3Services,
    report: &crate::app_store::recovery::RecoveryReport,
) -> Result<Vec<Vec<u8>>, StoreError> {
    let mut secrets = Vec::new();
    for app in &report.valid_apps {
        let mut revisions = [
            app.draft_revision,
            app.active_config_revision,
            app.pending_config_revision,
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        revisions.sort_unstable();
        revisions.dedup();
        for revision in revisions {
            secrets.extend(load_config(services, app.app_id, revision)?.known_secrets());
        }
    }
    if let Some(m4) = state.m4.as_ref() {
        for metadata in m4.credentials.list()? {
            secrets.push(
                m4.credentials
                    .load(metadata.id)?
                    .secret
                    .expose()
                    .as_bytes()
                    .to_vec(),
            );
        }
    }
    if let Some(webhooks) = state.webhooks.as_ref() {
        secrets.extend(webhooks.store.all_secret_bytes()?);
    }
    Ok(secrets)
}

pub(crate) async fn refresh(state: &AppState, services: &M3Services) -> Option<&'static str> {
    refresh_outcome(state, services).await.warning
}

struct DeletionPublication {
    warning: Option<&'static str>,
    can_finalize: bool,
}

async fn publish_deletion(
    state: &AppState,
    services: &M3Services,
    app_id: Uuid,
) -> DeletionPublication {
    let mut outcome = refresh_outcome(state, services).await;
    let mut can_finalize =
        outcome.catalog_published && state.observer.catalog.get(app_id).is_none();
    if can_finalize
        && let Some(webhooks) = state.webhooks.as_ref()
        && webhooks
            .poll_states
            .remove_app_operational(app_id)
            .await
            .is_err()
    {
        outcome.warning = Some("WEBHOOK_OPERATIONAL_CLEANUP_FAILED");
        can_finalize = false;
        services.projection_degraded.store(true, Ordering::Release);
        services.reconcile_notify.notify_one();
    }
    DeletionPublication {
        warning: outcome.warning,
        can_finalize,
    }
}

async fn finalize_deletion_or_reconcile(
    services: &M3Services,
    app_id: Uuid,
    operation_id: Uuid,
    publication: &DeletionPublication,
) {
    let finalized = publication.can_finalize
        && services
            .idempotency
            .finalize_app_unregistration(&services.store, app_id, operation_id)
            .await
            .is_ok();
    if !finalized {
        // A reconciler may have repaired the projection before the
        // idempotency record reached succeeded. Reassert the work after the
        // response is durable so cleanup cannot be lost in that race.
        services.projection_degraded.store(true, Ordering::Release);
        services.reconcile_notify.notify_one();
    }
}

pub fn start_projection_reconciler(
    state: AppState,
    cancellation: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut gc_interval = tokio::time::interval(Duration::from_secs(60 * 60));
        loop {
            let run_gc = tokio::select! {
                () = cancellation.cancelled() => break,
                () = state.m3.as_ref().expect("M3 services configured").reconcile_notify.notified() => false,
                () = tokio::time::sleep(Duration::from_secs(2)) => false,
                _ = gc_interval.tick() => true,
            };
            let Some(services) = state.m3.as_deref() else {
                break;
            };
            // Finalizers and proof-aware GC mutate or retire the same
            // filesystem dependencies as API mutations. Keep the shared
            // coordinator guard through inventory, candidate selection, and
            // the bounded DELETE commit.
            let _catalog = services.coordinator.catalog_lock().await;
            if let Err(error) =
                crate::storage_cleanup::finalize_succeeded(&services.store, &services.database)
                    .await
            {
                tracing::warn!(error = %error, "storage cleanup finalization remains pending");
                services.projection_degraded.store(true, Ordering::Release);
            }
            if services.projection_degraded.load(Ordering::Acquire) {
                let outcome = refresh_outcome(&state, services).await;
                if outcome.catalog_published {
                    let tombstones = services
                        .idempotency
                        .succeeded_app_tombstones(&services.store)
                        .await;
                    let mut cleanup_ok = true;
                    match tombstones {
                        Ok(tombstones) => {
                            if let Some(webhooks) = state.webhooks.as_deref() {
                                for (app_id, _) in tombstones {
                                    if webhooks
                                        .poll_states
                                        .remove_app_operational(app_id)
                                        .await
                                        .is_err()
                                    {
                                        cleanup_ok = false;
                                        break;
                                    }
                                }
                            }
                        }
                        Err(_) => cleanup_ok = false,
                    }
                    if cleanup_ok
                        && services
                            .idempotency
                            .finalize_succeeded_tombstones(&services.store)
                            .await
                            .is_err()
                    {
                        cleanup_ok = false;
                    }
                    if !cleanup_ok {
                        services.projection_degraded.store(true, Ordering::Release);
                        services.reconcile_notify.notify_one();
                    }
                }
                if let Some(m4) = state.m4.as_deref()
                    && services
                        .idempotency
                        .finalize_succeeded_credential_tombstones(&m4.credentials)
                        .await
                        .is_err()
                {
                    services.projection_degraded.store(true, Ordering::Release);
                    services.reconcile_notify.notify_one();
                }
                if let Some(webhooks) = state.webhooks.as_deref()
                    && services
                        .idempotency
                        .finalize_succeeded_webhook_revisions(&webhooks.store)
                        .await
                        .is_err()
                {
                    services.projection_degraded.store(true, Ordering::Release);
                    services.reconcile_notify.notify_one();
                }
            }
            if run_gc
                && let (Some(m4), Some(webhooks)) = (state.m4.as_deref(), state.webhooks.as_deref())
                && let Err(error) = services
                    .idempotency
                    .gc_with_artifact_inventory(&services.store, &m4.credentials, &webhooks.store)
                    .await
            {
                tracing::warn!(error = %error, "idempotency garbage collection skipped");
            }
        }
    })
}
fn replay(status: u16, body: String) -> Result<Response, ApiError> {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok(response)
}

pub(crate) fn replay_recorded(status: u16, body: String) -> Result<Response, ApiError> {
    let body = match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(mut value) => {
            if let Some(object) = value.as_object_mut() {
                object.insert("idempotency_replayed".into(), serde_json::Value::Bool(true));
            }
            value.to_string()
        }
        Err(_) => body,
    };
    replay(status, body)
}
pub(crate) async fn finish_json<T: Serialize>(
    services: &M3Services,
    route: &str,
    key: &str,
    status: StatusCode,
    value: &T,
    request_id: RequestId,
) -> Result<Response, ApiError> {
    let body = match serde_json::to_string(value) {
        Ok(body) => body,
        Err(_) => {
            let _ = services
                .idempotency
                .mark_interrupted(route, key, request_id.0)
                .await;
            return Err(ApiError::internal(request_id));
        }
    };
    if services
        .idempotency
        .finish(route, key, status.as_u16(), &body, None, request_id.0)
        .await
        .is_err()
    {
        let _ = services
            .idempotency
            .mark_interrupted(route, key, request_id.0)
            .await;
        return Err(ApiError::internal(request_id));
    }
    replay(status.as_u16(), body)
}

pub async fn start(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(app_id): Path<Uuid>,
    headers: HeaderMap,
    MutationAuthenticated(_): MutationAuthenticated,
    body: Result<bytes::Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    require_empty_body(body, request_id)?;
    lifecycle(&state, request_id, app_id, headers, LifecycleAction::Start).await
}
pub async fn stop(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(app_id): Path<Uuid>,
    headers: HeaderMap,
    MutationAuthenticated(_): MutationAuthenticated,
    body: Result<bytes::Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    require_empty_body(body, request_id)?;
    lifecycle(&state, request_id, app_id, headers, LifecycleAction::Stop).await
}
pub async fn restart(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(app_id): Path<Uuid>,
    headers: HeaderMap,
    MutationAuthenticated(_): MutationAuthenticated,
    body: Result<bytes::Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    require_empty_body(body, request_id)?;
    lifecycle(
        &state,
        request_id,
        app_id,
        headers,
        LifecycleAction::Restart,
    )
    .await
}

fn require_empty_body(
    body: Result<bytes::Bytes, BytesRejection>,
    request_id: RequestId,
) -> Result<(), ApiError> {
    let body = body.map_err(|_| {
        ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "REQUEST_BODY_TOO_LARGE",
            "The request body is too large",
            request_id,
        )
    })?;
    if body.is_empty() {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "REQUEST_BODY_TOO_LARGE",
            "The request body is too large",
            request_id,
        ))
    }
}

fn json_error(error: JsonRejection, request_id: RequestId) -> ApiError {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "REQUEST_BODY_TOO_LARGE",
            "The request body is too large",
            request_id,
        )
    } else {
        ApiError::validation(request_id)
    }
}

#[derive(Clone, Copy)]
enum LifecycleAction {
    Start,
    Stop,
    Restart,
}

impl LifecycleAction {
    fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
    fn desired(self) -> Option<DesiredState> {
        match self {
            Self::Start => Some(DesiredState::Running),
            Self::Stop => Some(DesiredState::Stopped),
            Self::Restart => None,
        }
    }
}

#[derive(Serialize)]
struct LifecycleResponse {
    app_id: Uuid,
    action: &'static str,
    desired_state: DesiredState,
    observed_state: &'static str,
    idempotency_replayed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection_warning: Option<&'static str>,
}

struct VerifiedActive {
    app: AppCatalogEntry,
    release_id: Uuid,
    loaded: config_revision::LoadedRevision,
    compose_file: PathBuf,
    bind_identities: Vec<crate::domain::BindIdentity>,
}

fn load_verified_active(
    services: &M3Services,
    app_id: Uuid,
) -> Result<VerifiedActive, &'static str> {
    let mut active = load_verified_active_stored(services, app_id)?;
    active.bind_identities = validate_binds(
        &active.loaded.metadata.binds,
        &services.store.allowed_bind_roots(),
    )
    .map_err(|error| error.public_code())?;
    Ok(active)
}

fn load_verified_active_stored(
    services: &M3Services,
    app_id: Uuid,
) -> Result<VerifiedActive, &'static str> {
    let report = services
        .store
        .scan_read_only()
        .map_err(|_| "FILESYSTEM_RESCAN_FAILED")?;
    let recovered = report
        .valid_apps
        .iter()
        .find(|candidate| candidate.app_id == app_id)
        .ok_or("APP_NOT_FOUND")?;
    let app = AppCatalogEntry::from(recovered);
    if app.draft_revision.is_none() {
        return Err("APP_UNCONFIGURED");
    }
    let release_id = app.active_release_id.ok_or("APP_DEPLOY_REQUIRED")?;
    let revision = app
        .active_config_revision
        .ok_or("ACTIVE_RELEASE_CONFIG_UNKNOWN")?;
    let loaded =
        load_config(services, app_id, revision).map_err(|_| "ACTIVE_RELEASE_CONFIG_UNKNOWN")?;
    verify_active_compose_stored(services, &app, release_id, &loaded)
        .map_err(|_| "ACTIVE_COMPOSE_INVALID")?;
    let compose_file = services
        .store
        .app_directory(app_id)
        .join("releases")
        .join(release_id.to_string())
        .join("compose.yaml");
    Ok(VerifiedActive {
        app,
        release_id,
        loaded,
        compose_file,
        bind_identities: Vec::new(),
    })
}

fn load_verified_pending_for_stop(
    services: &M3Services,
    app_id: Uuid,
) -> Result<VerifiedActive, &'static str> {
    let report = services
        .store
        .scan_read_only()
        .map_err(|_| "FILESYSTEM_RESCAN_FAILED")?;
    let recovered = report
        .valid_apps
        .iter()
        .find(|candidate| candidate.app_id == app_id)
        .ok_or("APP_NOT_FOUND")?;
    let app = AppCatalogEntry::from(recovered);
    if app.draft_revision.is_none() {
        return Err("APP_UNCONFIGURED");
    }
    if app.active_release_id.is_some() {
        return load_verified_active_stored(services, app_id);
    }
    let release_id = app.pending_release_id.ok_or("APP_DEPLOY_REQUIRED")?;
    let release = services
        .store
        .load_v2_release_stored(app_id, release_id)
        .map_err(|_| "PENDING_RELEASE_INVALID")?;
    if app.pending_config_revision != Some(release.config_revision) {
        return Err("PENDING_RELEASE_INVALID");
    }
    let loaded = load_config(services, app_id, release.config_revision)
        .map_err(|_| "PENDING_RELEASE_CONFIG_UNKNOWN")?;
    Ok(VerifiedActive {
        app,
        release_id,
        loaded,
        compose_file: services.store.release_compose_path(app_id, release_id),
        bind_identities: Vec::new(),
    })
}

async fn mutation_container(
    state: &AppState,
    app: &AppCatalogEntry,
) -> Result<Option<ContainerRecord>, &'static str> {
    let candidates = state
        .observer
        .api()
        .list_compose_app_containers(&app.project_name)
        .await
        .map_err(|error| error.public_code())?;
    classify_mutation_candidates(app, candidates)
}

async fn mutation_container_policy(
    state: &AppState,
    app: &AppCatalogEntry,
    allow_pending: bool,
) -> Result<Option<ContainerRecord>, &'static str> {
    if !allow_pending {
        return mutation_container(state, app).await;
    }
    let candidates = state
        .observer
        .api()
        .list_compose_app_containers(&app.project_name)
        .await
        .map_err(|error| error.public_code())?;
    if candidates.len() > 1 {
        return Err("APP_CONTAINER_AMBIGUOUS");
    }
    let Some(container) = candidates.into_iter().next() else {
        return Ok(None);
    };
    let identity = crate::docker::ownership::validate_syntactic_identity(&container.labels, app)
        .ok_or("APP_CONTAINER_INVALID")?;
    if Some(identity.release_id) != app.active_release_id
        && Some(identity.release_id) != app.pending_release_id
    {
        return Err("APP_CONTAINER_INVALID");
    }
    Ok(Some(container))
}

fn classify_mutation_candidates(
    app: &AppCatalogEntry,
    candidates: Vec<ContainerRecord>,
) -> Result<Option<ContainerRecord>, &'static str> {
    if candidates.len() > 1 {
        return Err("APP_CONTAINER_AMBIGUOUS");
    }
    let Some(container) = candidates.into_iter().next() else {
        return Ok(None);
    };
    if validate_identity(&container.labels, app).is_none() {
        return Err("APP_CONTAINER_INVALID");
    }
    Ok(Some(container))
}

pub(crate) async fn validate_runtime_paths(
    state: &AppState,
    services: &M3Services,
    metadata: &crate::domain::ConfigMetadata,
) -> Result<Vec<crate::domain::BindIdentity>, &'static str> {
    let probe = state.observer.supervisor.current().await;
    validate_runtime_paths_for_docker_root(
        services,
        metadata,
        probe.docker_root_directory.as_deref(),
    )
}

fn bind_safety_sources(
    metadata: &ConfigMetadata,
    paths: impl Iterator<Item = PathBuf>,
) -> Vec<BindSafetySource> {
    paths
        .zip(&metadata.binds)
        .map(|(path, bind)| BindSafetySource {
            path,
            readonly: bind.readonly,
        })
        .collect()
}

fn warn_bind_inventory(
    target_app_id: Uuid,
    reason: &'static str,
    offending_app_id: Option<Uuid>,
    issues: &[crate::app_store::recovery::RecoveryIssue],
) -> &'static str {
    let issue_codes = issues
        .iter()
        .take(5)
        .map(|issue| issue.code)
        .collect::<Vec<_>>();
    tracing::warn!(
        %target_app_id,
        reason,
        ?offending_app_id,
        ?issue_codes,
        "Bind inventory could not be verified"
    );
    "BIND_INVENTORY_INCOMPLETE"
}

fn bind_inventory_draft_error() -> DraftValidationError {
    DraftValidationError {
        error: crate::domain::DomainError::ConfigInvalid,
        issues: vec![ValidationIssue {
            path: "binds".into(),
            code: "BIND_INVENTORY_INCOMPLETE",
            message: "Existing application bind inventory could not be verified".into(),
        }],
    }
}

fn bind_draft_error(error: crate::domain::DomainError) -> DraftValidationError {
    let code = error.public_code();
    let message = error.to_string();
    DraftValidationError {
        error,
        issues: vec![ValidationIssue {
            path: "binds".into(),
            code,
            message,
        }],
    }
}

async fn validate_bind_plan_against_stored_apps(
    state: &AppState,
    services: &M3Services,
    target_app_id: Uuid,
    target: &ConfigMetadata,
) -> Result<(), DraftValidationError> {
    let allowed_roots = services.store.allowed_bind_roots();
    let identities = validate_binds(&target.binds, &allowed_roots).map_err(bind_draft_error)?;
    let docker = state.observer.supervisor.current().await;
    let docker_root = docker.docker_root_directory.as_deref();
    validate_docker_root_overlap(
        &allowed_roots,
        identities.iter().map(|identity| identity.path.as_path()),
        docker_root,
    )
    .map_err(bind_draft_error)?;
    let target_sources = bind_safety_sources(target, identities.into_iter().map(|id| id.path));
    let fail = |reason, offending_app_id, issues: &[crate::app_store::recovery::RecoveryIssue]| {
        warn_bind_inventory(target_app_id, reason, offending_app_id, issues);
        bind_inventory_draft_error()
    };
    let report = services
        .store
        .scan_read_only()
        .map_err(|_| fail("stored_scan_failed", None, &[]))?;
    if !report.issues.is_empty() {
        return Err(fail(
            "stored_scan_issues",
            report.issues[0].app_id,
            &report.issues,
        ));
    }
    let mut existing = Vec::new();
    for recovered in report
        .valid_apps
        .iter()
        .filter(|app| app.app_id != target_app_id)
    {
        let offending = Some(recovered.app_id);
        let revisions = std::collections::BTreeSet::from_iter(
            [
                recovered.active_config_revision,
                recovered.pending_config_revision,
            ]
            .into_iter()
            .flatten(),
        );
        for revision in revisions {
            let loaded = load_config(services, recovered.app_id, revision)
                .map_err(|_| fail("stored_config_invalid", offending, &[]))?;
            let probes = probe_existing_binds(&loaded.metadata.binds, &allowed_roots)
                .map_err(|_| fail("stored_bind_probe_failed", offending, &[]))?;
            validate_docker_root_overlap(
                &allowed_roots,
                probes.iter().map(BindSourceProbe::path),
                docker_root,
            )
            .map_err(|_| fail("stored_docker_root_overlap", offending, &[]))?;
            existing.extend(bind_safety_sources(
                &loaded.metadata,
                probes.iter().map(|probe| probe.path().to_path_buf()),
            ));
        }
    }
    validate_bind_plan(&target_sources, &existing).map_err(bind_draft_error)
}

pub(crate) async fn validate_bind_plan_against_live_apps(
    state: &AppState,
    services: &M3Services,
    target_app_id: Uuid,
    target: &ConfigMetadata,
) -> Result<(), &'static str> {
    let allowed_roots = services.store.allowed_bind_roots();
    let identities =
        validate_binds(&target.binds, &allowed_roots).map_err(|error| error.public_code())?;
    let target_sources = bind_safety_sources(target, identities.into_iter().map(|id| id.path));
    let fail = |reason, offending_app_id, issues: &[crate::app_store::recovery::RecoveryIssue]| {
        warn_bind_inventory(target_app_id, reason, offending_app_id, issues)
    };
    let report = services
        .store
        .scan_read_only()
        .map_err(|_| fail("live_scan_failed", None, &[]))?;
    if !report.issues.is_empty() {
        return Err(fail(
            "live_scan_issues",
            report.issues[0].app_id,
            &report.issues,
        ));
    }
    let mut existing = Vec::new();
    for recovered in report
        .valid_apps
        .iter()
        .filter(|app| app.app_id != target_app_id)
    {
        let app = AppCatalogEntry::from(recovered);
        let offending = Some(recovered.app_id);
        let Some(container) = mutation_container_policy(state, &app, true)
            .await
            .map_err(|_| fail("live_container_unverified", offending, &[]))?
        else {
            continue;
        };
        if container.status == ContainerStatus::Exited {
            continue;
        }
        let release_id =
            crate::docker::ownership::validate_syntactic_identity(&container.labels, &app)
                .ok_or_else(|| fail("live_container_identity_invalid", offending, &[]))?
                .release_id;
        let revision = if recovered.active_release_id == Some(release_id) {
            recovered.active_config_revision
        } else if recovered.pending_release_id == Some(release_id) {
            recovered.pending_config_revision
        } else {
            None
        }
        .ok_or_else(|| fail("live_config_reference_missing", offending, &[]))?;
        let loaded = load_config(services, recovered.app_id, revision)
            .map_err(|_| fail("live_config_invalid", offending, &[]))?;
        let identities = validate_existing_binds(&loaded.metadata.binds, &allowed_roots)
            .map_err(|_| fail("live_bind_invalid", offending, &[]))?;
        existing.extend(bind_safety_sources(
            &loaded.metadata,
            identities.into_iter().map(|id| id.path),
        ));
    }
    validate_bind_plan(&target_sources, &existing).map_err(|error| error.public_code())
}

pub(crate) fn validate_runtime_paths_for_docker_root(
    services: &M3Services,
    metadata: &ConfigMetadata,
    docker_root: Option<&str>,
) -> Result<Vec<BindIdentity>, &'static str> {
    let allowed_bind_roots = services.store.allowed_bind_roots();
    let identities = validate_binds(&metadata.binds, &allowed_bind_roots)
        .map_err(|error| error.public_code())?;
    validate_docker_root_overlap(
        &allowed_bind_roots,
        identities.iter().map(|identity| identity.path.as_path()),
        docker_root,
    )
    .map_err(|error| error.public_code())?;
    Ok(identities)
}

fn probe_runtime_paths(
    services: &M3Services,
    metadata: &ConfigMetadata,
    docker_root: Option<&str>,
) -> Result<Vec<BindSourceProbe>, &'static str> {
    let allowed_bind_roots = services.store.allowed_bind_roots();
    let probes = probe_existing_binds(&metadata.binds, &allowed_bind_roots)
        .map_err(|error| error.public_code())?;
    validate_docker_root_overlap(
        &allowed_bind_roots,
        probes.iter().map(BindSourceProbe::path),
        docker_root,
    )
    .map_err(|error| error.public_code())?;
    let sources = bind_safety_sources(
        metadata,
        probes.iter().map(|probe| probe.path().to_path_buf()),
    );
    validate_bind_plan(&sources, &[]).map_err(|error| error.public_code())?;
    Ok(probes)
}

fn validate_docker_root_overlap<'a>(
    allowed_roots: &[PathBuf],
    mut sources: impl Iterator<Item = &'a FsPath>,
    docker_root: Option<&str>,
) -> Result<(), crate::domain::DomainError> {
    if let Some(root) = docker_root.map(FsPath::new)
        && (allowed_roots
            .iter()
            .any(|allowed| paths_overlap(allowed, root))
            || sources.any(|source| paths_overlap(source, root)))
    {
        return Err(crate::domain::DomainError::BindRootSensitive);
    }
    Ok(())
}

fn paths_overlap(left: &std::path::Path, right: &std::path::Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

async fn lifecycle(
    state: &AppState,
    request_id: RequestId,
    app_id: Uuid,
    headers: HeaderMap,
    action: LifecycleAction,
) -> Result<Response, ApiError> {
    let services = services(state, request_id)?;
    let route = format!("/api/v1/apps/{app_id}/actions/{}", action.name());
    let raw_key =
        idempotency_key(&headers).map_err(|error| ApiError::idempotency(error, request_id))?;
    let request_hmac = services
        .idempotency
        .fingerprint(format!("admin\nPOST\n{route}").as_bytes());
    let claim = services
        .idempotency
        .claim(&route, raw_key, &request_hmac, request_id.0)
        .await
        .map_err(|error| ApiError::idempotency(error, request_id))?;
    if let ClaimResult::Replay { status, body, .. } = claim {
        let _ = refresh(state, services).await;
        return replay_recorded(status, body);
    }
    let (operation_id, resumed) = match claim {
        ClaimResult::New(id) => (id, false),
        ClaimResult::Resume(id) => (id, true),
        _ => unreachable!(),
    };
    let _app_guard = match services.coordinator.try_app(app_id) {
        Ok(guard) => guard,
        Err(_) => {
            return finish_error(
                services,
                &route,
                raw_key,
                "APP_BUSY",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
    };
    let verified = match if matches!(action, LifecycleAction::Stop) {
        load_verified_active_stored(services, app_id)
    } else {
        load_verified_active(services, app_id)
    } {
        Ok(value) => value,
        Err("APP_DEPLOY_REQUIRED") if matches!(action, LifecycleAction::Stop) => {
            match load_verified_pending_for_stop(services, app_id) {
                Ok(value) => value,
                Err(code) => {
                    return finish_error(
                        services,
                        &route,
                        raw_key,
                        code,
                        mutation_status(code),
                        request_id,
                    )
                    .await;
                }
            }
        }
        Err(code) => {
            return finish_error(
                services,
                &route,
                raw_key,
                code,
                mutation_status(code),
                request_id,
            )
            .await;
        }
    };
    let app = verified.app.clone();
    if app.pending_release_id.is_some() && !matches!(action, LifecycleAction::Stop) {
        return finish_error(
            services,
            &route,
            raw_key,
            "DEPLOYMENT_PENDING",
            StatusCode::CONFLICT,
            request_id,
        )
        .await;
    }
    let active_release = verified.release_id;
    let active_metadata = verified.loaded.metadata.clone();
    let operation_deadline = tokio::time::Instant::now()
        + Duration::from_secs((u64::from(active_metadata.stop_grace_period_seconds) + 30).max(60));
    if !matches!(action, LifecycleAction::Stop)
        && let Err(code) = validate_runtime_paths(state, services, &active_metadata).await
    {
        return finish_error(
            services,
            &route,
            raw_key,
            code,
            mutation_status(code),
            request_id,
        )
        .await;
    }
    if !matches!(action, LifecycleAction::Stop)
        && let Err(code) =
            validate_bind_plan_against_live_apps(state, services, app_id, &active_metadata).await
    {
        return finish_error(
            services,
            &route,
            raw_key,
            code,
            mutation_status(code),
            request_id,
        )
        .await;
    }
    let allow_pending = matches!(action, LifecycleAction::Stop);
    let current = mutation_container_policy(state, &app, allow_pending).await;
    let expected_container_id = current
        .as_ref()
        .ok()
        .and_then(|value| value.as_ref())
        .map(|container| container.id.clone());
    let expected_started_at = current
        .as_ref()
        .ok()
        .and_then(|value| value.as_ref())
        .and_then(|container| container.started_at.clone());
    if let Err(error) = validate_lifecycle_resources(
        state,
        app_id,
        &active_metadata,
        expected_container_id.as_deref(),
        action,
        request_id,
    )
    .await
    {
        let (code, status) = error.code_and_status();
        return finish_error(services, &route, raw_key, code, status, request_id).await;
    }
    let (mut compose_action, observed) = match (action, current) {
        (LifecycleAction::Start, Ok(Some(container)))
            if container.status == ContainerStatus::Running =>
        {
            (None, "running")
        }
        (LifecycleAction::Start, Ok(Some(_))) => (Some(ComposeAction::Start), "running"),
        (LifecycleAction::Start, Ok(None)) => (Some(ComposeAction::Recreate), "running"),
        (LifecycleAction::Stop, Ok(None)) => (None, "missing"),
        (LifecycleAction::Stop, Ok(Some(container)))
            if container.status == ContainerStatus::Exited =>
        {
            (None, "stopped")
        }
        (LifecycleAction::Stop, Ok(Some(_))) => (Some(ComposeAction::Stop), "stopped"),
        (LifecycleAction::Restart, Ok(Some(_))) => (Some(ComposeAction::Stop), "running"),
        (LifecycleAction::Restart, Ok(None)) => {
            return finish_error(
                services,
                &route,
                raw_key,
                "APP_CONTAINER_NOT_FOUND",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
        (_, Err(code)) => {
            return finish_error(
                services,
                &route,
                raw_key,
                code,
                mutation_status(code),
                request_id,
            )
            .await;
        }
    };
    let previous_metadata = match services.store.read_metadata(app_id) {
        Ok(metadata) => metadata,
        Err(_) => {
            return finish_error(
                services,
                &route,
                raw_key,
                "INTERNAL_ERROR",
                StatusCode::INTERNAL_SERVER_ERROR,
                request_id,
            )
            .await;
        }
    };
    let effect_marker = match services.idempotency.effect_marker(&route, raw_key).await {
        Ok(marker) => marker,
        Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
    };
    if resumed && let Some(marker) = &effect_marker {
        let observed = mutation_container_policy(state, &app, allow_pending).await;
        let observed_ref = observed.as_ref().ok().and_then(|value| value.as_ref());
        if effect_completed(action, marker, observed_ref) {
            compose_action = None;
        } else if marker.phase == "started" && observation_matches_marker(marker, observed_ref) {
            // The durable pre-effect observation still matches exactly, so a
            // process crash happened before the Compose effect became visible.
        } else if partial_recreate_can_continue(action, marker, observed_ref) {
            // A previous `up` created this exact active container but did not
            // reach Running before its result became unknown. Continue by
            // starting the same durable full ID; never issue a second create.
            compose_action = Some(ComposeAction::Start);
        } else {
            return finish_error(
                services,
                &route,
                raw_key,
                "CONTAINER_CHANGED",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
    }
    let desired_state = action.desired().unwrap_or(previous_metadata.desired_state);
    let metadata = match services.store.set_desired_state(
        app_id,
        desired_state,
        operation_id,
        OffsetDateTime::now_utc(),
    ) {
        Ok(metadata) => metadata,
        Err(_) => match services.store.read_metadata(app_id) {
            Ok(existing)
                if existing.last_operation_id == operation_id
                    && existing.desired_state == desired_state =>
            {
                if services.store.repair_app_durability(app_id).is_err() {
                    return interrupt_internal(services, &route, raw_key, request_id).await;
                }
                existing
            }
            _ => return interrupt_internal(services, &route, raw_key, request_id).await,
        },
    };
    // The filesystem intent is already authoritative even if a later Docker
    // preflight/effect fails. Publish it now or wake the reconciler.
    let _ = refresh(state, services).await;
    if let Some(compose_action) = compose_action {
        if let Some(code) = compose_unready_code(services.compose_capability.current()) {
            return finish_error(
                services,
                &route,
                raw_key,
                code,
                StatusCode::SERVICE_UNAVAILABLE,
                request_id,
            )
            .await;
        }
        let _compose_guard = match services.coordinator.try_compose() {
            Ok(guard) => guard,
            Err(_) => {
                return finish_error(
                    services,
                    &route,
                    raw_key,
                    "APP_BUSY",
                    StatusCode::CONFLICT,
                    request_id,
                )
                .await;
            }
        };
        if let Err(error) = validate_lifecycle_resources(
            state,
            app_id,
            &active_metadata,
            expected_container_id.as_deref(),
            action,
            request_id,
        )
        .await
        {
            let (code, status) = error.code_and_status();
            return finish_error(services, &route, raw_key, code, status, request_id).await;
        }
        if !matches!(action, LifecycleAction::Stop) && active_metadata.service_discovery_enabled {
            let docker = state.observer.api();
            let allowed = expected_container_id
                .as_deref()
                .into_iter()
                .collect::<Vec<_>>();
            if let Err(error) = crate::docker::platform_network::ensure_for_app(
                docker.as_ref(),
                &app.slug,
                &allowed,
            )
            .await
            {
                return finish_error(
                    services,
                    &route,
                    raw_key,
                    error.public_code(),
                    StatusCode::CONFLICT,
                    request_id,
                )
                .await;
            }
        }
        let identity_still_matches = match mutation_container_policy(state, &app, allow_pending)
            .await
        {
            Ok(Some(container)) => expected_container_id.as_deref() == Some(container.id.as_str()),
            Ok(None) => expected_container_id.is_none(),
            Err(_) => false,
        };
        if !identity_still_matches {
            return finish_error(
                services,
                &route,
                raw_key,
                "CONTAINER_CHANGED",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
        if effect_marker.is_none()
            && services
                .idempotency
                .mark_effect_started(
                    &route,
                    raw_key,
                    expected_container_id.as_deref(),
                    expected_started_at.as_deref(),
                )
                .await
                .is_err()
        {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        // Re-read the filesystem fact and every Compose project candidate
        // after the durable marker. Bind identity is deliberately the final
        // operation before spawning the CLI.
        let final_verified =
            if app.active_release_id.is_none() && matches!(action, LifecycleAction::Stop) {
                load_verified_pending_for_stop(services, app_id)
            } else if matches!(action, LifecycleAction::Stop) {
                load_verified_active_stored(services, app_id)
            } else {
                load_verified_active(services, app_id)
            };
        let final_active = match final_verified {
            Ok(value) if value.release_id == active_release => value,
            _ => return interrupt_internal(services, &route, raw_key, request_id).await,
        };
        let final_container =
            match mutation_container_policy(state, &final_active.app, allow_pending).await {
                Ok(value) => value,
                Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
            };
        if final_container.as_ref().map(|value| value.id.as_str())
            != expected_container_id.as_deref()
        {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        if validate_lifecycle_resources(
            state,
            app_id,
            &final_active.loaded.metadata,
            final_container
                .as_ref()
                .map(|container| container.id.as_str()),
            action,
            request_id,
        )
        .await
        .is_err()
        {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        if !matches!(action, LifecycleAction::Stop)
            && validate_bind_plan_against_live_apps(
                state,
                services,
                app_id,
                &final_active.loaded.metadata,
            )
            .await
            .is_err()
        {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        for identity in &final_active.bind_identities {
            if crate::domain::revalidate_bind_identity(
                identity,
                &services.store.allowed_bind_roots(),
            )
            .is_err()
            {
                return interrupt_internal(services, &route, raw_key, request_id).await;
            }
        }
        let compose_timeout =
            match operation_deadline.checked_duration_since(tokio::time::Instant::now()) {
                Some(timeout) => timeout,
                None => {
                    return finish_error(
                        services,
                        &route,
                        raw_key,
                        "COMPOSE_TIMEOUT",
                        StatusCode::SERVICE_UNAVAILABLE,
                        request_id,
                    )
                    .await;
                }
            };
        let context = RunContext {
            project_name: final_active.app.project_name.clone(),
            project_directory: services.store.app_directory(app_id),
            compose_file: final_active.compose_file,
            timeout: compose_timeout,
            stop_grace_period_seconds: final_active.loaded.metadata.stop_grace_period_seconds,
            redaction_patterns: Vec::new(),
        };
        let effect = if matches!(action, LifecycleAction::Restart) {
            match services
                .compose
                .run(ComposeAction::Stop, context.clone())
                .await
            {
                Ok(_) => {
                    let stopped = mutation_container_policy(state, &final_active.app, false).await;
                    let stopped_matches = matches!(
                        stopped,
                        Ok(Some(ref container))
                            if Some(container.id.as_str()) == expected_container_id.as_deref()
                                && container.status == ContainerStatus::Exited
                    );
                    if !stopped_matches {
                        return interrupt_internal(services, &route, raw_key, request_id).await;
                    }
                    if final_active.bind_identities.iter().any(|identity| {
                        crate::domain::revalidate_bind_identity(
                            identity,
                            &services.store.allowed_bind_roots(),
                        )
                        .is_err()
                    }) {
                        return finish_error(
                            services,
                            &route,
                            raw_key,
                            "BIND_CHANGED",
                            mutation_status("BIND_CHANGED"),
                            request_id,
                        )
                        .await;
                    }
                    let fresh = match load_verified_active(services, app_id) {
                        Ok(value) if value.release_id == active_release => value,
                        Err(code) if post_stop_bind_error(code).is_some() => {
                            let code = post_stop_bind_error(code).expect("matched bind error");
                            return finish_error(
                                services,
                                &route,
                                raw_key,
                                code,
                                mutation_status(code),
                                request_id,
                            )
                            .await;
                        }
                        _ => {
                            return interrupt_internal(services, &route, raw_key, request_id).await;
                        }
                    };
                    if fresh.bind_identities != final_active.bind_identities {
                        return finish_error(
                            services,
                            &route,
                            raw_key,
                            "BIND_CHANGED",
                            mutation_status("BIND_CHANGED"),
                            request_id,
                        )
                        .await;
                    }
                    for identity in &fresh.bind_identities {
                        if crate::domain::revalidate_bind_identity(
                            identity,
                            &services.store.allowed_bind_roots(),
                        )
                        .is_err()
                        {
                            return finish_error(
                                services,
                                &route,
                                raw_key,
                                "BIND_CHANGED",
                                mutation_status("BIND_CHANGED"),
                                request_id,
                            )
                            .await;
                        }
                    }
                    if let Err(code) = validate_bind_plan_against_live_apps(
                        state,
                        services,
                        app_id,
                        &fresh.loaded.metadata,
                    )
                    .await
                    {
                        return finish_error(
                            services,
                            &route,
                            raw_key,
                            code,
                            mutation_status(code),
                            request_id,
                        )
                        .await;
                    }
                    services.compose.run(ComposeAction::Start, context).await
                }
                Err(error) => Err(error),
            }
        } else {
            services.compose.run(compose_action, context).await
        };
        if let Err(error) = effect {
            let _ = error;
            if expected_container_id.is_none()
                && let Ok(Some(container)) =
                    mutation_container_policy(state, &final_active.app, allow_pending).await
            {
                let _ = services
                    .idempotency
                    .mark_effect_observed(&route, raw_key, &container.id)
                    .await;
            }
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        let final_container = mutation_container_policy(state, &app, allow_pending).await;
        let final_state_matches = match (compose_action, action, final_container.as_ref()) {
            (ComposeAction::Recreate, LifecycleAction::Start, Ok(Some(container))) => {
                expected_container_id.is_none() && container.status == ContainerStatus::Running
            }
            (_, LifecycleAction::Start, Ok(Some(container))) => {
                expected_container_id.as_deref() == Some(container.id.as_str())
                    && container.status == ContainerStatus::Running
            }
            (_, LifecycleAction::Restart, Ok(Some(container))) => {
                expected_container_id.as_deref() == Some(container.id.as_str())
                    && container.status == ContainerStatus::Running
                    && container.started_at != expected_started_at
            }
            (_, LifecycleAction::Stop, Ok(Some(container))) => {
                expected_container_id.as_deref() == Some(container.id.as_str())
                    && container.status == ContainerStatus::Exited
            }
            _ => false,
        };
        if !final_state_matches {
            if expected_container_id.is_none()
                && let Ok(Some(container)) = &final_container
            {
                let _ = services
                    .idempotency
                    .mark_effect_observed(&route, raw_key, &container.id)
                    .await;
            }
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        if expected_container_id.is_none()
            && let Ok(Some(container)) = &final_container
            && services
                .idempotency
                .mark_effect_observed(&route, raw_key, &container.id)
                .await
                .is_err()
        {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        if services
            .idempotency
            .mark_effect_completed(&route, raw_key)
            .await
            .is_err()
        {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
    }
    let projection_warning = refresh(state, services).await;
    let response = LifecycleResponse {
        app_id,
        action: action.name(),
        desired_state: metadata.desired_state,
        observed_state: observed,
        idempotency_replayed: false,
        projection_warning,
    };
    finish_json(
        services,
        &route,
        raw_key,
        StatusCode::OK,
        &response,
        request_id,
    )
    .await
}

fn observation_matches_marker(
    marker: &EffectMarker,
    observed: Option<&crate::docker::models::ContainerRecord>,
) -> bool {
    match (marker.pre_container_id.as_deref(), observed) {
        (None, None) => true,
        (Some(expected), Some(container)) => {
            container.id == expected && container.started_at == marker.pre_started_at
        }
        _ => false,
    }
}

fn effect_completed(
    action: LifecycleAction,
    marker: &EffectMarker,
    observed: Option<&crate::docker::models::ContainerRecord>,
) -> bool {
    let final_state = match action {
        LifecycleAction::Start | LifecycleAction::Restart => Some(ContainerStatus::Running),
        LifecycleAction::Stop => Some(ContainerStatus::Exited),
    };
    match (marker.pre_container_id.as_deref(), observed) {
        (None, Some(container)) if matches!(action, LifecycleAction::Start) => {
            container.status == ContainerStatus::Running
                && marker
                    .post_container_id
                    .as_deref()
                    .is_none_or(|expected| expected == container.id)
        }
        (Some(expected), Some(container)) if container.id == expected => {
            container.status == final_state.unwrap()
                && (!matches!(action, LifecycleAction::Restart)
                    || container.started_at != marker.pre_started_at)
        }
        _ => false,
    }
}

fn partial_recreate_can_continue(
    action: LifecycleAction,
    marker: &EffectMarker,
    observed: Option<&crate::docker::models::ContainerRecord>,
) -> bool {
    if !matches!(action, LifecycleAction::Start)
        || marker.phase != "started"
        || marker.pre_container_id.is_some()
    {
        return false;
    }
    let Some(observed) = observed else {
        return false;
    };
    marker
        .post_container_id
        .as_deref()
        .is_none_or(|expected| expected == observed.id)
}

fn mutation_status(code: &str) -> StatusCode {
    match code {
        "APP_NOT_FOUND" => StatusCode::NOT_FOUND,
        "BIND_INVALID"
        | "BIND_DISABLED"
        | "BIND_OUTSIDE_ALLOWED_ROOT"
        | "BIND_SYMLINK"
        | "BIND_CHANGED"
        | "BIND_ROOT_SENSITIVE"
        | "BIND_SOURCE_ANCESTOR_CONFLICT" => StatusCode::UNPROCESSABLE_ENTITY,
        "DOCKER_UNAVAILABLE"
        | "DOCKER_PERMISSION_DENIED"
        | "DOCKER_API_INCOMPATIBLE"
        | "DOCKER_OBSERVATION_FAILED"
        | "DOCKER_TIMEOUT"
        | "COMPOSE_UNAVAILABLE"
        | "COMPOSE_PERMISSION_DENIED"
        | "COMPOSE_INCOMPATIBLE"
        | "COMPOSE_TIMEOUT" => StatusCode::SERVICE_UNAVAILABLE,
        "FILESYSTEM_RESCAN_FAILED" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::CONFLICT,
    }
}

fn post_stop_bind_error(code: &'static str) -> Option<&'static str> {
    match code {
        "BIND_SOURCE_ANCESTOR_CONFLICT" => Some(code),
        "BIND_INVALID"
        | "BIND_DISABLED"
        | "BIND_OUTSIDE_ALLOWED_ROOT"
        | "BIND_SYMLINK"
        | "BIND_CHANGED" => Some("BIND_CHANGED"),
        _ => None,
    }
}

pub(crate) async fn finish_error(
    services: &M3Services,
    route: &str,
    key: &str,
    code: &'static str,
    status: StatusCode,
    request_id: RequestId,
) -> Result<Response, ApiError> {
    let body = serde_json::json!({"code":code,"message":"The operation could not be completed","request_id":request_id.0}).to_string();
    if services
        .idempotency
        .finish(route, key, status.as_u16(), &body, Some(code), request_id.0)
        .await
        .is_err()
    {
        let _ = services
            .idempotency
            .mark_interrupted(route, key, request_id.0)
            .await;
        return Err(ApiError::internal(request_id));
    }
    replay(status.as_u16(), body)
}

async fn finish_draft_validation_error(
    services: &M3Services,
    route: &str,
    key: &str,
    error: DraftValidationError,
    request_id: RequestId,
) -> Result<Response, ApiError> {
    let code = error.error.public_code();
    let body = serde_json::json!({
        "code": code,
        "message": "The application configuration is invalid",
        "request_id": request_id.0,
        "issues": error.issues,
    })
    .to_string();
    if services
        .idempotency
        .finish(
            route,
            key,
            StatusCode::UNPROCESSABLE_ENTITY.as_u16(),
            &body,
            Some(code),
            request_id.0,
        )
        .await
        .is_err()
    {
        let _ = services
            .idempotency
            .mark_interrupted(route, key, request_id.0)
            .await;
        return Err(ApiError::internal(request_id));
    }
    replay(StatusCode::UNPROCESSABLE_ENTITY.as_u16(), body)
}

pub(crate) async fn interrupt_internal(
    services: &M3Services,
    route: &str,
    key: &str,
    request_id: RequestId,
) -> Result<Response, ApiError> {
    let _ = services
        .idempotency
        .mark_interrupted(route, key, request_id.0)
        .await;
    Err(ApiError::internal(request_id))
}

async fn cancel_and_join_app_streams(
    state: &AppState,
    app_id: Uuid,
) -> Option<crate::api::streams::AppDeletionBarrier> {
    let barrier = state.stream_gate.begin_app_deletion(app_id);
    if !barrier.wait(Duration::from_secs(5)).await {
        return None;
    }
    if !state
        .stats
        .cancel_app_and_wait(app_id, Duration::from_secs(5))
        .await
    {
        return None;
    }
    Some(barrier)
}
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct DeletionPreviewRequest {
    remove_container: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RetainedResources {
    containers: Vec<String>,
    owned_volumes: Vec<RetainedNamedResource>,
    external_volumes: Vec<RetainedNamedResource>,
    binds: Vec<RetainedBind>,
    networks: Vec<RetainedNetwork>,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum RetainedNetworkKind {
    OwnedDefault,
    Platform,
    External,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RetainedNetwork {
    name: String,
    bridge_name: Option<String>,
    kind: RetainedNetworkKind,
    aliases: Vec<String>,
    configured_in: String,
    exists: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RetainedNamedResource {
    name: String,
    configured_in: String,
    exists: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RetainedBind {
    source: String,
    readonly: bool,
    configured_in: String,
    exists: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RetainedManagedFile {
    logical_name: String,
    configured_in: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DeletionFacts {
    app_id: Uuid,
    slug: String,
    expected_revision: Option<Uuid>,
    project_name: String,
    active_release_id: Option<Uuid>,
    active_config_revision: Option<Uuid>,
    pending_release_id: Option<Uuid>,
    pending_config_revision: Option<Uuid>,
    remove_container: bool,
    container_ids: Vec<String>,
    managed_files: Vec<RetainedManagedFile>,
    retained: RetainedResources,
    orphan_warning: bool,
    webhook_configured: bool,
}

struct DeletionSnapshot {
    app: AppCatalogEntry,
    facts: DeletionFacts,
    container: Option<ContainerRecord>,
}

#[derive(Serialize)]
struct DeletionPreviewResponse {
    #[serde(flatten)]
    facts: DeletionFacts,
    confirmation_token: String,
    expires_at: String,
}

pub async fn deletion_preview(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(app_id): Path<Uuid>,
    MutationAuthenticated(authenticated): MutationAuthenticated,
    payload: Result<Json<DeletionPreviewRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let services = services(&state, request_id)?;
    let Json(payload) = payload.map_err(|error| json_error(error, request_id))?;
    let _catalog = services.coordinator.catalog_lock().await;
    let _app = services
        .coordinator
        .try_app(app_id)
        .map_err(|_| ApiError::conflict("APP_BUSY", request_id))?;
    let snapshot = canonical_deletion_snapshot(&state, services, app_id, payload.remove_container)
        .await
        .map_err(|code| deletion_error(code, request_id))?;
    let facts_json =
        serde_json::to_string(&snapshot.facts).map_err(|_| ApiError::internal(request_id))?;
    let preview_hash = Sha256::digest(facts_json.as_bytes()).to_vec();
    let token = SecretValue::random().map_err(|_| ApiError::internal(request_id))?;
    let token_hash = token.sha256();
    let now = OffsetDateTime::now_utc();
    let expires = now + time::Duration::minutes(5);
    sqlx::query("INSERT INTO deletion_previews (token_hash,session_id,app_id,slug,revision_id,preview_hash,preview_json,remove_container,container_ids_json,expires_at,created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)")
        .bind(token_hash.as_slice())
        .bind(&authenticated.session.id)
        .bind(app_id.to_string())
        .bind(&snapshot.facts.slug)
        .bind(
            snapshot
                .facts
                .expected_revision
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unconfigured".to_owned()),
        )
        .bind(preview_hash)
        .bind(&facts_json)
        .bind(payload.remove_container)
        .bind(serde_json::to_string(&snapshot.facts.container_ids).expect("IDs serialize"))
        .bind(crate::db::format_time(expires).map_err(|_| ApiError::internal(request_id))?)
        .bind(crate::db::format_time(now).map_err(|_| ApiError::internal(request_id))?)
        .execute(services.database.pool())
        .await
        .map_err(|_| ApiError::internal(request_id))?;
    Ok((
        StatusCode::OK,
        Json(DeletionPreviewResponse {
            facts: snapshot.facts,
            confirmation_token: token.expose().to_owned(),
            expires_at: crate::db::format_time(expires).expect("valid time"),
        }),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteRequest {
    confirmation_token: SecretValue,
    slug: String,
    expected_revision: Option<Uuid>,
    #[serde(default)]
    remove_container: bool,
}

#[derive(Serialize)]
struct DeleteResponse {
    app_id: Uuid,
    unregistered: bool,
    container_removed: bool,
    retained: RetainedResources,
    orphan_warning: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection_warning: Option<&'static str>,
    idempotency_replayed: bool,
}

pub async fn delete_app(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Path(app_id): Path<Uuid>,
    headers: HeaderMap,
    MutationAuthenticated(authenticated): MutationAuthenticated,
    payload: Result<Json<DeleteRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    use sqlx::Row;

    let services = services(&state, request_id)?;
    let Json(payload) = payload.map_err(|error| json_error(error, request_id))?;
    let route = format!("/api/v1/apps/{app_id}");
    let raw_key =
        idempotency_key(&headers).map_err(|error| ApiError::idempotency(error, request_id))?;
    let canonical = serde_json::json!({"actor":"admin","method":"DELETE","route":route,"slug":payload.slug,"revision":payload.expected_revision,"remove_container":payload.remove_container,"token_hmac":services.idempotency.fingerprint(payload.confirmation_token.expose().as_bytes())});
    let request_hmac = services
        .idempotency
        .fingerprint(&serde_json::to_vec(&canonical).map_err(|_| ApiError::internal(request_id))?);
    let claim = services
        .idempotency
        .claim(&route, raw_key, &request_hmac, request_id.0)
        .await
        .map_err(|error| ApiError::idempotency(error, request_id))?;
    if let ClaimResult::Replay {
        operation_id,
        status,
        body,
    } = claim
    {
        let _catalog = services.coordinator.catalog_lock().await;
        match services
            .idempotency
            .succeeded_app_tombstones(&services.store)
            .await
        {
            Ok(pending) if pending.contains(&(app_id, operation_id)) => {
                let publication = publish_deletion(&state, services, app_id).await;
                finalize_deletion_or_reconcile(services, app_id, operation_id, &publication).await;
            }
            Ok(_) => {
                let _ = refresh(&state, services).await;
            }
            Err(_) => {
                let _ = refresh(&state, services).await;
                // Catalog refresh does not inspect trash. Preserve recovery
                // work when its separate proof inventory remains unreadable.
                services.projection_degraded.store(true, Ordering::Release);
                services.reconcile_notify.notify_one();
            }
        }
        return replay_recorded(status, body);
    }
    let (operation_id, resumed) = match claim {
        ClaimResult::New(id) => (id, false),
        ClaimResult::Resume(id) => (id, true),
        ClaimResult::Replay { .. } => unreachable!(),
    };
    let _catalog = services.coordinator.catalog_lock().await;
    let _guard = match services.coordinator.try_app(app_id) {
        Ok(guard) => guard,
        Err(_) => {
            return finish_error(
                services,
                &route,
                raw_key,
                "APP_BUSY",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
    };
    let cleanup_in_progress: i64 = match sqlx::query_scalar(
        "SELECT COUNT(*) FROM storage_cleanup_items i JOIN storage_cleanup_operations o ON o.operation_id=i.operation_id WHERE i.app_id=? AND o.status IN ('planned','running')",
    )
    .bind(app_id.to_string())
    .fetch_one(services.database.pool())
    .await
    {
        Ok(count) => count,
        Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
    };
    if cleanup_in_progress != 0 {
        return finish_error(
            services,
            &route,
            raw_key,
            "APP_BUSY",
            StatusCode::CONFLICT,
            request_id,
        )
        .await;
    }
    let token_hash = payload.confirmation_token.sha256().to_vec();
    let row = match sqlx::query("SELECT session_id,slug,revision_id,preview_hash,preview_json,remove_container,container_ids_json,expires_at,consumed_at FROM deletion_previews WHERE token_hash=? AND app_id=?")
        .bind(&token_hash)
        .bind(app_id.to_string())
        .fetch_optional(services.database.pool())
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return finish_error(services, &route, raw_key, "DELETION_PREVIEW_INVALID", StatusCode::CONFLICT, request_id).await;
        }
        Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
    };
    let preview_session: String = row.get(0);
    let preview_slug: String = row.get(1);
    let preview_revision: String = row.get(2);
    let preview_hash: Vec<u8> = row.get(3);
    let preview_json: String = row.get(4);
    let preview_facts: DeletionFacts = match serde_json::from_str(&preview_json) {
        Ok(facts) => facts,
        Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
    };
    if Sha256::digest(preview_json.as_bytes()).as_slice() != preview_hash.as_slice() {
        return interrupt_internal(services, &route, raw_key, request_id).await;
    }
    let preview_remove: bool = row.get(5);
    let expected_ids: Vec<String> = match serde_json::from_str(row.get(6)) {
        Ok(ids) => ids,
        Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
    };
    let expires = match crate::db::parse_time(row.get(7)) {
        Ok(expires) => expires,
        Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
    };
    let consumed_at: Option<String> = row.get(8);
    if preview_session != authenticated.session.id
        || preview_slug != payload.slug
        || preview_revision
            != payload
                .expected_revision
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unconfigured".to_owned())
        || preview_remove != payload.remove_container
        || preview_facts.app_id != app_id
        || preview_facts.slug != preview_slug
        || preview_facts.expected_revision != payload.expected_revision
        || preview_facts.remove_container != preview_remove
        || preview_facts.container_ids != expected_ids
    {
        return finish_error(
            services,
            &route,
            raw_key,
            "DELETION_PREVIEW_INVALID",
            StatusCode::CONFLICT,
            request_id,
        )
        .await;
    }
    let app_directory_exists = std::fs::symlink_metadata(services.store.app_directory(app_id))
        .map(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
        .unwrap_or(false);
    if resumed && !app_directory_exists {
        if consumed_at.is_none() {
            return finish_error(
                services,
                &route,
                raw_key,
                "DELETION_PREVIEW_INVALID",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
        let metadata = match services.store.read_tombstone_metadata(app_id, operation_id) {
            Ok(metadata) => metadata,
            Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
        };
        if metadata.slug != payload.slug || metadata.draft_revision != payload.expected_revision {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        let Some(stream_barrier) = cancel_and_join_app_streams(&state, app_id).await else {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        };
        stream_barrier.commit();
        let publication = publish_deletion(&state, services, app_id).await;
        let response = DeleteResponse {
            app_id,
            unregistered: true,
            container_removed: payload.remove_container && !expected_ids.is_empty(),
            retained: preview_facts.retained.clone(),
            orphan_warning: !payload.remove_container,
            projection_warning: publication.warning,
            idempotency_replayed: false,
        };
        let response = finish_json(
            services,
            &route,
            raw_key,
            StatusCode::OK,
            &response,
            request_id,
        )
        .await?;
        finalize_deletion_or_reconcile(services, app_id, operation_id, &publication).await;
        return Ok(response);
    }
    if !app_directory_exists {
        return finish_error(
            services,
            &route,
            raw_key,
            "APP_NOT_FOUND",
            StatusCode::NOT_FOUND,
            request_id,
        )
        .await;
    }
    if consumed_at.is_some() && !resumed {
        return finish_error(
            services,
            &route,
            raw_key,
            "DELETION_PREVIEW_INVALID",
            StatusCode::CONFLICT,
            request_id,
        )
        .await;
    }
    if consumed_at.is_none() && expires <= OffsetDateTime::now_utc() {
        return finish_error(
            services,
            &route,
            raw_key,
            "DELETION_PREVIEW_EXPIRED",
            StatusCode::CONFLICT,
            request_id,
        )
        .await;
    }
    let snapshot =
        match canonical_deletion_snapshot(&state, services, app_id, payload.remove_container).await
        {
            Ok(snapshot) => snapshot,
            Err(_) => {
                return finish_error(
                    services,
                    &route,
                    raw_key,
                    "DELETION_PREVIEW_STALE",
                    StatusCode::CONFLICT,
                    request_id,
                )
                .await;
            }
        };
    let current_ids = snapshot.facts.container_ids.clone();
    let current_container = snapshot.container.clone();
    let removal_already_applied = resumed
        && consumed_at.is_some()
        && payload.remove_container
        && current_ids.is_empty()
        && !expected_ids.is_empty();
    if !deletion_facts_match(
        &snapshot.facts,
        &preview_hash,
        removal_already_applied.then_some(expected_ids.as_slice()),
    ) {
        return finish_error(
            services,
            &route,
            raw_key,
            "DELETION_PREVIEW_STALE",
            StatusCode::CONFLICT,
            request_id,
        )
        .await;
    }
    if consumed_at.is_none() {
        let consumed = match crate::db::format_time(OffsetDateTime::now_utc()) {
            Ok(consumed) => consumed,
            Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
        };
        let updated = match sqlx::query(
            "UPDATE deletion_previews SET consumed_at=? WHERE token_hash=? AND consumed_at IS NULL",
        )
        .bind(consumed)
        .bind(&token_hash)
        .execute(services.database.pool())
        .await
        {
            Ok(result) => result.rows_affected(),
            Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
        };
        if updated != 1 {
            return finish_error(
                services,
                &route,
                raw_key,
                "DELETION_PREVIEW_INVALID",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
    }
    let retained = preview_facts.retained.clone();
    if payload.remove_container && !current_ids.is_empty() && !removal_already_applied {
        let active = match load_verified_active_stored(services, app_id) {
            Ok(value) => value,
            Err(code) => {
                return finish_error(
                    services,
                    &route,
                    raw_key,
                    code,
                    mutation_status(code),
                    request_id,
                )
                .await;
            }
        };
        if let Err(code) =
            recheck_deletion_bind_facts(&state, services, &active.loaded.metadata, &retained.binds)
                .await
        {
            return finish_error(
                services,
                &route,
                raw_key,
                code,
                mutation_status(code),
                request_id,
            )
            .await;
        }
        let operation_deadline = tokio::time::Instant::now()
            + Duration::from_secs(
                (u64::from(active.loaded.metadata.stop_grace_period_seconds) + 30).max(60),
            );
        let _compose = match services.coordinator.try_compose() {
            Ok(guard) => guard,
            Err(_) => {
                return finish_error(
                    services,
                    &route,
                    raw_key,
                    "APP_BUSY",
                    StatusCode::CONFLICT,
                    request_id,
                )
                .await;
            }
        };
        if let Some(code) = compose_unready_code(services.compose_capability.current()) {
            return finish_error(
                services,
                &route,
                raw_key,
                code,
                StatusCode::SERVICE_UNAVAILABLE,
                request_id,
            )
            .await;
        }
        let unchanged = mutation_container(&state, &active.app)
            .await
            .ok()
            .flatten()
            .is_some_and(|container| current_ids.as_slice() == [container.id]);
        if !unchanged {
            return finish_error(
                services,
                &route,
                raw_key,
                "DELETION_PREVIEW_STALE",
                StatusCode::CONFLICT,
                request_id,
            )
            .await;
        }
        let delete_effect_marker =
            load_delete_effect_marker(&services.idempotency, &route, raw_key, request_id).await?;
        if delete_effect_marker.is_none()
            && services
                .idempotency
                .mark_effect_started(
                    &route,
                    raw_key,
                    current_container.as_ref().map(|value| value.id.as_str()),
                    current_container
                        .as_ref()
                        .and_then(|value| value.started_at.as_deref()),
                )
                .await
                .is_err()
        {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        let final_active = match load_verified_active_stored(services, app_id) {
            Ok(value) if value.release_id == active.release_id => value,
            _ => return interrupt_internal(services, &route, raw_key, request_id).await,
        };
        if recheck_deletion_bind_facts(
            &state,
            services,
            &final_active.loaded.metadata,
            &retained.binds,
        )
        .await
        .is_err()
        {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        let final_container = match mutation_container(&state, &final_active.app).await {
            Ok(Some(container)) if current_ids.as_slice() == [container.id.as_str()] => container,
            _ => return interrupt_internal(services, &route, raw_key, request_id).await,
        };
        if current_container
            .as_ref()
            .map(|container| container.id.as_str())
            != Some(final_container.id.as_str())
        {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        let compose_timeout =
            match operation_deadline.checked_duration_since(tokio::time::Instant::now()) {
                Some(timeout) => timeout,
                None => {
                    return finish_error(
                        services,
                        &route,
                        raw_key,
                        "COMPOSE_TIMEOUT",
                        StatusCode::SERVICE_UNAVAILABLE,
                        request_id,
                    )
                    .await;
                }
            };
        let remove_context = RunContext {
            project_name: final_active.app.project_name,
            project_directory: services.store.app_directory(app_id),
            compose_file: final_active.compose_file,
            timeout: compose_timeout,
            stop_grace_period_seconds: final_active.loaded.metadata.stop_grace_period_seconds,
            redaction_patterns: Vec::new(),
        };
        let stop_result = services
            .compose
            .run(ComposeAction::Stop, remove_context.clone())
            .await;
        let remove_result = if stop_result.is_ok() {
            services
                .compose
                .run(ComposeAction::Remove, remove_context)
                .await
        } else {
            stop_result
        };
        if let Err(error) = remove_result {
            let _ = error;
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        if !matches!(mutation_container(&state, &active.app).await, Ok(None)) {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
        if services
            .idempotency
            .mark_effect_completed(&route, raw_key)
            .await
            .is_err()
        {
            return interrupt_internal(services, &route, raw_key, request_id).await;
        }
    }
    let Some(stream_barrier) = cancel_and_join_app_streams(&state, app_id).await else {
        return interrupt_internal(services, &route, raw_key, request_id).await;
    };
    // The token binds an exact full-ID set. Recheck immediately before the
    // filesystem tombstone because a replacement could appear while stream
    // producers were joining.
    let final_snapshot =
        match canonical_deletion_snapshot(&state, services, app_id, payload.remove_container).await
        {
            Ok(snapshot) => snapshot,
            Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
        };
    let final_ids = final_snapshot.facts.container_ids.clone();
    let expected_final = if payload.remove_container {
        Vec::new()
    } else {
        expected_ids.clone()
    };
    if final_ids != expected_final
        || !deletion_facts_match(
            &final_snapshot.facts,
            &preview_hash,
            (payload.remove_container && !expected_ids.is_empty())
                .then_some(expected_ids.as_slice()),
        )
    {
        return interrupt_internal(services, &route, raw_key, request_id).await;
    }
    // Resource inventory is asynchronous. Enumerate the complete Compose
    // project one final time after it, then perform no more Docker I/O before
    // the synchronous filesystem tombstone.
    let final_observed =
        match mutation_container_policy(&state, &final_snapshot.app, !payload.remove_container)
            .await
        {
            Ok(container) => container,
            Err(_) => return interrupt_internal(services, &route, raw_key, request_id).await,
        };
    let final_observed_ids = final_observed
        .map(|container| vec![container.id])
        .unwrap_or_default();
    if final_observed_ids != expected_final {
        return interrupt_internal(services, &route, raw_key, request_id).await;
    }
    if services.store.tombstone(app_id, operation_id).is_err() {
        // rename may already be visible even when a parent-directory fsync
        // fails. Keep the cancellation generation sealed and let the same
        // idempotent operation publish/finalize that exact tombstone.
        if services
            .store
            .read_tombstone_metadata(app_id, operation_id)
            .is_ok()
        {
            stream_barrier.commit();
        }
        return interrupt_internal(services, &route, raw_key, request_id).await;
    }
    stream_barrier.commit();
    let publication = publish_deletion(&state, services, app_id).await;
    let response = DeleteResponse {
        app_id,
        unregistered: true,
        container_removed: payload.remove_container && !expected_ids.is_empty(),
        retained,
        orphan_warning: !payload.remove_container,
        projection_warning: publication.warning,
        idempotency_replayed: false,
    };
    let response = finish_json(
        services,
        &route,
        raw_key,
        StatusCode::OK,
        &response,
        request_id,
    )
    .await?;
    finalize_deletion_or_reconcile(services, app_id, operation_id, &publication).await;
    Ok(response)
}

async fn load_delete_effect_marker(
    idempotency: &IdempotencyService,
    route: &str,
    key: &str,
    request_id: RequestId,
) -> Result<Option<EffectMarker>, ApiError> {
    match idempotency.effect_marker(route, key).await {
        Ok(marker) => Ok(marker),
        Err(_) => {
            let _ = idempotency.mark_interrupted(route, key, request_id.0).await;
            Err(ApiError::internal(request_id))
        }
    }
}

fn verify_active_compose_stored(
    services: &M3Services,
    app: &crate::docker::AppCatalogEntry,
    release_id: Uuid,
    loaded: &config_revision::LoadedRevision,
) -> Result<(), ()> {
    let image = app.active_image_ref.as_deref().ok_or(())?;
    crate::domain::validate_runnable_image(image).map_err(|_| ())?;
    let revision = app.active_config_revision.ok_or(())?;
    if app.active_config_sha256.as_deref() != Some(loaded.metadata.config_sha256.as_str()) {
        return Err(());
    }
    let release = services
        .store
        .load_v2_release_stored(app.id, release_id)
        .map_err(|_| ())?;
    let draft = loaded
        .normalize_verified_stored(
            app.display_name.clone(),
            release.source_image_ref.clone(),
            release.credential_ref,
            app.auto_deploy_enabled,
            app.poll_interval_seconds,
            &services.idempotency.fingerprint(b"config"),
            &services.store.allowed_bind_roots(),
        )
        .map_err(|_| ())?;
    let revision_directory = services
        .store
        .app_directory(app.id)
        .join("config-revisions")
        .join(revision.to_string());
    let compose_file = services
        .store
        .app_directory(app.id)
        .join("releases")
        .join(release_id.to_string())
        .join("compose.yaml");
    crate::security::permissions::check_private(&compose_file, false).map_err(|_| ())?;
    let actual = std::fs::read(compose_file).map_err(|_| ())?;
    matches_canonical(
        ComposeInput {
            resource_identity: app.resource_identity(),
            release_id,
            image_ref: image,
            revision_directory: &revision_directory,
            draft: &draft,
            include_stop_grace_period: release.compose_schema_version >= 3,
        },
        true,
        release.compose_schema_version,
        &release.compose_sha256,
        &actual,
    )
    .map_err(|_| ())?
    .then_some(())
    .ok_or(())
}

fn compose_unready_code(status: ComposeStatus) -> Option<&'static str> {
    match status {
        ComposeStatus::Ready => None,
        ComposeStatus::Incompatible => Some("COMPOSE_INCOMPATIBLE"),
        ComposeStatus::PermissionDenied => Some("COMPOSE_PERMISSION_DENIED"),
        ComposeStatus::Starting | ComposeStatus::Unavailable => Some("COMPOSE_UNAVAILABLE"),
    }
}

struct DeletionConfig {
    loaded: config_revision::LoadedRevision,
    binds: Vec<BindSourceProbe>,
}

async fn canonical_deletion_snapshot(
    state: &AppState,
    services: &M3Services,
    app_id: Uuid,
    remove_container: bool,
) -> Result<DeletionSnapshot, &'static str> {
    let report = services
        .store
        .scan_read_only()
        .map_err(|_| "FILESYSTEM_RESCAN_FAILED")?;
    let recovered = report
        .valid_apps
        .iter()
        .find(|candidate| candidate.app_id == app_id)
        .ok_or("APP_NOT_FOUND")?;
    let app = AppCatalogEntry::from(recovered);
    let docker = state.observer.supervisor.current().await;
    let docker_root = docker.docker_root_directory.as_deref();
    let probe_config = |loaded: config_revision::LoadedRevision| {
        let binds = probe_runtime_paths(services, &loaded.metadata, docker_root)?;
        Ok::<_, &'static str>(DeletionConfig { loaded, binds })
    };
    let draft = match app.draft_revision {
        Some(revision) => {
            let loaded =
                load_config(services, app_id, revision).map_err(|_| "CONFIG_REVISION_INVALID")?;
            Some(probe_config(loaded)?)
        }
        None => None,
    };

    let active = match (app.active_release_id, app.active_config_revision) {
        (Some(release_id), Some(revision)) => {
            let loaded = load_config(services, app_id, revision)
                .map_err(|_| "ACTIVE_RELEASE_CONFIG_UNKNOWN")?;
            verify_active_compose_stored(services, &app, release_id, &loaded)
                .map_err(|_| "ACTIVE_COMPOSE_INVALID")?;
            Some(probe_config(loaded)?)
        }
        (None, None) => None,
        _ => return Err("ACTIVE_RELEASE_CONFIG_UNKNOWN"),
    };
    let pending = match (app.pending_release_id, app.pending_config_revision) {
        (Some(release_id), Some(revision)) => {
            let release = services
                .store
                .load_v2_release_stored(app_id, release_id)
                .map_err(|_| "PENDING_RELEASE_INVALID")?;
            if release.config_revision != revision {
                return Err("PENDING_RELEASE_INVALID");
            }
            let loaded = load_config(services, app_id, revision)
                .map_err(|_| "PENDING_RELEASE_CONFIG_UNKNOWN")?;
            Some(probe_config(loaded)?)
        }
        (None, None) => None,
        _ => return Err("PENDING_RELEASE_INVALID"),
    };
    let container = mutation_container_policy(state, &app, !remove_container).await?;
    let container_ids = container
        .as_ref()
        .map(|container| vec![container.id.clone()])
        .unwrap_or_default();
    let retained = retained_resources(
        state,
        app.resource_identity(),
        active.as_ref(),
        pending.as_ref(),
        draft.as_ref(),
        if remove_container {
            &[]
        } else {
            &container_ids
        },
    )
    .await?;
    let managed_files = managed_file_inventory(
        active.as_ref().map(|config| &config.loaded.metadata),
        pending.as_ref().map(|config| &config.loaded.metadata),
        draft.as_ref().map(|config| &config.loaded.metadata),
    );
    Ok(DeletionSnapshot {
        facts: DeletionFacts {
            app_id,
            slug: app.slug.clone(),
            expected_revision: app.draft_revision,
            project_name: app.project_name.clone(),
            active_release_id: app.active_release_id,
            active_config_revision: app.active_config_revision,
            pending_release_id: app.pending_release_id,
            pending_config_revision: app.pending_config_revision,
            remove_container,
            container_ids,
            managed_files,
            retained,
            orphan_warning: !remove_container,
            webhook_configured: state
                .webhooks
                .as_ref()
                .map(|services| services.store.status(app_id))
                .transpose()
                .map_err(|_| "WEBHOOK_STORE_DEGRADED")?
                .is_some_and(|status| status.configured || status.degraded),
        },
        app,
        container,
    })
}

async fn recheck_deletion_bind_facts(
    state: &AppState,
    services: &M3Services,
    metadata: &ConfigMetadata,
    expected: &[RetainedBind],
) -> Result<(), &'static str> {
    let docker = state.observer.supervisor.current().await;
    let probes = probe_runtime_paths(services, metadata, docker.docker_root_directory.as_deref())?;
    for (bind, probe) in metadata.binds.iter().zip(probes) {
        let exists = matches!(probe, BindSourceProbe::Present(_));
        if !expected
            .iter()
            .any(|fact| fact.source == bind.source && fact.exists == exists)
        {
            return Err("DELETION_PREVIEW_STALE");
        }
    }
    Ok(())
}

fn deletion_error(code: &'static str, request_id: RequestId) -> ApiError {
    match code {
        "APP_NOT_FOUND" => ApiError::app_not_found(request_id),
        "DOCKER_UNAVAILABLE"
        | "DOCKER_PERMISSION_DENIED"
        | "DOCKER_API_INCOMPATIBLE"
        | "DOCKER_OBSERVATION_FAILED"
        | "DOCKER_TIMEOUT" => ApiError::docker(request_id, code),
        _ => ApiError::conflict(code, request_id),
    }
}

fn deletion_facts_match(
    current: &DeletionFacts,
    expected_hash: &[u8],
    own_removed_container_ids: Option<&[String]>,
) -> bool {
    let mut comparable = current.clone();
    if let Some(expected) = own_removed_container_ids {
        comparable.container_ids = expected.to_vec();
    }
    serde_json::to_vec(&comparable)
        .map(|bytes| Sha256::digest(bytes).as_slice() == expected_hash)
        .unwrap_or(false)
}

fn configured_scope(active: bool, pending: bool, draft: bool) -> String {
    match (active, pending, draft) {
        (true, true, true) => "active_pending_and_draft",
        (true, true, false) => "active_and_pending",
        (true, false, true) => "active_and_draft",
        (false, true, true) => "pending_and_draft",
        (true, false, false) => "active",
        (false, true, false) => "pending",
        (false, false, true) => "draft",
        (false, false, false) => unreachable!("inventory entries have a configuration source"),
    }
    .into()
}

fn managed_file_inventory(
    active: Option<&crate::domain::ConfigMetadata>,
    pending: Option<&crate::domain::ConfigMetadata>,
    draft: Option<&crate::domain::ConfigMetadata>,
) -> Vec<RetainedManagedFile> {
    let mut files: BTreeMap<String, (bool, bool, bool)> = BTreeMap::new();
    if let Some(active) = active {
        for file in &active.files {
            files.entry(file.logical_name.clone()).or_default().0 = true;
        }
    }
    if let Some(pending) = pending {
        for file in &pending.files {
            files.entry(file.logical_name.clone()).or_default().1 = true;
        }
    }
    if let Some(draft) = draft {
        for file in &draft.files {
            files.entry(file.logical_name.clone()).or_default().2 = true;
        }
    }
    files
        .into_iter()
        .map(
            |(logical_name, (active, pending, draft))| RetainedManagedFile {
                logical_name,
                configured_in: configured_scope(active, pending, draft),
            },
        )
        .collect()
}

async fn retained_resources(
    state: &AppState,
    identity: crate::domain::AppResourceIdentity<'_>,
    active: Option<&DeletionConfig>,
    pending: Option<&DeletionConfig>,
    draft: Option<&DeletionConfig>,
    containers: &[String],
) -> Result<RetainedResources, &'static str> {
    tokio::time::timeout(
        Duration::from_secs(5),
        retained_resources_inner(state, identity, active, pending, draft, containers),
    )
    .await
    .map_err(|_| "DOCKER_TIMEOUT")?
}

async fn retained_resources_inner(
    state: &AppState,
    identity: crate::domain::AppResourceIdentity<'_>,
    active: Option<&DeletionConfig>,
    pending: Option<&DeletionConfig>,
    draft: Option<&DeletionConfig>,
    containers: &[String],
) -> Result<RetainedResources, &'static str> {
    type ScopePresence = (bool, bool, bool);
    type NetworkFactKey = (String, RetainedNetworkKind, Vec<String>);
    let mut owned: BTreeMap<String, (bool, bool, bool)> = BTreeMap::new();
    let mut external: BTreeMap<String, (bool, bool, bool)> = BTreeMap::new();
    let mut networks: BTreeMap<NetworkFactKey, ScopePresence> = BTreeMap::new();
    let mut binds: BTreeMap<String, (ScopePresence, bool, bool)> = BTreeMap::new();
    for (config, is_active) in active
        .into_iter()
        .map(|config| (config, 0_u8))
        .chain(pending.into_iter().map(|config| (config, 1_u8)))
        .chain(draft.into_iter().map(|config| (config, 2_u8)))
    {
        let metadata = &config.loaded.metadata;
        for volume in &metadata.volumes {
            let entry = match volume {
                crate::domain::VolumeInput::Owned { logical_name, .. } => owned
                    .entry(identity.owned_volume_name(logical_name))
                    .or_default(),
                crate::domain::VolumeInput::External { name, .. } => {
                    external.entry(name.clone()).or_default()
                }
            };
            match is_active {
                0 => entry.0 = true,
                1 => entry.1 = true,
                _ => entry.2 = true,
            }
        }
        if metadata.owned_default_network {
            let names = identity.resource_names();
            let default = networks
                .entry((
                    names.owned_default_network_name,
                    RetainedNetworkKind::OwnedDefault,
                    Vec::new(),
                ))
                .or_default();
            match is_active {
                0 => default.0 = true,
                1 => default.1 = true,
                _ => default.2 = true,
            }
        }
        if metadata.service_discovery_enabled {
            let platform = networks
                .entry((
                    crate::domain::PLATFORM_NETWORK_NAME.to_owned(),
                    RetainedNetworkKind::Platform,
                    vec![identity.slug.to_owned()],
                ))
                .or_default();
            match is_active {
                0 => platform.0 = true,
                1 => platform.1 = true,
                _ => platform.2 = true,
            }
        }
        for network in &metadata.networks {
            if let crate::domain::NetworkInput::External { name, aliases } = network {
                let entry = networks
                    .entry((name.clone(), RetainedNetworkKind::External, aliases.clone()))
                    .or_default();
                match is_active {
                    0 => entry.0 = true,
                    1 => entry.1 = true,
                    _ => entry.2 = true,
                }
            }
        }
        for (bind, probe) in metadata.binds.iter().zip(&config.binds) {
            let exists = matches!(probe, BindSourceProbe::Present(_));
            let (scope, readonly, previous_exists) = binds.entry(bind.source.clone()).or_insert((
                ScopePresence::default(),
                true,
                exists,
            ));
            if *previous_exists != exists {
                return Err("BIND_CHANGED");
            }
            match is_active {
                0 => scope.0 = true,
                1 => scope.1 = true,
                _ => scope.2 = true,
            }
            *readonly &= bind.readonly;
        }
    }

    let mut owned_volumes = Vec::new();
    for (name, (active, pending, draft)) in owned {
        let exists = state
            .observer
            .api
            .inspect_volume(&name)
            .await
            .map_err(|error| error.public_code())?
            .is_some();
        owned_volumes.push(RetainedNamedResource {
            name,
            configured_in: configured_scope(active, pending, draft),
            exists,
        });
    }
    let mut external_volumes = Vec::new();
    for (name, (active, pending, draft)) in external {
        let exists = state
            .observer
            .api
            .inspect_volume(&name)
            .await
            .map_err(|error| error.public_code())?
            .is_some();
        external_volumes.push(RetainedNamedResource {
            name,
            configured_in: configured_scope(active, pending, draft),
            exists,
        });
    }
    let mut retained_networks = Vec::new();
    for ((name, kind, aliases), (active, pending, draft)) in networks {
        let exists = state
            .observer
            .api
            .inspect_network(&name)
            .await
            .map_err(|error| error.public_code())?
            .is_some();
        retained_networks.push(RetainedNetwork {
            bridge_name: (kind == RetainedNetworkKind::OwnedDefault)
                .then(|| identity.resource_names().bridge_name),
            name,
            kind,
            aliases,
            configured_in: configured_scope(active, pending, draft),
            exists,
        });
    }
    Ok(RetainedResources {
        containers: containers.to_vec(),
        owned_volumes,
        external_volumes,
        binds: binds
            .into_iter()
            .map(
                |(source, ((active, pending, draft), readonly, exists))| RetainedBind {
                    exists,
                    source,
                    readonly,
                    configured_in: configured_scope(active, pending, draft),
                },
            )
            .collect(),
        networks: retained_networks,
    })
}

fn load_config(
    services: &M3Services,
    app_id: Uuid,
    revision: Uuid,
) -> Result<config_revision::LoadedRevision, StoreError> {
    config_revision::load_verified(
        &services.store.app_directory(app_id),
        revision,
        &services.idempotency.integrity_key(),
    )
}

fn current_draft_input(
    app: &crate::docker::AppCatalogEntry,
    loaded: &config_revision::LoadedRevision,
) -> DraftInput {
    loaded.input(
        app.display_name.clone(),
        app.discovery_image_ref.clone().unwrap_or_default(),
        app.draft.as_ref().and_then(|draft| draft.credential_ref),
        app.auto_deploy_enabled,
        app.poll_interval_seconds,
    )
}

pub(crate) async fn validate_resources(
    state: &AppState,
    app_id: Uuid,
    metadata: &crate::domain::ConfigMetadata,
    allowed_replaceable_container_id: Option<&str>,
    request_id: RequestId,
) -> Result<(), ApiError> {
    validate_resources_with_options(
        state,
        app_id,
        metadata,
        allowed_replaceable_container_id,
        true,
        request_id,
    )
    .await
}

pub(crate) async fn validate_resources_for_detach(
    state: &AppState,
    app_id: Uuid,
    metadata: &crate::domain::ConfigMetadata,
    allowed_replaceable_container_id: Option<&str>,
    request_id: RequestId,
) -> Result<(), ApiError> {
    validate_resources_with_options(
        state,
        app_id,
        metadata,
        allowed_replaceable_container_id,
        false,
        request_id,
    )
    .await
}

async fn validate_lifecycle_resources(
    state: &AppState,
    app_id: Uuid,
    metadata: &crate::domain::ConfigMetadata,
    allowed_replaceable_container_id: Option<&str>,
    action: LifecycleAction,
    request_id: RequestId,
) -> Result<(), ApiError> {
    validate_resources_with_options(
        state,
        app_id,
        metadata,
        allowed_replaceable_container_id,
        !matches!(action, LifecycleAction::Stop),
        request_id,
    )
    .await
}

async fn validate_resources_with_options(
    state: &AppState,
    app_id: Uuid,
    metadata: &crate::domain::ConfigMetadata,
    allowed_replaceable_container_id: Option<&str>,
    check_alias_conflicts: bool,
    request_id: RequestId,
) -> Result<(), ApiError> {
    match tokio::time::timeout(
        Duration::from_secs(5),
        validate_resources_inner(
            state,
            app_id,
            metadata,
            allowed_replaceable_container_id,
            check_alias_conflicts,
            request_id,
        ),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(ApiError::docker(request_id, "DOCKER_TIMEOUT")),
    }
}

async fn validate_resources_inner(
    state: &AppState,
    app_id: Uuid,
    metadata: &crate::domain::ConfigMetadata,
    allowed_replaceable_container_id: Option<&str>,
    check_alias_conflicts: bool,
    request_id: RequestId,
) -> Result<(), ApiError> {
    let plan = crate::domain::network_plan(
        metadata.owned_default_network,
        metadata.service_discovery_enabled,
        &metadata.networks,
    )
    .map_err(|error| ApiError::domain(error, request_id))?;
    let has_owned_volume = metadata
        .volumes
        .iter()
        .any(|volume| matches!(volume, crate::domain::VolumeInput::Owned { .. }));
    let owned_identity = if has_owned_volume || plan.owned_default_network {
        let app = state
            .observer
            .catalog
            .get(app_id)
            .ok_or_else(|| ApiError::app_not_found(request_id))?;
        let names = app.resource_names();
        let labels = crate::compose::generate::resource_labels(app_id, &names.project_name);
        Some((
            app.id,
            app.slug.clone(),
            app.resource_name_schema_version,
            names,
            labels,
        ))
    } else {
        None
    };
    for volume in &metadata.volumes {
        match volume {
            crate::domain::VolumeInput::Owned { logical_name, .. } => {
                let (app_id, slug, schema_version, _, expected) =
                    owned_identity.as_ref().expect("owned identity exists");
                let identity = crate::domain::AppResourceIdentity {
                    app_id: *app_id,
                    slug,
                    schema_version: *schema_version,
                };
                let name = identity.owned_volume_name(logical_name);
                if let Some(resource) = state
                    .observer
                    .api
                    .inspect_volume(&name)
                    .await
                    .map_err(|error| ApiError::docker(request_id, error.public_code()))?
                    && (resource.name != name || !has_exact_ownership(&resource.labels, expected))
                {
                    return Err(ApiError::conflict("VOLUME_OWNERSHIP_CONFLICT", request_id));
                }
            }
            crate::domain::VolumeInput::External { name, .. } => {
                if state
                    .observer
                    .api
                    .inspect_volume(name)
                    .await
                    .map_err(|error| ApiError::docker(request_id, error.public_code()))?
                    .is_none()
                {
                    return Err(ApiError::conflict("EXTERNAL_VOLUME_NOT_FOUND", request_id));
                }
            }
        }
    }
    if plan.owned_default_network {
        let (_, _, _, names, expected) = owned_identity.as_ref().expect("owned identity exists");
        let owned_name = &names.owned_default_network_name;
        if let Some(resource) = state
            .observer
            .api
            .inspect_network(owned_name)
            .await
            .map_err(|error| ApiError::docker(request_id, error.public_code()))?
            && let Some(code) =
                owned_network_identity_conflict(&resource, owned_name, &names.bridge_name, expected)
        {
            return Err(ApiError::conflict(code, request_id));
        }
    }
    if plan.service_discovery_enabled {
        let app = state
            .observer
            .catalog
            .get(app_id)
            .ok_or_else(|| ApiError::app_not_found(request_id))?;
        if check_alias_conflicts {
            let allowed = allowed_replaceable_container_id
                .into_iter()
                .collect::<Vec<_>>();
            crate::docker::platform_network::validate_for_app_if_present(
                state.observer.api.as_ref(),
                &app.slug,
                &allowed,
            )
            .await
            .map_err(|error| ApiError::conflict(error.public_code(), request_id))?;
        } else {
            crate::docker::platform_network::validate_if_present(state.observer.api.as_ref())
                .await
                .map_err(|error| ApiError::conflict(error.public_code(), request_id))?;
        }
    }
    if allowed_replaceable_container_id
        .is_some_and(|id| !crate::docker::ownership::valid_container_id(id))
    {
        return Err(ApiError::conflict("CONTAINER_CHANGED", request_id));
    }
    for network in &plan.external {
        if !check_alias_conflicts || network.aliases.is_empty() {
            let Some(resource) = state
                .observer
                .api
                .inspect_network(&network.name)
                .await
                .map_err(|error| ApiError::docker(request_id, error.public_code()))?
            else {
                return Err(ApiError::conflict("EXTERNAL_NETWORK_NOT_FOUND", request_id));
            };
            if resource.name != network.name {
                return Err(ApiError::docker(request_id, "DOCKER_OBSERVATION_FAILED"));
            }
            continue;
        }
        let snapshot = state
            .observer
            .api
            .inspect_network_snapshot(&network.name)
            .await
            .map_err(|error| ApiError::docker(request_id, error.public_code()))?
            .ok_or_else(|| ApiError::conflict("EXTERNAL_NETWORK_NOT_FOUND", request_id))?;
        if snapshot.name != network.name {
            return Err(ApiError::docker(request_id, "DOCKER_OBSERVATION_FAILED"));
        }
        for alias in &network.aliases {
            if snapshot.members.iter().any(|member| {
                member.container_id.as_str() != allowed_replaceable_container_id.unwrap_or("")
                    && member.dns_names.iter().any(|name| name == alias)
            }) {
                return Err(ApiError::conflict("NETWORK_ALIAS_CONFLICT", request_id));
            }
        }
    }
    Ok(())
}

fn owned_network_identity_conflict(
    resource: &crate::docker::models::DockerNetworkResource,
    expected_name: &str,
    expected_bridge_name: &str,
    expected_labels: &std::collections::BTreeMap<String, String>,
) -> Option<&'static str> {
    if resource.name != expected_name || !has_exact_ownership(&resource.labels, expected_labels) {
        return Some("NETWORK_OWNERSHIP_CONFLICT");
    }
    if resource.driver.as_deref() != Some("bridge")
        || resource
            .options
            .get("com.docker.network.bridge.name")
            .map(String::as_str)
            != Some(expected_bridge_name)
    {
        return Some("NETWORK_BRIDGE_IDENTITY_CONFLICT");
    }
    None
}

fn has_exact_ownership(
    actual: &std::collections::HashMap<String, String>,
    expected: &std::collections::BTreeMap<String, String>,
) -> bool {
    expected
        .iter()
        .all(|(key, value)| actual.get(key) == Some(value))
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, os::unix::fs::PermissionsExt};

    use super::*;
    use crate::{
        auth::AuthService,
        db::Database,
        docker::{
            AppCatalog, DockerObserver,
            models::{
                ContainerRecord, DockerError, DockerNetworkResource, DockerReadApi, DockerResource,
                DockerStream, HealthStatus, LogChunk, LogRequest, ProbeSnapshot, RawDockerEvent,
                RawStats,
            },
            ownership::{APP_ID_LABEL, MANAGED_LABEL},
            probe::DockerSupervisor,
        },
    };
    use async_trait::async_trait;

    fn container(id: &str, status: ContainerStatus, started_at: Option<&str>) -> ContainerRecord {
        ContainerRecord {
            id: id.into(),
            name: "app".into(),
            labels: HashMap::new(),
            status,
            health: HealthStatus::None,
            exit_code: None,
            restart_count: Some(0),
            started_at: started_at.map(str::to_owned),
            finished_at: None,
            configured_image_ref: None,
            image_id: None,
            manifest_descriptor: None,
            ports: vec![],
            mounts: vec![],
            networks: vec![],
        }
    }

    #[test]
    fn lifecycle_effect_marker_distinguishes_pre_spawn_completion_and_replacement() {
        let marker = EffectMarker {
            phase: "started".into(),
            pre_container_id: Some("full-original-id".into()),
            pre_started_at: Some("before".into()),
            post_container_id: None,
        };
        let before = container("full-original-id", ContainerStatus::Running, Some("before"));
        assert!(observation_matches_marker(&marker, Some(&before)));
        assert!(!effect_completed(
            LifecycleAction::Restart,
            &marker,
            Some(&before)
        ));

        let restarted = container("full-original-id", ContainerStatus::Running, Some("after"));
        assert!(effect_completed(
            LifecycleAction::Restart,
            &marker,
            Some(&restarted)
        ));
        let replacement = container(
            "full-replacement-id",
            ContainerStatus::Running,
            Some("after"),
        );
        assert!(!observation_matches_marker(&marker, Some(&replacement)));
        assert!(!effect_completed(
            LifecycleAction::Restart,
            &marker,
            Some(&replacement)
        ));
    }

    #[test]
    fn owned_network_identity_rejects_ownership_driver_and_bridge_mismatches() {
        let expected_labels = std::collections::BTreeMap::from([
            (MANAGED_LABEL.into(), "true".into()),
            (APP_ID_LABEL.into(), Uuid::nil().to_string()),
        ]);
        let valid = DockerNetworkResource {
            name: "solodock-demo-default".into(),
            labels: HashMap::from([
                (MANAGED_LABEL.into(), "true".into()),
                (APP_ID_LABEL.into(), Uuid::nil().to_string()),
            ]),
            driver: Some("bridge".into()),
            internal: false,
            options: HashMap::from([("com.docker.network.bridge.name".into(), "sd-demo".into())]),
        };
        assert_eq!(
            owned_network_identity_conflict(
                &valid,
                "solodock-demo-default",
                "sd-demo",
                &expected_labels,
            ),
            None
        );

        let mut wrong_owner = valid.clone();
        wrong_owner
            .labels
            .insert(APP_ID_LABEL.into(), Uuid::new_v4().to_string());
        assert_eq!(
            owned_network_identity_conflict(
                &wrong_owner,
                "solodock-demo-default",
                "sd-demo",
                &expected_labels,
            ),
            Some("NETWORK_OWNERSHIP_CONFLICT")
        );

        let mut wrong_driver = valid.clone();
        wrong_driver.driver = Some("overlay".into());
        assert_eq!(
            owned_network_identity_conflict(
                &wrong_driver,
                "solodock-demo-default",
                "sd-demo",
                &expected_labels,
            ),
            Some("NETWORK_BRIDGE_IDENTITY_CONFLICT")
        );

        let mut wrong_bridge = valid;
        wrong_bridge
            .options
            .insert("com.docker.network.bridge.name".into(), "br-random".into());
        assert_eq!(
            owned_network_identity_conflict(
                &wrong_bridge,
                "solodock-demo-default",
                "sd-demo",
                &expected_labels,
            ),
            Some("NETWORK_BRIDGE_IDENTITY_CONFLICT")
        );
    }

    #[test]
    fn recreate_completion_requires_a_new_exact_container() {
        let marker = EffectMarker {
            phase: "started".into(),
            pre_container_id: None,
            pre_started_at: None,
            post_container_id: Some("new-full-id".into()),
        };
        assert!(observation_matches_marker(&marker, None));
        let created = container("new-full-id", ContainerStatus::Running, Some("after"));
        assert!(effect_completed(
            LifecycleAction::Start,
            &marker,
            Some(&created)
        ));
        let partial = container("new-full-id", ContainerStatus::Exited, Some("after"));
        assert_eq!(
            marker.post_container_id.as_deref(),
            Some(partial.id.as_str())
        );
    }

    #[tokio::test]
    async fn partial_recreate_full_id_survives_interruption_and_same_key_resume() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let database = Database::open(&root.path().join("state.sqlite3"))
            .await
            .unwrap();
        let idempotency = IdempotencyService::initialize(database, root.path()).unwrap();
        let route = "/api/v1/apps/example/actions/start";
        let key = "partial-recreate-key";
        assert!(matches!(
            idempotency
                .claim(route, key, b"request", Uuid::new_v4())
                .await
                .unwrap(),
            ClaimResult::New(_)
        ));
        idempotency
            .mark_effect_started(route, key, None, None)
            .await
            .unwrap();
        idempotency
            .mark_effect_observed(route, key, "created-full-id")
            .await
            .unwrap();
        idempotency
            .mark_interrupted(route, key, Uuid::new_v4())
            .await
            .unwrap();
        assert!(matches!(
            idempotency
                .claim(route, key, b"request", Uuid::new_v4())
                .await
                .unwrap(),
            ClaimResult::Resume(_)
        ));
        let marker = idempotency
            .effect_marker(route, key)
            .await
            .unwrap()
            .unwrap();
        let partial = container("created-full-id", ContainerStatus::Exited, Some("created"));
        assert!(partial_recreate_can_continue(
            LifecycleAction::Start,
            &marker,
            Some(&partial)
        ));
        let replacement = container(
            "replacement-full-id",
            ContainerStatus::Exited,
            Some("created"),
        );
        assert!(!partial_recreate_can_continue(
            LifecycleAction::Start,
            &marker,
            Some(&replacement)
        ));
    }

    #[tokio::test]
    async fn delete_effect_marker_query_failure_marks_operation_resumable() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let database = Database::open(&root.path().join("state.sqlite3"))
            .await
            .unwrap();
        let idempotency = IdempotencyService::initialize(database, root.path()).unwrap();
        let route = "/api/v1/apps/example";
        let key = "delete-effect-query-failure";
        assert!(matches!(
            idempotency
                .claim(route, key, b"request", Uuid::new_v4())
                .await
                .unwrap(),
            ClaimResult::New(_)
        ));
        idempotency.fail_next_effect_marker_for_test();
        assert!(
            load_delete_effect_marker(&idempotency, route, key, RequestId(Uuid::new_v4()))
                .await
                .is_err()
        );
        assert!(matches!(
            idempotency
                .claim(route, key, b"request", Uuid::new_v4())
                .await
                .unwrap(),
            ClaimResult::Resume(_)
        ));
    }

    #[test]
    fn mutation_candidates_fail_closed_for_stale_invalid_and_project_collisions() {
        use crate::docker::ownership::{
            APP_ID_LABEL, MANAGED_LABEL, ONEOFF_LABEL, PROJECT_LABEL, RELEASE_ID_LABEL,
            SCHEMA_LABEL, SERVICE_LABEL,
        };
        let app_id = Uuid::new_v4();
        let release_id = Uuid::new_v4();
        let app = AppCatalogEntry {
            id: app_id,
            slug: "example".into(),
            display_name: "Example".into(),
            resource_name_schema_version: crate::domain::RESOURCE_NAME_SCHEMA_LEGACY,
            project_name: format!("solodock-{}", app_id.simple()),
            active_release_id: Some(release_id),
            active_image_ref: Some(format!("example@sha256:{}", "a".repeat(64))),
            active_config_revision: None,
            active_config_sha256: None,
            active_network_plan: None,
            pending_release_id: None,
            pending_image_ref: None,
            pending_config_revision: None,
            pending_network_plan: None,
            discovery_image_ref: None,
            draft_revision: None,
            draft_config_sha256: None,
            desired_state: DesiredState::Stopped,
            auto_deploy_enabled: false,
            poll_interval_seconds: 300,
            draft: None,
        };
        let labels = HashMap::from([
            (MANAGED_LABEL.into(), "true".into()),
            (SCHEMA_LABEL.into(), "1".into()),
            (APP_ID_LABEL.into(), app_id.to_string()),
            (RELEASE_ID_LABEL.into(), release_id.to_string()),
            (PROJECT_LABEL.into(), app.project_name.clone()),
            (SERVICE_LABEL.into(), "app".into()),
            (ONEOFF_LABEL.into(), "False".into()),
        ]);
        let mut valid = container(&"a".repeat(64), ContainerStatus::Running, Some("now"));
        valid.labels = labels.clone();
        let mut stale = valid.clone();
        stale
            .labels
            .insert(RELEASE_ID_LABEL.into(), Uuid::new_v4().to_string());
        assert_eq!(
            classify_mutation_candidates(&app, vec![stale]).unwrap_err(),
            "APP_CONTAINER_INVALID"
        );
        let mut unmanaged = valid.clone();
        unmanaged
            .labels
            .insert(MANAGED_LABEL.into(), "false".into());
        assert_eq!(
            classify_mutation_candidates(&app, vec![unmanaged]).unwrap_err(),
            "APP_CONTAINER_INVALID"
        );
        assert_eq!(
            classify_mutation_candidates(
                &app,
                vec![
                    valid,
                    container(&"b".repeat(64), ContainerStatus::Running, None)
                ]
            )
            .unwrap_err(),
            "APP_CONTAINER_AMBIGUOUS"
        );
    }

    struct SlowResources;

    #[async_trait]
    impl DockerReadApi for SlowResources {
        async fn probe(&self) -> Result<ProbeSnapshot, DockerError> {
            unreachable!()
        }
        async fn list_managed_containers(&self) -> Result<Vec<ContainerRecord>, DockerError> {
            unreachable!()
        }
        async fn inspect_container(&self, _: &str) -> Result<ContainerRecord, DockerError> {
            unreachable!()
        }
        async fn events(&self) -> Result<DockerStream<RawDockerEvent>, DockerError> {
            unreachable!()
        }
        async fn logs(
            &self,
            _: &str,
            _: LogRequest,
        ) -> Result<DockerStream<LogChunk>, DockerError> {
            unreachable!()
        }
        async fn stats(&self, _: &str) -> Result<DockerStream<RawStats>, DockerError> {
            unreachable!()
        }
        async fn inspect_volume(&self, name: &str) -> Result<Option<DockerResource>, DockerError> {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(Some(DockerResource {
                name: name.into(),
                labels: HashMap::new(),
            }))
        }
        async fn inspect_network(
            &self,
            name: &str,
        ) -> Result<Option<DockerNetworkResource>, DockerError> {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(Some(DockerNetworkResource {
                name: name.into(),
                labels: HashMap::new(),
                driver: Some("bridge".into()),
                internal: false,
                options: HashMap::new(),
            }))
        }
    }

    struct NetworkFactsDocker {
        snapshot: Result<Option<crate::docker::models::NetworkSnapshot>, DockerError>,
    }

    struct DetachNetworkFactsDocker {
        exists: bool,
        reported_name: Option<String>,
    }

    #[async_trait]
    impl DockerReadApi for NetworkFactsDocker {
        async fn probe(&self) -> Result<ProbeSnapshot, DockerError> {
            unreachable!()
        }
        async fn list_managed_containers(&self) -> Result<Vec<ContainerRecord>, DockerError> {
            unreachable!()
        }
        async fn inspect_container(&self, _: &str) -> Result<ContainerRecord, DockerError> {
            unreachable!()
        }
        async fn events(&self) -> Result<DockerStream<RawDockerEvent>, DockerError> {
            unreachable!()
        }
        async fn logs(
            &self,
            _: &str,
            _: LogRequest,
        ) -> Result<DockerStream<LogChunk>, DockerError> {
            unreachable!()
        }
        async fn stats(&self, _: &str) -> Result<DockerStream<RawStats>, DockerError> {
            unreachable!()
        }
        async fn inspect_network(
            &self,
            _: &str,
        ) -> Result<Option<DockerNetworkResource>, DockerError> {
            panic!("external-only preflight must not inspect the owned default network")
        }
        async fn inspect_network_snapshot(
            &self,
            _: &str,
        ) -> Result<Option<crate::docker::models::NetworkSnapshot>, DockerError> {
            self.snapshot.clone()
        }
    }

    #[async_trait]
    impl DockerReadApi for DetachNetworkFactsDocker {
        async fn probe(&self) -> Result<ProbeSnapshot, DockerError> {
            unreachable!()
        }
        async fn list_managed_containers(&self) -> Result<Vec<ContainerRecord>, DockerError> {
            unreachable!()
        }
        async fn inspect_container(&self, _: &str) -> Result<ContainerRecord, DockerError> {
            unreachable!()
        }
        async fn events(&self) -> Result<DockerStream<RawDockerEvent>, DockerError> {
            unreachable!()
        }
        async fn logs(
            &self,
            _: &str,
            _: LogRequest,
        ) -> Result<DockerStream<LogChunk>, DockerError> {
            unreachable!()
        }
        async fn stats(&self, _: &str) -> Result<DockerStream<RawStats>, DockerError> {
            unreachable!()
        }
        async fn inspect_network(
            &self,
            name: &str,
        ) -> Result<Option<DockerNetworkResource>, DockerError> {
            Ok(self.exists.then(|| DockerNetworkResource {
                name: self.reported_name.clone().unwrap_or_else(|| name.into()),
                labels: HashMap::new(),
                driver: Some("bridge".into()),
                internal: false,
                options: HashMap::new(),
            }))
        }
        async fn inspect_network_snapshot(
            &self,
            _: &str,
        ) -> Result<Option<crate::docker::models::NetworkSnapshot>, DockerError> {
            panic!("detach preflight must not inspect aliases")
        }
    }

    async fn network_preflight_state(
        snapshot: Result<Option<crate::docker::models::NetworkSnapshot>, DockerError>,
    ) -> AppState {
        let root = tempfile::tempdir().unwrap();
        let path = root.keep();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let database = Database::open(&path.join("state.sqlite3")).await.unwrap();
        let auth = AuthService::new(database, path.join("bootstrap.token"));
        let mut state = AppState::control_plane(auth, "https://example.com".into(), path);
        state.observer = DockerObserver::new(
            Arc::new(NetworkFactsDocker { snapshot }),
            AppCatalog::default(),
            DockerSupervisor::new(),
        );
        state
    }

    async fn network_detach_state(exists: bool) -> AppState {
        let root = tempfile::tempdir().unwrap();
        let path = root.keep();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let database = Database::open(&path.join("state.sqlite3")).await.unwrap();
        let auth = AuthService::new(database, path.join("bootstrap.token"));
        let mut state = AppState::control_plane(auth, "https://example.com".into(), path);
        state.observer = DockerObserver::new(
            Arc::new(DetachNetworkFactsDocker {
                exists,
                reported_name: None,
            }),
            AppCatalog::default(),
            DockerSupervisor::new(),
        );
        state
    }

    fn external_only_metadata() -> crate::domain::ConfigMetadata {
        crate::domain::ConfigMetadata {
            security_profile: None,
            schema_version: 1,
            stop_grace_period_seconds: 10,
            public_env_keys: vec![],
            environment_order: None,
            secret_keys: vec![],
            secret_hmacs: Default::default(),
            files: vec![],
            public_file_sha256s: Default::default(),
            secret_file_hmacs: Default::default(),
            ports: vec![],
            volumes: vec![],
            binds: vec![],
            owned_default_network: false,
            service_discovery_enabled: false,
            networks: vec![crate::domain::NetworkInput::External {
                name: "shared".into(),
                aliases: vec!["postgres".into()],
            }],
            health: crate::domain::HealthPolicy::default(),
            config_sha256: "0".repeat(64),
        }
    }

    #[tokio::test]
    async fn alias_preflight_fails_closed_and_only_ignores_exact_allowed_full_id() {
        let occupied_id = "b".repeat(64);
        let snapshot = crate::docker::models::NetworkSnapshot {
            name: "shared".into(),
            labels: HashMap::new(),
            members: vec![crate::docker::models::NetworkMember {
                container_id: occupied_id.clone(),
                dns_names: vec!["postgres".into()],
            }],
        };
        let state = network_preflight_state(Ok(Some(snapshot))).await;
        let app_id = Uuid::new_v4();
        let request_id = RequestId(Uuid::new_v4());
        let conflict =
            validate_resources(&state, app_id, &external_only_metadata(), None, request_id)
                .await
                .unwrap_err();
        assert_eq!(conflict.code_and_status().0, "NETWORK_ALIAS_CONFLICT");
        assert!(
            validate_resources(
                &state,
                app_id,
                &external_only_metadata(),
                Some(&occupied_id),
                request_id,
            )
            .await
            .is_ok()
        );
        let short_id = &occupied_id[..12];
        let changed = validate_resources(
            &state,
            app_id,
            &external_only_metadata(),
            Some(short_id),
            request_id,
        )
        .await
        .unwrap_err();
        assert_eq!(changed.code_and_status().0, "CONTAINER_CHANGED");
    }

    #[tokio::test]
    async fn external_network_missing_and_incomplete_observation_are_distinct() {
        let request_id = RequestId(Uuid::new_v4());
        let missing = network_preflight_state(Ok(None)).await;
        let error = validate_resources(
            &missing,
            Uuid::new_v4(),
            &external_only_metadata(),
            None,
            request_id,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code_and_status().0, "EXTERNAL_NETWORK_NOT_FOUND");

        let incomplete = network_preflight_state(Err(DockerError::new(
            crate::docker::models::DockerErrorKind::ObservationFailed,
        )))
        .await;
        let error = validate_resources(
            &incomplete,
            Uuid::new_v4(),
            &external_only_metadata(),
            None,
            request_id,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code_and_status().0, "DOCKER_OBSERVATION_FAILED");
    }

    #[tokio::test]
    async fn failed_candidate_detach_ignores_new_alias_conflicts_but_requires_network() {
        let request_id = RequestId(Uuid::new_v4());
        let state = network_detach_state(true).await;
        assert!(
            validate_resources_for_detach(
                &state,
                Uuid::new_v4(),
                &external_only_metadata(),
                Some(&"b".repeat(64)),
                request_id,
            )
            .await
            .is_ok()
        );

        let missing = network_detach_state(false).await;
        let error = validate_resources_for_detach(
            &missing,
            Uuid::new_v4(),
            &external_only_metadata(),
            None,
            request_id,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code_and_status().0, "EXTERNAL_NETWORK_NOT_FOUND");
    }

    #[tokio::test]
    async fn external_network_without_aliases_checks_existence_without_member_snapshot() {
        let request_id = RequestId(Uuid::new_v4());
        let mut metadata = external_only_metadata();
        let crate::domain::NetworkInput::External { aliases, .. } = &mut metadata.networks[0]
        else {
            unreachable!()
        };
        aliases.clear();

        let state = network_detach_state(true).await;
        assert!(
            validate_resources(&state, Uuid::new_v4(), &metadata, None, request_id)
                .await
                .is_ok()
        );
        let missing = network_detach_state(false).await;
        let error = validate_resources(&missing, Uuid::new_v4(), &metadata, None, request_id)
            .await
            .unwrap_err();
        assert_eq!(error.code_and_status().0, "EXTERNAL_NETWORK_NOT_FOUND");

        let mut mismatched = network_detach_state(true).await;
        mismatched.observer = DockerObserver::new(
            Arc::new(DetachNetworkFactsDocker {
                exists: true,
                reported_name: Some("different-network".into()),
            }),
            AppCatalog::default(),
            DockerSupervisor::new(),
        );
        let error = validate_resources(&mismatched, Uuid::new_v4(), &metadata, None, request_id)
            .await
            .unwrap_err();
        assert_eq!(error.code_and_status().0, "DOCKER_OBSERVATION_FAILED");
    }

    #[tokio::test]
    async fn resource_preflight_has_one_deadline_for_twenty_four_inspects() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let database = Database::open(&root.path().join("state.sqlite3"))
            .await
            .unwrap();
        let auth = AuthService::new(database, root.path().join("bootstrap.token"));
        let mut state =
            AppState::control_plane(auth, "https://example.com".into(), root.path().to_owned());
        state.observer = DockerObserver::new(
            Arc::new(SlowResources),
            AppCatalog::default(),
            DockerSupervisor::new(),
        );
        let metadata = crate::domain::ConfigMetadata {
            security_profile: None,
            schema_version: 1,
            stop_grace_period_seconds: 10,
            public_env_keys: vec![],
            environment_order: None,
            secret_keys: vec![],
            secret_hmacs: Default::default(),
            files: vec![],
            public_file_sha256s: Default::default(),
            secret_file_hmacs: Default::default(),
            ports: vec![],
            volumes: (0..16)
                .map(|index| crate::domain::VolumeInput::External {
                    name: format!("volume-{index}"),
                    target_path: format!("/volume/{index}"),
                })
                .collect(),
            binds: vec![],
            owned_default_network: true,
            service_discovery_enabled: false,
            networks: (0..8)
                .map(|index| crate::domain::NetworkInput::External {
                    name: format!("network-{index}"),
                    aliases: vec![],
                })
                .collect(),
            health: crate::domain::HealthPolicy::default(),
            config_sha256: "0".repeat(64),
        };
        let started = tokio::time::Instant::now();
        assert!(
            validate_resources(
                &state,
                Uuid::new_v4(),
                &metadata,
                None,
                RequestId(Uuid::new_v4()),
            )
            .await
            .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(6));
    }
}
