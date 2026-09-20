pub mod cache;
pub mod http;
pub mod postgres;
pub mod sqlite;

use std::sync::Arc;

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::State,
    http::{
        HeaderMap, HeaderName, HeaderValue, Method, Request as HttpRequest, StatusCode, header,
    },
    response::{IntoResponse, Response},
    routing::get,
};
use tower_http::cors::{Any, CorsLayer};

use crate::{
    ApiError, AppContext, Result,
    auth::{bearer_from_header, resolve_github_user},
    blog::{self, BlogConfig, BlogHandle, BlogService},
    db::Database,
    router::{AppRequest, AppResponse, AppRouter, parse_query_string},
    services,
    types::GitHubUser,
};

use self::{cache::CommentCache, http::ReqwestHttpClient, postgres::PostgresDatabase};

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<PostgresDatabase>,
    pub http: Arc<ReqwestHttpClient>,
    pub cache: Arc<CommentCache>,
    pub blog: BlogHandle,
    pub router: Arc<AppRouter>,
    pub base_url: String,
    pub token_cache_ttl: i64,
    pub jwt_secret: Vec<u8>,
    pub google_client_id: Option<String>,
    pub apple_app_id: Option<String>,
    pub github_client_id: Option<String>,
    pub github_client_secret: Option<String>,
    pub account_base_url: Option<String>,
    pub account_audience: Option<String>,
    pub account_internal_secret: Option<String>,
    pub super_admin_account_ids: Option<String>,
    pub discovery_private_jwk: Option<String>,
    pub discovery_public_jwk: Option<String>,
    pub discovery_key_id: Option<String>,
    pub test_discovery_well_known: Option<String>,
    pub test_discovery_dns_txt: Option<String>,
    pub test_bypass_secret: Option<String>,
    pub cors_origin: Option<String>,
}

pub async fn build_app(
    database_url: &str,
    base_url: String,
    token_cache_ttl: i64,
    cache_max_issues: u64,
    cache_ttl_secs: u64,
    jwt_secret: Vec<u8>,
    google_client_id: Option<String>,
    apple_app_id: Option<String>,
    github_client_id: Option<String>,
    github_client_secret: Option<String>,
    account_base_url: Option<String>,
    account_audience: Option<String>,
    account_internal_secret: Option<String>,
    super_admin_account_ids: Option<String>,
    discovery_private_jwk: Option<String>,
    discovery_public_jwk: Option<String>,
    discovery_key_id: Option<String>,
    cors_origin: Option<String>,
) -> Result<Router> {
    let db = Arc::new(PostgresDatabase::connect_and_migrate(database_url).await?);
    let http = Arc::new(ReqwestHttpClient::new()?);
    let cache = Arc::new(CommentCache::new(cache_max_issues, cache_ttl_secs));
    let blog = match BlogConfig::from_env().map_err(ApiError::internal)? {
        Some(config) => Some(
            BlogService::from_config(config)
                .await
                .map_err(|error| ApiError::internal(error.to_string()))?,
        ),
        None => None,
    };

    let state = AppState {
        db,
        http,
        cache,
        blog: blog.clone(),
        router: Arc::new(AppRouter::new()),
        base_url,
        token_cache_ttl,
        jwt_secret,
        google_client_id,
        apple_app_id,
        github_client_id,
        github_client_secret,
        account_base_url,
        account_audience,
        account_internal_secret,
        super_admin_account_ids,
        discovery_private_jwk,
        discovery_public_jwk,
        discovery_key_id,
        test_discovery_well_known: std::env::var("ATRIUM_TEST_DISCOVERY_WELL_KNOWN")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        test_discovery_dns_txt: std::env::var("ATRIUM_TEST_DISCOVERY_DNS_TXT")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        test_bypass_secret: std::env::var("ATRIUM_TEST_BYPASS_SECRET")
            .or_else(|_| std::env::var("XTALK_TEST_BYPASS_SECRET"))
            .ok()
            .filter(|v| !v.trim().is_empty()),
        cors_origin: cors_origin
            .as_ref()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty()),
    };

    let cors = build_cors_layer(&state.cors_origin);
    if let Some(blog) = state.blog.as_ref() {
        blog.start_worker();
    }
    let app = Router::new()
        .route("/health", get(health))
        .fallback(dispatch)
        .with_state(state)
        .merge(blog::router(blog))
        .layer(cors);

    Ok(app)
}

async fn health(State(state): State<AppState>) -> Response {
    let comments_db = state.db.query_opt_value("SELECT 1 AS ok", &[]).await;
    if comments_db.is_err() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"ok": false, "service": "comments"})),
        )
            .into_response();
    }
    if let Some(blog) = state.blog.as_ref()
        && blog.health_check().await.is_err()
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"ok": false, "service": "blog"})),
        )
            .into_response();
    }
    Json(serde_json::json!({"ok": true})).into_response()
}

fn build_cors_layer(cors_origin: &Option<String>) -> CorsLayer {
    let layer = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT]);
    if let Some(origin) = cors_origin {
        if let Ok(value) = axum::http::HeaderValue::from_str(origin) {
            return layer.allow_origin(value).allow_credentials(true);
        }
    }
    layer.allow_origin(Any)
}

async fn dispatch(State(state): State<AppState>, req: HttpRequest<Body>) -> Response {
    match dispatch_inner(state, req).await {
        Ok(response) => response,
        Err(error) => to_axum_response(AppResponse::from_error(error)),
    }
}

async fn dispatch_inner(state: AppState, req: HttpRequest<Body>) -> Result<Response> {
    let (parts, body) = req.into_parts();
    let headers = parts
        .headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|v| (name.as_str().to_ascii_lowercase(), v.to_string()))
        })
        .collect();
    let body = to_bytes(body, 8 * 1024 * 1024)
        .await
        .map_err(|e| ApiError::internal(format!("read request body failed: {}", e)))?;

    let auth_header = header_value(&parts.headers, header::AUTHORIZATION);
    let accept = header_value(&parts.headers, header::ACCEPT);

    let app_req = AppRequest {
        method: parts.method.as_str().to_string(),
        path: parts.uri.path().to_string(),
        path_params: std::collections::HashMap::new(),
        query: parse_query_string(parts.uri.query()),
        headers,
        auth_header,
        accept,
        body,
    };

    let cookie_header = app_req.headers.get("cookie").cloned();
    let user = resolve_request_user(
        &app_req.path,
        app_req.auth_header.as_deref(),
        cookie_header.as_deref(),
        &state,
    )
    .await?;
    let ctx = AppContext {
        db: state.db.as_ref(),
        http: state.http.as_ref(),
        comment_cache: Some(state.cache.as_ref()),
        base_url: &state.base_url,
        user: user.as_ref(),
        jwt_secret: &state.jwt_secret,
        google_client_id: state.google_client_id.as_deref(),
        apple_app_id: state.apple_app_id.as_deref(),
        github_client_id: state.github_client_id.as_deref(),
        github_client_secret: state.github_client_secret.as_deref(),
        account_base_url: state.account_base_url.as_deref(),
        account_audience: state.account_audience.as_deref(),
        account_internal_secret: state.account_internal_secret.as_deref(),
        super_admin_account_ids: state.super_admin_account_ids.as_deref(),
        discovery_private_jwk: state.discovery_private_jwk.as_deref(),
        discovery_public_jwk: state.discovery_public_jwk.as_deref(),
        discovery_key_id: state.discovery_key_id.as_deref(),
        test_discovery_well_known: state.test_discovery_well_known.as_deref(),
        test_discovery_dns_txt: state.test_discovery_dns_txt.as_deref(),
        stateful_sessions: true,
        test_bypass_secret: state.test_bypass_secret.as_deref(),
    };

    let app_response = state.router.handle(app_req, &ctx).await;
    Ok(to_axum_response(app_response))
}

async fn resolve_request_user(
    path: &str,
    auth_header: Option<&str>,
    cookie_header: Option<&str>,
    state: &AppState,
) -> Result<Option<GitHubUser>> {
    #[cfg(any(feature = "test-utils", feature = "worker"))]
    if let Some(header) = auth_header {
        if let Some(user) =
            crate::auth::try_test_bypass(header, state.test_bypass_secret.as_deref())
        {
            let ctx = AppContext {
                db: state.db.as_ref(),
                http: state.http.as_ref(),
                comment_cache: Some(state.cache.as_ref()),
                base_url: &state.base_url,
                user: Some(&user),
                jwt_secret: &state.jwt_secret,
                google_client_id: state.google_client_id.as_deref(),
                apple_app_id: state.apple_app_id.as_deref(),
                github_client_id: state.github_client_id.as_deref(),
                github_client_secret: state.github_client_secret.as_deref(),
                account_base_url: state.account_base_url.as_deref(),
                account_audience: state.account_audience.as_deref(),
                account_internal_secret: state.account_internal_secret.as_deref(),
                super_admin_account_ids: state.super_admin_account_ids.as_deref(),
                discovery_private_jwk: state.discovery_private_jwk.as_deref(),
                discovery_public_jwk: state.discovery_public_jwk.as_deref(),
                discovery_key_id: state.discovery_key_id.as_deref(),
                test_discovery_well_known: state.test_discovery_well_known.as_deref(),
                test_discovery_dns_txt: state.test_discovery_dns_txt.as_deref(),
                stateful_sessions: true,
                test_bypass_secret: state.test_bypass_secret.as_deref(),
            };
            services::native::upsert_auth_user(&ctx, &user).await?;
            return Ok(Some(user));
        }
    }

    if path.starts_with("/api/v1/auth/refresh") || path.ends_with("/authorize") {
        return Ok(None);
    }

    if path.starts_with("/api/v1/") {
        let ctx = AppContext {
            db: state.db.as_ref(),
            http: state.http.as_ref(),
            comment_cache: Some(state.cache.as_ref()),
            base_url: &state.base_url,
            user: None,
            jwt_secret: &state.jwt_secret,
            google_client_id: state.google_client_id.as_deref(),
            apple_app_id: state.apple_app_id.as_deref(),
            github_client_id: state.github_client_id.as_deref(),
            github_client_secret: state.github_client_secret.as_deref(),
            account_base_url: state.account_base_url.as_deref(),
            account_audience: state.account_audience.as_deref(),
            account_internal_secret: state.account_internal_secret.as_deref(),
            super_admin_account_ids: state.super_admin_account_ids.as_deref(),
            discovery_private_jwk: state.discovery_private_jwk.as_deref(),
            discovery_public_jwk: state.discovery_public_jwk.as_deref(),
            discovery_key_id: state.discovery_key_id.as_deref(),
            test_discovery_well_known: state.test_discovery_well_known.as_deref(),
            test_discovery_dns_txt: state.test_discovery_dns_txt.as_deref(),
            stateful_sessions: true,
            test_bypass_secret: state.test_bypass_secret.as_deref(),
        };
        return services::native::resolve_native_request_user(&ctx, auth_header, cookie_header)
            .await;
    }

    let token = bearer_from_header(auth_header)?;
    match token {
        None => Ok(None),
        Some(token) => {
            let user = resolve_github_user(
                state.db.as_ref(),
                state.http.as_ref(),
                &token,
                state.token_cache_ttl,
            )
            .await?;
            Ok(Some(user))
        }
    }
}

fn to_axum_response(app: AppResponse) -> Response {
    let mut response = Response::new(Body::from(app.body));
    *response.status_mut() =
        StatusCode::from_u16(app.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

    for (name, value) in app.headers {
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response.headers_mut().append(header_name, header_value);
        }
    }

    response
}

fn header_value(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{body::Body, extract::State, http::Request as HttpRequest};

    use super::{
        AppRouter, AppState, CommentCache, PostgresDatabase, ReqwestHttpClient, dispatch, postgres,
        resolve_request_user,
    };
    use crate::{
        AppContext,
        auth::hash_token,
        db::{Database, DbValue},
        types::GitHubUser,
    };

    async fn make_db() -> (tempfile::TempPath, Arc<PostgresDatabase>) {
        let db_file = tempfile::NamedTempFile::new()
            .expect("temp file")
            .into_temp_path();
        let db_url = postgres::test_database_url().await;
        let db = PostgresDatabase::connect_and_migrate(&db_url)
            .await
            .expect("db init");
        (db_file, Arc::new(db))
    }

    async fn make_state() -> (tempfile::TempPath, AppState) {
        let (db_file, db) = make_db().await;
        let http = ReqwestHttpClient::new().expect("http");
        let state = AppState {
            db,
            http: Arc::new(http),
            cache: Arc::new(CommentCache::new(100, 60)),
            blog: None,
            router: Arc::new(AppRouter::new()),
            base_url: "http://localhost".to_string(),
            token_cache_ttl: 3600,
            jwt_secret: b"test-jwt-secret-at-least-32-bytes!!".to_vec(),
            google_client_id: None,
            apple_app_id: None,
            github_client_id: None,
            github_client_secret: None,
            account_base_url: None,
            account_audience: None,
            account_internal_secret: None,
            super_admin_account_ids: Some("admin@test.com".to_string()),
            discovery_private_jwk: None,
            discovery_public_jwk: None,
            discovery_key_id: None,
            test_discovery_well_known: None,
            test_discovery_dns_txt: None,
            test_bypass_secret: None,
            cors_origin: None,
        };
        (db_file, state)
    }

    #[tokio::test]
    async fn resolve_request_user_supports_github_bearer() {
        let (_db_file, state) = make_state().await;
        state
            .db
            .execute(
                "INSERT INTO users (id, login, email, avatar_url, type, site_admin, cached_at) VALUES \
                 (?1, ?2, ?3, ?4, ?5, ?6, datetime('now'))",
                &[
                    DbValue::Integer(42),
                    DbValue::Text("alice".to_string()),
                    DbValue::Text("alice@test.com".to_string()),
                    DbValue::Text("https://avatars/a".to_string()),
                    DbValue::Text("User".to_string()),
                    DbValue::Integer(0),
                ],
            )
            .await
            .expect("insert user");
        state
            .db
            .execute(
                "INSERT INTO token_cache (token_hash, provider, user_id, cached_at, expires_at) VALUES (?1, 'github', ?2, datetime('now'), datetime('now', '+3600 seconds'))",
                &[
                    DbValue::Text(hash_token("gh-token")),
                    DbValue::Integer(42),
                ],
            )
            .await
            .expect("insert token cache");

        let user = resolve_request_user("/repos/o/r/issues", Some("Bearer gh-token"), None, &state)
            .await
            .expect("resolve user")
            .expect("has user");
        assert_eq!(user.login, "alice");
    }

    #[tokio::test]
    async fn resolve_request_user_falls_back_to_access_cookie() {
        let (_db_file, state) = make_state().await;
        // Insert a user and issue a real JWT for it.
        state
            .db
            .execute(
                "INSERT INTO users (id, login, email, avatar_url, type, site_admin, cached_at) VALUES \
                 (?1, ?2, ?3, ?4, ?5, ?6, datetime('now'))",
                &[
                    DbValue::Integer(88),
                    DbValue::Text("cookieuser".to_string()),
                    DbValue::Text("cu@test.com".to_string()),
                    DbValue::Text("https://avatars/cu".to_string()),
                    DbValue::Text("User".to_string()),
                    DbValue::Integer(0),
                ],
            )
            .await
            .expect("insert user");

        let user = GitHubUser {
            id: 88,
            display_name: "cookieuser".to_string(),
            login: "cookieuser".to_string(),
            email: "cu@test.com".to_string(),
            avatar_url: "https://avatars/cu".to_string(),
            r#type: "User".to_string(),
            site_admin: false,
            account_sub: None,
            cached_at: None,
        };
        let ctx = AppContext {
            db: state.db.as_ref(),
            http: state.http.as_ref(),
            comment_cache: None,
            base_url: "http://localhost",
            user: None,
            jwt_secret: &state.jwt_secret,
            google_client_id: None,
            apple_app_id: None,
            github_client_id: None,
            github_client_secret: None,
            account_base_url: None,
            account_audience: None,
            account_internal_secret: None,
            super_admin_account_ids: None,
            discovery_private_jwk: None,
            discovery_public_jwk: None,
            discovery_key_id: None,
            test_discovery_well_known: None,
            test_discovery_dns_txt: None,
            stateful_sessions: false,
            test_bypass_secret: None,
        };
        let tokens = crate::services::auth::issue_xtalk_jwt(&ctx, &user)
            .await
            .expect("issue jwt");

        let cookie_header = format!("atrium_access={}", tokens.access_token);
        let resolved = resolve_request_user(
            "/api/v1/repos/o/r/threads",
            None,
            Some(&cookie_header),
            &state,
        )
        .await
        .expect("resolve user")
        .expect("has user");
        assert_eq!(resolved.login, "cookieuser");

        // No auth header and no cookie → None.
        let none = resolve_request_user("/api/v1/repos/o/r/threads", None, None, &state)
            .await
            .expect("resolve none");
        assert!(none.is_none());
    }

    #[tokio::test]
    async fn dispatch_turns_errors_into_http_response() {
        let (_db_file, state) = make_state().await;
        let req = HttpRequest::builder()
            .method("GET")
            .uri("/repos/o/r/issues")
            .header("Authorization", "Basic invalid")
            .body(Body::empty())
            .expect("request");

        let resp = dispatch(State(state), req).await;
        assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
    }
}
