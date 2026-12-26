use crate::{
    State, auth, catalog,
    media::{self, MediaKind, Variant},
    scan, tag_media,
};
use anyhow::Result;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, Request, State as AppState},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, time::Duration};
use tower::ServiceExt;
use tower_http::{
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};

pub(super) struct Error(
    pub(super) StatusCode,
    pub(super) &'static str,
    pub(super) &'static str,
);
pub(super) type Api<T> = std::result::Result<T, Error>;

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let Self(status, code, message) = self;
        (status, Json(json!({ "code": code, "error": message }))).into_response()
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        match error {
            sqlx::Error::RowNotFound => missing(),
            sqlx::Error::Database(ref cause) if cause.is_foreign_key_violation() => Self(
                StatusCode::BAD_REQUEST,
                "invalid_assignment",
                "The referenced assignment does not exist",
            ),
            _ => internal(error),
        }
    }
}

impl From<catalog::LabelError> for Error {
    fn from(error: catalog::LabelError) -> Self {
        match error {
            catalog::LabelError::ScopeConflict => scope_conflict(),
            catalog::LabelError::Database(error) => error.into(),
        }
    }
}

impl From<catalog::PageError> for Error {
    fn from(error: catalog::PageError) -> Self {
        match error {
            catalog::PageError::Database(error) => error.into(),
            catalog::PageError::InvalidCursor => bad_cursor(),
        }
    }
}

pub(super) fn internal(error: impl std::fmt::Display) -> Error {
    tracing::error!(%error, "HTTP request failed");
    Error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "Internal error",
    )
}

fn unavailable() -> Error {
    Error(
        StatusCode::SERVICE_UNAVAILABLE,
        "source_unavailable",
        "The media file is currently unavailable",
    )
}

fn missing() -> Error {
    Error(StatusCode::NOT_FOUND, "not_found", "Entry not found")
}

fn bad_cursor() -> Error {
    Error(
        StatusCode::BAD_REQUEST,
        "invalid_cursor",
        "The page cursor is invalid",
    )
}

fn invalid_tag() -> Error {
    Error(
        StatusCode::BAD_REQUEST,
        "invalid_tag",
        "Enter a tag name or namespace::name",
    )
}

fn scope_conflict() -> Error {
    Error(
        StatusCode::BAD_REQUEST,
        "invalid_assignment",
        "Media and albums must have the same optional Site; remove incompatible assignments first",
    )
}

fn duplicate_tag() -> Error {
    Error(
        StatusCode::CONFLICT,
        "duplicate_tag",
        "A tag with this name already exists in the namespace",
    )
}

fn invalid_crop() -> Error {
    Error(StatusCode::BAD_REQUEST, "invalid_cover", "Invalid crop")
}

pub(crate) fn router(state: State) -> Router {
    let protected = Router::new()
        .route("/session", get(auth::session))
        .route("/logout", post(auth::logout))
        .route("/media", get(list_media))
        .route("/media/labels", post(bulk_labels))
        .route("/albums", get(list_albums))
        .route("/albums/{id}", get(album_detail))
        .route("/albums/{id}/tags", get(album_tags))
        .route("/albums/{id}/previews", post(warm_album_previews))
        .route("/sites", get(list_sites))
        .route("/sites/{id}", get(site_detail))
        .route("/sites/{id}/albums", get(list_site_albums))
        .route("/people", post(create_person))
        .route("/options", get(options))
        .route("/tags", get(list_tags).post(create_tag))
        .route(
            "/tags/{id}",
            get(tag)
                .post(describe_tag)
                .patch(describe_tag)
                .delete(delete_tag),
        )
        .route("/tags/{id}/cover", get(tag_cover).post(save_tag_cover))
        .route("/tags/{id}/cover/reset", post(reset_tag_cover))
        .route("/tags/{id}/order", post(order_tag))
        .route("/status", get(status))
        .route("/scan", post(start_scan))
        .route("/scan/rebuild", post(rebuild_catalog))
        .route("/setup", post(complete_setup))
        .route("/failures", get(failures))
        .route("/retry-previews", post(retry_previews))
        .route(
            "/preview-settings",
            get(preview_settings).post(save_preview_settings),
        )
        .route("/preview-progress", get(preview_progress))
        .route("/preview-settings/clear-cache", post(clear_preview_cache))
        .route("/{target}/{id}/label", get(labels).post(label))
        .route("/preview/{id}/{version}/{variant}", get(preview))
        .route("/original/{id}", get(original))
        .route_layer(middleware::from_fn(crate::performance::measure))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::authenticate,
        ));
    let api = protected
        .route("/login", post(auth::login))
        .fallback(|| async { missing() })
        .layer(middleware::from_fn(protect_writes));
    let assets = ServeDir::new(&state.settings.web)
        .fallback(ServeFile::new(state.settings.web.join("index.html")));
    Router::new()
        .route("/health", get(health))
        .nest("/api", api)
        .fallback_service(assets)
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_headers,
        ))
        .with_state(state)
}

const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'; object-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; font-src 'self'; connect-src 'self'";

async fn security_headers(
    AppState(state): AppState<State>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(), microphone=(), geolocation=(), payment=(), usb=()"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    if state.settings.secure_cookie {
        headers.insert(
            HeaderName::from_static("strict-transport-security"),
            HeaderValue::from_static("max-age=31536000"),
        );
    }
    response
}

async fn health(AppState(state): AppState<State>) -> StatusCode {
    let check = sqlx::query!("SELECT 1 AS \"ready!\"").fetch_one(&state.db);
    match tokio::time::timeout(Duration::from_secs(2), check).await {
        Ok(Ok(_)) => StatusCode::NO_CONTENT,
        Ok(Err(error)) => {
            tracing::warn!(%error, "Database health check failed");
            StatusCode::SERVICE_UNAVAILABLE
        }
        Err(_) => {
            tracing::warn!("Database health check timed out");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

pub async fn run(state: State, bind: &str) -> Result<()> {
    let router = router(state);
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, "Gallery is ready");
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

async fn protect_writes(request: Request, next: Next) -> Api<Response> {
    if !matches!(*request.method(), Method::GET | Method::HEAD)
        && request
            .headers()
            .get("x-gallery-request")
            .is_none_or(|value| value != "1")
    {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "forbidden_request",
            "Invalid request",
        ));
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("private, no-store"));
    Ok(response)
}

async fn list_media(
    AppState(state): AppState<State>,
    Query(filter): Query<catalog::Filter>,
) -> Api<Json<catalog::Page<catalog::Asset>>> {
    Ok(Json(catalog::media(&state, filter).await?))
}

async fn list_albums(
    AppState(state): AppState<State>,
    Query(filter): Query<catalog::Filter>,
) -> Api<Json<catalog::Page<catalog::Album>>> {
    Ok(Json(catalog::albums(&state, filter).await?))
}

async fn album_detail(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
) -> Api<Json<catalog::AlbumDetail>> {
    Ok(Json(catalog::album_detail(&state, id).await?))
}

async fn list_sites(
    AppState(state): AppState<State>,
    Query(filter): Query<catalog::Filter>,
) -> Api<Json<catalog::Page<catalog::SiteEntry>>> {
    Ok(Json(catalog::sites(&state, filter).await?))
}

async fn site_detail(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
) -> Api<Json<catalog::SiteEntry>> {
    Ok(Json(catalog::site(&state, id).await?))
}

async fn list_site_albums(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
    Query(filter): Query<catalog::Filter>,
) -> Api<Json<catalog::Page<catalog::Album>>> {
    Ok(Json(catalog::site_albums(&state, id, filter).await?))
}

async fn list_tags(
    AppState(state): AppState<State>,
    Query(filter): Query<catalog::Filter>,
) -> Api<Json<catalog::Page<catalog::DirectoryEntry>>> {
    Ok(Json(catalog::directory(&state, filter).await?))
}

async fn album_tags(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
) -> Api<Json<Vec<catalog::AlbumTagGroup>>> {
    Ok(Json(catalog::album_tags(&state, id).await?))
}

async fn warm_album_previews(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
) -> Api<Json<Value>> {
    let queued = media::warm_album(&state, id).await?.ok_or_else(missing)?;
    Ok(Json(json!({ "queued": queued })))
}

async fn options(
    AppState(state): AppState<State>,
    Query(filter): Query<catalog::Filter>,
) -> Api<Json<catalog::Options>> {
    Ok(Json(catalog::options(&state, filter).await?))
}

#[derive(Deserialize)]
struct NewPerson {
    name: String,
}

async fn create_person(
    AppState(state): AppState<State>,
    Json(person): Json<NewPerson>,
) -> Api<Json<catalog::Term>> {
    let name = person.name.trim();
    if name.is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "invalid_person_name",
            "Person names must contain 1 to 120 characters",
        ));
    }
    Ok(Json(catalog::create_person(&state, name).await?))
}

async fn create_tag(
    AppState(state): AppState<State>,
    Json(input): Json<NewPerson>,
) -> Api<Json<catalog::Term>> {
    let (namespace, name) = catalog::tag_parts(&input.name).ok_or_else(invalid_tag)?;
    Ok(Json(catalog::create_tag(&state, &namespace, name).await?))
}

async fn tag(AppState(state): AppState<State>, Path(id): Path<i64>) -> Api<Json<catalog::Term>> {
    Ok(Json(catalog::get_tag(&state, id).await?))
}

#[derive(Deserialize)]
struct TagUpdate {
    name: Option<String>,
    #[serde(default)]
    description: Option<Option<String>>,
}

async fn describe_tag(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
    Json(input): Json<TagUpdate>,
) -> Api<Json<catalog::Term>> {
    let name = match input.name {
        Some(name) => {
            let Some((namespace, name)) = catalog::tag_parts(&name) else {
                return Err(invalid_tag());
            };
            if !namespace.is_empty() {
                return Err(invalid_tag());
            }
            Some(name.to_owned())
        }
        None => None,
    };
    let description = match input.description {
        Some(value) => {
            let description = catalog::normalize_description(value.as_deref().unwrap_or_default())
                .ok_or(Error(
                    StatusCode::BAD_REQUEST,
                    "invalid_description",
                    "Descriptions may contain up to 4,000 characters and cannot contain null bytes",
                ))?;
            Some((!description.is_empty()).then(|| description.to_owned()))
        }
        None => None,
    };
    catalog::update_tag(
        &state,
        id,
        name.as_deref(),
        description.as_ref().map(|value| value.as_deref()),
    )
    .await
    .map(Json)
    .map_err(|error| match &error {
        sqlx::Error::Database(cause) if cause.is_unique_violation() => duplicate_tag(),
        _ => error.into(),
    })
}

async fn delete_tag(AppState(state): AppState<State>, Path(id): Path<i64>) -> Api<Json<Value>> {
    catalog::delete_tag(&state, id).await?;
    Ok(Json(json!({"deleted": true})))
}

fn matches_etag(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .map(str::trim)
                .any(|value| value == "*" || value.strip_prefix("W/").unwrap_or(value) == tag)
        })
}

fn stored_cover_response(bytes: Vec<u8>, request: &Request) -> Api<Response> {
    let tag = format!("\"cover-{:x}\"", Sha256::digest(&bytes));
    let etag = HeaderValue::from_str(&format!("W/{tag}")).map_err(internal)?;
    let cache_control = HeaderValue::from_static("private, no-cache");
    if matches_etag(request.headers(), &tag) {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [(header::CACHE_CONTROL, cache_control), (header::ETAG, etag)],
        )
            .into_response());
    }
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (header::CACHE_CONTROL, cache_control),
            (header::ETAG, etag),
        ],
        bytes,
    )
        .into_response())
}

async fn serve_cover_for(state: &State, tag_id: i64, request: Request) -> Api<Response> {
    catalog::get_tag(state, tag_id).await?;
    if let Some(cover) = tag_media::stored_cover(state, tag_id).await?
        && let Some(bytes) = cover.image
    {
        let from_catalog = cover.selected_media_id.is_some();
        if !from_catalog || scan::check_source(state).await.is_ok() {
            return stored_cover_response(bytes, &request);
        }
    }
    let Some((media_id, version)) = tag_media::automatic_cover(state, tag_id).await? else {
        return Err(missing());
    };
    serve_preview(state, media_id, version, Variant::Grid, request).await
}

async fn tag_cover(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
    request: Request,
) -> Api<Response> {
    serve_cover_for(&state, id, request).await
}

#[derive(Deserialize)]
struct CoverQuery {
    media_id: Option<i64>,
    crop: Option<String>,
}

async fn save_cover_for(
    state: &State,
    tag_id: i64,
    selection: CoverQuery,
    bytes: Bytes,
) -> Api<Json<Value>> {
    let tag = catalog::get_tag(state, tag_id).await?;
    if !tag_media::valid_cover_jpeg(&bytes) {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "invalid_cover",
            "Choose a JPEG thumbnail up to 1 MiB",
        ));
    }
    if let Some(media_id) = selection.media_id {
        if tag.namespace == "album" {
            // Catalog-backed album covers must reference a photo of the album.
            if !tag_media::cover_contains_media(state, tag_id, media_id).await? {
                return Err(missing());
            }
        } else {
            let asset = media::source(state, media_id)
                .await?
                .filter(|asset| asset.kind == MediaKind::Image);
            if asset.is_none() {
                return Err(missing());
            }
        }
    }
    let crop = selection
        .crop
        .as_deref()
        .map(serde_json::from_str::<[u16; 4]>)
        .transpose()
        .map_err(|_| invalid_crop())?;
    if crop.is_some_and(|[x, y, width, height]| {
        width == 0
            || height == 0
            || u32::from(x) + u32::from(width) > 1000
            || u32::from(y) + u32::from(height) > 1000
    }) {
        return Err(invalid_crop());
    }
    tag_media::save_cover(
        state,
        tag_id,
        &bytes,
        selection.media_id,
        crop.map(|crop| json!(crop)),
    )
    .await?;
    Ok(Json(json!({"saved":true})))
}

async fn save_tag_cover(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
    Query(selection): Query<CoverQuery>,
    bytes: Bytes,
) -> Api<Json<Value>> {
    save_cover_for(&state, id, selection, bytes).await
}

async fn reset_cover_for(state: &State, tag_id: i64) -> Api<()> {
    catalog::get_tag(state, tag_id).await?;
    tag_media::reset_cover(state, tag_id).await?;
    Ok(())
}

async fn reset_tag_cover(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
) -> Api<Json<Value>> {
    reset_cover_for(&state, id).await?;
    Ok(Json(json!({"saved":true})))
}

#[derive(Deserialize)]
struct TagOrder {
    media_id: Option<i64>,
    direction: Option<i8>,
}

async fn order_tag(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
    Json(order): Json<TagOrder>,
) -> Api<Json<catalog::Term>> {
    match (order.media_id, order.direction) {
        (None, None) => tag_media::reset_order(&state, id).await?,
        (Some(media_id), Some(direction @ (-1 | 1))) => {
            tag_media::move_item(&state, id, media_id, direction).await?
        }
        _ => {
            return Err(Error(
                StatusCode::BAD_REQUEST,
                "invalid_order",
                "Choose a valid move",
            ));
        }
    }
    Ok(Json(catalog::get_tag(&state, id).await?))
}

async fn status(AppState(state): AppState<State>) -> Api<Json<Value>> {
    Ok(Json(scan::status(&state).await.map_err(internal)?))
}

async fn complete_setup(AppState(state): AppState<State>) -> Api<Json<Value>> {
    let mounts = scan::setup_mounts(&state).await.map_err(|error| {
        if let Some(error) = error.downcast_ref::<sqlx::Error>() {
            return internal(error);
        }
        Error(
            StatusCode::CONFLICT,
            "setup_source_unavailable",
            "Check that the media directories are mounted and readable before starting the first scan",
        )
    })?;
    scan::complete_setup(&state, &mounts).await?;
    Ok(Json(json!({"setup_complete": true})))
}

async fn start_scan(AppState(state): AppState<State>) -> Api<Json<Value>> {
    if !scan::is_configured(&state.db).await? {
        return Err(Error(
            StatusCode::CONFLICT,
            "setup_required",
            "Complete initial setup before scanning",
        ));
    }
    Ok(Json(json!({"id":scan::queue(&state.db).await?})))
}

#[derive(Deserialize)]
struct RebuildConfirmation {
    confirmed: bool,
    confirmation: String,
}

async fn rebuild_catalog(
    AppState(state): AppState<State>,
    Json(confirm): Json<RebuildConfirmation>,
) -> Api<Json<Value>> {
    if !confirm.confirmed || confirm.confirmation != "REBUILD" {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "rebuild_confirmation_required",
            "Confirm the catalog rebuild and type REBUILD",
        ));
    }
    if !scan::is_configured(&state.db).await? {
        return Err(Error(
            StatusCode::CONFLICT,
            "setup_required",
            "Complete initial setup before scanning",
        ));
    }
    let id = scan::queue_rebuild(&state.db).await?.ok_or(Error(
        StatusCode::CONFLICT,
        "scan_in_progress",
        "Wait for the current scan to finish before rebuilding the catalog",
    ))?;
    Ok(Json(json!({"id":id})))
}

async fn failures(AppState(state): AppState<State>) -> Api<Json<Value>> {
    Ok(Json(json!(media::failures(&state).await?)))
}

async fn retry_previews(AppState(state): AppState<State>) -> Api<Json<Value>> {
    let updated = media::retry_previews(&state).await?;
    Ok(Json(json!({ "queued": updated })))
}

async fn labels(
    AppState(state): AppState<State>,
    Path((target, id)): Path<(String, i64)>,
) -> Api<Json<catalog::Labels>> {
    let target = target.parse().map_err(|()| missing())?;
    Ok(Json(catalog::labels(&state, target, id).await?))
}

async fn label(
    AppState(state): AppState<State>,
    Path((target, id)): Path<(String, i64)>,
    Json(label): Json<catalog::Label>,
) -> Api<Json<catalog::Labels>> {
    if label
        .tag
        .as_deref()
        .is_some_and(|tag| catalog::tag_parts(tag).is_none())
    {
        return Err(invalid_tag());
    }
    let target = target.parse().map_err(|()| missing())?;
    Ok(Json(catalog::label(&state, target, id, label).await?))
}

#[derive(Deserialize)]
struct BulkLabels {
    media_ids: Vec<i64>,
    #[serde(default)]
    tag_ids: Vec<i64>,
    new_tag: Option<String>,
    #[serde(default)]
    remove: bool,
}

async fn bulk_labels(
    AppState(state): AppState<State>,
    Json(mut input): Json<BulkLabels>,
) -> Api<Json<Value>> {
    input.media_ids.sort_unstable();
    input.media_ids.dedup();
    input.tag_ids.sort_unstable();
    input.tag_ids.dedup();
    let tag_count = input.tag_ids.len() + usize::from(input.new_tag.is_some());
    if input.media_ids.is_empty() || tag_count == 0 || (input.remove && input.new_tag.is_some()) {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "invalid_bulk_selection",
            "Select media and tags for this action",
        ));
    }
    if input.media_ids.len() > 10_000 || input.media_ids.len().saturating_mul(tag_count) > 100_000 {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "bulk_selection_too_large",
            "Select fewer media or tags and try again",
        ));
    }
    let new_tag = input
        .new_tag
        .as_deref()
        .map(|name| catalog::tag_parts(name).ok_or_else(invalid_tag))
        .transpose()?;
    let changed = catalog::bulk_label(
        &state,
        &input.media_ids,
        input.tag_ids,
        new_tag
            .as_ref()
            .map(|(namespace, name)| (namespace.as_str(), *name)),
        input.remove,
    )
    .await?;
    Ok(Json(json!({ "changed": changed })))
}

async fn preview(
    AppState(state): AppState<State>,
    Path((id, version, variant)): Path<(i64, i64, String)>,
    request: Request,
) -> Api<Response> {
    let variant: Variant = variant.parse().map_err(|()| missing())?;
    serve_preview(&state, id, version, variant, request).await
}

async fn preview_settings(AppState(state): AppState<State>) -> Api<Json<Value>> {
    let settings = media::profiles::settings(&state).await?;
    let monitor = media::profiles::monitor(&state).await?;
    Ok(Json(json!({
        "grid": settings.grid,
        "large": settings.large,
        "defaults": media::profiles::DEFAULT_SETTINGS,
        "overrides": state.settings.preview_overrides.view(),
        "persistent_bytes": monitor.persistent_bytes,
        "large_bytes": monitor.large_bytes,
        "progress": monitor.progress,
    })))
}

async fn preview_progress(
    AppState(state): AppState<State>,
) -> Api<Json<media::profiles::PreviewMonitor>> {
    Ok(Json(media::profiles::monitor(&state).await?))
}

async fn save_preview_settings(
    AppState(state): AppState<State>,
    Json(settings): Json<media::profiles::Settings>,
) -> Api<Json<Value>> {
    if !settings.valid() {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "invalid_preview_settings",
            "Choose a supported format and a quality from 1 to 100",
        ));
    }
    media::profiles::save(&state, &settings).await?;
    preview_settings(AppState(state)).await
}

async fn clear_preview_cache(
    AppState(state): AppState<State>,
    Json(group): Json<media::profiles::CacheGroup>,
) -> Api<(StatusCode, Json<media::profiles::PreviewMonitor>)> {
    media::profiles::clear_cache(&state, group).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(media::profiles::monitor(&state).await?),
    ))
}

async fn serve_preview(
    state: &State,
    id: i64,
    version: i64,
    variant: Variant,
    mut request: Request,
) -> Api<Response> {
    let source = preview_source(state, id, version, variant).await?;
    let (path, current) = match media::preview(state, id, version, variant)
        .await
        .map_err(internal)?
    {
        media::Preview::Ready { path, current } => (path, current),
        media::Preview::Pending => return Ok(queued_preview()),
        media::Preview::Failed => return Err(preview_failed()),
    };
    let headers = preview_headers(&path, current)?;
    if current && matches_etag(request.headers(), &headers.tag) {
        return Ok(headers.not_modified());
    }
    // Two encodings can be published within the same Last-Modified second.
    request.headers_mut().remove(header::IF_MODIFIED_SINCE);
    let mut response = ServeFile::new(path)
        .oneshot(request)
        .await
        .map_err(internal)?
        .into_response();
    if let Some(value) = video_duration_header(state, id, version, variant, &source).await? {
        response.headers_mut().insert("x-video-duration", value);
    }
    headers.apply_to(&mut response);
    Ok(response)
}

/// Confirms the media source still matches the preview version and that the
/// variant applies to its media kind.
async fn preview_source(
    state: &State,
    id: i64,
    version: i64,
    variant: Variant,
) -> Api<media::Source> {
    let source = media::source(state, id)
        .await?
        .filter(|source| source.version == version)
        .ok_or_else(missing)?;
    if !variant.supports(source.kind) {
        return Err(missing());
    }
    Ok(source)
}

fn queued_preview() -> Response {
    (
        StatusCode::ACCEPTED,
        [(header::RETRY_AFTER, "3")],
        Json(json!({"state":"queued"})),
    )
        .into_response()
}

fn preview_failed() -> Error {
    Error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "preview_failed",
        "Could not generate the preview",
    )
}

/// Validator and cache headers derived from the cached preview file name and
/// whether the cache row matches the current profile.
struct PreviewHeaders {
    tag: String,
    etag: HeaderValue,
    cache_control: HeaderValue,
}

fn preview_headers(path: &std::path::Path, current: bool) -> Api<PreviewHeaders> {
    let filename = path.file_name().ok_or_else(missing)?.to_string_lossy();
    let tag = format!("\"{filename}\"");
    let etag = HeaderValue::from_str(&format!("W/{tag}")).map_err(internal)?;
    let cache_control = HeaderValue::from_static(if current {
        "private, no-cache"
    } else {
        "private, no-store"
    });
    Ok(PreviewHeaders {
        tag,
        etag,
        cache_control,
    })
}

impl PreviewHeaders {
    fn not_modified(&self) -> Response {
        (
            StatusCode::NOT_MODIFIED,
            [
                (header::CACHE_CONTROL, self.cache_control.clone()),
                (header::ETAG, self.etag.clone()),
            ],
        )
            .into_response()
    }

    fn apply_to(&self, response: &mut Response) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, self.cache_control.clone());
        response
            .headers_mut()
            .insert(header::ETAG, self.etag.clone());
    }
}

/// Reads the video duration for variants that expose it, re-reading the source
/// when the worker stored metadata after the first source lookup.
async fn video_duration_header(
    state: &State,
    id: i64,
    version: i64,
    variant: Variant,
    source: &media::Source,
) -> Api<Option<HeaderValue>> {
    if source.kind != MediaKind::Video || !matches!(variant, Variant::VideoStart | Variant::Grid) {
        return Ok(None);
    }
    // The worker can store video_metadata between our first source read
    // and publishing the preview, so read it once more before giving up.
    let metadata = match &source.video_metadata {
        Some(metadata) => Some(metadata.clone()),
        None => media::source(state, id)
            .await?
            .filter(|source| source.version == version)
            .and_then(|source| source.video_metadata),
    };
    let Some(duration) = metadata.as_ref().and_then(media::video_duration) else {
        return Ok(None);
    };
    Ok(HeaderValue::from_str(&duration.to_string()).ok())
}

#[derive(Deserialize)]
struct OriginalQuery {
    #[serde(default)]
    download: bool,
}

async fn original(
    AppState(state): AppState<State>,
    Path(id): Path<i64>,
    Query(query): Query<OriginalQuery>,
    request: Request,
) -> Api<Response> {
    let source = media::source(&state, id).await?.ok_or_else(missing)?;
    scan::check_media_source(&state, &source.path)
        .await
        .map_err(|_| unavailable())?;
    let file = scan::open_original(&state, &source.path)
        .await
        .map_err(|_| unavailable())?;
    let path = std::path::Path::new(&source.path);
    let filename = path.file_name().unwrap_or_default().to_string_lossy();
    let quoted = filename
        .as_bytes()
        .iter()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => {
                char::from(*byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect::<String>();
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let mut response = ServeFile::new_with_mime(scan::descriptor_path(&file), &mime)
        .oneshot(request)
        .await
        .map_err(internal)?
        .into_response();
    let disposition = if query.download {
        "attachment"
    } else {
        "inline"
    };
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("{disposition}; filename*=UTF-8''{quoted}"))
            .map_err(internal)?,
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Settings, State};
    use axum::body::Body;

    fn test_state(secure_cookie: bool) -> State {
        crate::test_state(Settings {
            secure_cookie,
            ..crate::test_settings()
        })
    }

    #[tokio::test]
    async fn responses_include_security_headers_and_optional_hsts() -> anyhow::Result<()> {
        for (secure_cookie, expects_hsts) in [(true, true), (false, false)] {
            let response = router(test_state(secure_cookie))
                .oneshot(Request::get("/api/session").body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let headers = response.headers();
            let csp = headers["content-security-policy"].to_str()?;
            assert!(csp.contains("default-src 'self'"));
            assert!(csp.contains("frame-ancestors 'none'"));
            assert_eq!(headers["x-content-type-options"], "nosniff");
            assert_eq!(headers["x-frame-options"], "DENY");
            assert_eq!(headers["referrer-policy"], "no-referrer");
            assert!(headers.contains_key("permissions-policy"));
            assert_eq!(headers["cross-origin-resource-policy"], "same-origin");
            assert_eq!(
                headers.contains_key("strict-transport-security"),
                expects_hsts
            );
        }
        Ok(())
    }

    #[test]
    fn label_errors_map_scope_conflict_to_invalid_assignment() {
        let error: Error = catalog::LabelError::ScopeConflict.into();
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert_eq!(error.1, "invalid_assignment");
        assert_eq!(
            error.2,
            "Media and albums must have the same optional Site; remove incompatible assignments first"
        );
        let error: Error = catalog::LabelError::Database(sqlx::Error::RowNotFound).into();
        assert_eq!(error.0, StatusCode::NOT_FOUND);
        assert_eq!(error.1, "not_found");
    }

    #[test]
    fn maps_unexpected_errors_and_page_database_errors() {
        let error: Error = sqlx::Error::Protocol("unexpected".into()).into();
        assert_eq!(error.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.1, "internal_error");
        assert_eq!(error.2, "Internal error");
        let error: Error = catalog::PageError::Database(sqlx::Error::RowNotFound).into();
        assert_eq!(error.0, StatusCode::NOT_FOUND);
        assert_eq!(error.1, "not_found");
    }

    #[tokio::test]
    async fn complete_setup_maps_database_errors_to_internal() {
        let state = test_state(false);
        state.db.close().await;
        let error = complete_setup(AppState(state))
            .await
            .expect_err("setup error");
        assert_eq!(error.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.1, "internal_error");
    }
}

#[cfg(all(test, feature = "postgres-tests"))]
mod integration;
