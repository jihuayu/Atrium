//! Durable, single-blog Notion content backend.
//!
//! Blog tables share Atrium's PostgreSQL schema, using a blog_ prefix.
//! Public readers only see an already committed snapshot; Notion is
//! never queried from a public request handler.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    env,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, FixedOffset, NaiveDate, TimeZone, Utc};
use hmac::{Hmac, Mac};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{
    PgPool, Postgres, Row, Transaction,
    postgres::{PgConnectOptions, PgPoolOptions},
};

const SCHEMA_VERSION: i64 = 1;
const DEFAULT_NOTION_API_BASE_URL: &str = "https://api.notion.com/v1";
const DEFAULT_NOTION_API_VERSION: &str = "2025-09-03";
const DEFAULT_SYNC_INTERVAL_SECONDS: u64 = 300;
const DEFAULT_CALLBACK_TIMEOUT_SECONDS: u64 = 10;
const MAX_JOB_BATCH: usize = 32;
const MAX_CALLBACK_BATCH: usize = 32;
// These limits are intentionally far above a normal blog, but prevent a
// malformed or buggy upstream cursor from holding the single worker forever.
const MAX_NOTION_DATA_SOURCE_QUERY_PAGES: usize = 1_000;
const MAX_NOTION_DATA_SOURCE_RESULTS: usize = 100_000;
const MAX_NOTION_BLOCK_CHILDREN_PAGES: usize = 1_000;
const MAX_NOTION_BLOCK_CHILDREN: usize = 100_000;
const MAX_NOTION_DOCUMENT_PARENTS: usize = 50_000;
const MAX_NOTION_DOCUMENT_BLOCKS: usize = 200_000;
const POST_SELECT_SQL: &str = "SELECT page_id, title, slug, summary, lang, tags_json, type_json, status_json, formats_json, full_width, date_millis, published, source_order, document_json, document_fetched_at, last_edited_time, cover_url, cover_type, properties_json FROM blog_posts";

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Configuration is deliberately environment-only for production so callers
/// cannot select an arbitrary Notion source or callback target.
#[derive(Clone, Debug)]
pub struct BlogConfig {
    pub database_url: String,
    pub notion_api_base_url: String,
    pub notion_integration_token: String,
    pub notion_data_source_id: String,
    pub notion_api_version: String,
    pub webhook_verification_token: Option<String>,
    pub revalidate_url: String,
    pub revalidate_token: String,
    pub admin_sync_token: String,
    pub sort_by_date: bool,
    pub timezone: String,
    pub sync_interval_seconds: u64,
    pub document_refresh_seconds: u64,
    pub callback_timeout_seconds: u64,
}

impl BlogConfig {
    /// Returns `Ok(None)` when the opt-in content service is disabled.
    pub fn from_env() -> std::result::Result<Option<Self>, String> {
        if !env_flag("ATRIUM_BLOG_ENABLED") {
            return Ok(None);
        }

        let database_url = required_env("ATRIUM_DATABASE_URL")?;
        let notion_integration_token = required_env("NOTION_INTEGRATION_TOKEN")?;
        let notion_data_source_id = required_env("NOTION_DATA_SOURCE_ID")?;
        let revalidate_url = required_env("BLOG_REVALIDATE_URL")?;
        let revalidate_token = required_env("BLOG_REVALIDATE_TOKEN")?;
        let admin_sync_token = required_env("BLOG_ADMIN_SYNC_TOKEN")?;
        let notion_api_base_url = env_nonempty("NOTION_API_BASE_URL")
            .or_else(|| env_nonempty("ATRIUM_NOTION_API_BASE_URL"))
            .unwrap_or_else(|| DEFAULT_NOTION_API_BASE_URL.to_string());

        ensure_http_url("NOTION_API_BASE_URL", &notion_api_base_url)?;
        ensure_http_url("BLOG_REVALIDATE_URL", &revalidate_url)?;

        Ok(Some(Self {
            database_url,
            notion_api_base_url: notion_api_base_url.trim_end_matches('/').to_string(),
            notion_integration_token,
            notion_data_source_id,
            notion_api_version: env_nonempty("NOTION_API_VERSION")
                .unwrap_or_else(|| DEFAULT_NOTION_API_VERSION.to_string()),
            webhook_verification_token: env_nonempty("NOTION_WEBHOOK_VERIFICATION_TOKEN"),
            revalidate_url,
            revalidate_token,
            admin_sync_token,
            sort_by_date: env_flag("BLOG_SORT_BY_DATE"),
            timezone: env_nonempty("BLOG_TIMEZONE").unwrap_or_else(|| "Asia/Shanghai".to_string()),
            sync_interval_seconds: env_u64("BLOG_SYNC_INTERVAL_SECONDS")
                .unwrap_or(DEFAULT_SYNC_INTERVAL_SECONDS)
                .clamp(5, 86_400),
            document_refresh_seconds: env_u64("BLOG_DOCUMENT_REFRESH_SECONDS")
                .unwrap_or(900)
                .clamp(60, 86_400),
            callback_timeout_seconds: env_u64("BLOG_CALLBACK_TIMEOUT_SECONDS")
                .unwrap_or(DEFAULT_CALLBACK_TIMEOUT_SECONDS)
                .clamp(1, 60),
        }))
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn required_env(name: &str) -> std::result::Result<String, String> {
    env_nonempty(name).ok_or_else(|| format!("{} is required when ATRIUM_BLOG_ENABLED=true", name))
}

fn env_flag(name: &str) -> bool {
    matches!(
        env::var(name)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn env_u64(name: &str) -> Option<u64> {
    env_nonempty(name).and_then(|value| value.parse::<u64>().ok())
}

fn ensure_http_url(name: &str, value: &str) -> std::result::Result<(), String> {
    let parsed =
        url::Url::parse(value).map_err(|_| format!("{} must be an absolute http(s) URL", name))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!("{} must be an absolute http(s) URL", name));
    }
    Ok(())
}

#[derive(Clone)]
pub struct BlogService {
    pool: PgPool,
    client: Client,
    config: BlogConfig,
    worker_lock: Arc<tokio::sync::Mutex<()>>,
    notion_next_request: Arc<tokio::sync::Mutex<tokio::time::Instant>>,
}

pub type BlogHandle = Option<Arc<BlogService>>;

#[derive(Clone)]
struct BlogRouteState {
    service: BlogHandle,
}

/// The blog router owns its own small state, allowing the existing comment
/// fallback router to remain unchanged when the feature is disabled.
pub fn router(service: BlogHandle) -> Router {
    Router::new()
        .route("/api/v1/blog/posts", get(list_posts))
        .route("/api/v1/blog/posts/by-slug", get(get_post_by_slug))
        .route("/api/v1/blog/posts/{page_id}/document", get(get_document))
        .route("/api/v1/blog/posts/{page_id}/og", get(get_og))
        .route("/api/v1/blog/tags", get(list_tags))
        .route("/api/v1/blog/search", get(search_posts))
        .route("/api/v1/blog/webhooks/notion", post(notion_webhook))
        .route("/api/v1/blog/admin/sync", post(admin_sync))
        .route("/api/v1/blog/admin/sync/{job_id}", get(sync_status))
        .route(
            "/api/v1/blog/admin/webhook-enrollment",
            get(webhook_enrollment_status).post(webhook_enrollment),
        )
        .with_state(BlogRouteState { service })
}

impl BlogService {
    pub async fn from_config(config: BlogConfig) -> BlogResult<Arc<Self>> {
        let options = PgConnectOptions::from_str(&config.database_url)
            .map_err(|_| BlogError::internal("invalid blog database URL"))?;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(options)
            .await
            .map_err(|_| BlogError::internal("blog database connection failed"))?;
        initialize_schema(&pool).await?;
        let client = Client::builder()
            .user_agent("atrium-blog/1")
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(config.callback_timeout_seconds))
            .build()
            .map_err(|_| BlogError::internal("blog HTTP client setup failed"))?;
        Ok(Arc::new(Self {
            pool,
            client,
            config,
            worker_lock: Arc::new(tokio::sync::Mutex::new(())),
            notion_next_request: Arc::new(tokio::sync::Mutex::new(tokio::time::Instant::now())),
        }))
    }

    pub fn start_worker(self: &Arc<Self>) {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                if let Err(error) = service.process_due_work().await {
                    eprintln!("blog worker cycle failed: {}", error.message);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    pub async fn health_check(&self) -> BlogResult<()> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map_err(|_| BlogError::unavailable("blog database is unavailable"))?;
        Ok(())
    }

    /// Drains already-due jobs and callback deliveries. Public for functional
    /// tests and for an operator-triggered in-process recovery cycle.
    pub async fn process_due_work(&self) -> BlogResult<usize> {
        let _worker_guard = self.worker_lock.lock().await;
        self.recover_stale_work().await?;
        self.enqueue_periodic_sync_if_due().await?;
        let mut count = 0;
        // Deliver an already committed invalidation before beginning another
        // potentially slow Notion job. This keeps a noisy source queue from
        // delaying an earlier snapshot's cache refresh.
        if self.deliver_one_outbox().await? {
            count += 1;
        }
        for _ in 0..MAX_JOB_BATCH {
            if !self.process_one_job().await? {
                break;
            }
            count += 1;
            // A slow Notion queue must not starve an already committed cache
            // invalidation. Delivery itself never holds a SQLite transaction.
            if self.deliver_one_outbox().await? {
                count += 1;
            }
        }
        for _ in 0..MAX_CALLBACK_BATCH {
            if !self.deliver_one_outbox().await? {
                break;
            }
            count += 1;
        }
        Ok(count)
    }

    async fn recover_stale_work(&self) -> BlogResult<()> {
        let stale_before = now_millis().saturating_sub(60_000);
        let now = now_millis();
        sqlx::query(
            "UPDATE blog_sync_jobs SET status = 'retry', next_attempt_at = $1, updated_at = $1, last_error = COALESCE(last_error, 'worker recovery') WHERE status = 'running' AND updated_at < $2",
        )
        .bind(now)
        .bind(stale_before)
        .execute(&self.pool)
        .await
        .map_err(|_| BlogError::internal("recover stale blog sync job failed"))?;
        sqlx::query(
            "UPDATE blog_outbox SET status = 'retry', next_attempt_at = $1, updated_at = $1, last_error = COALESCE(last_error, 'worker recovery') WHERE status = 'sending' AND updated_at < $2",
        )
        .bind(now)
        .bind(stale_before)
        .execute(&self.pool)
        .await
        .map_err(|_| BlogError::internal("recover stale cache notification failed"))?;
        Ok(())
    }

    async fn enqueue_periodic_sync_if_due(&self) -> BlogResult<()> {
        let meta = self.snapshot_meta().await?;
        if now_millis() < meta.next_poll_at {
            return Ok(());
        }
        let queued: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM blog_sync_jobs WHERE kind = 'full' AND status IN ('queued', 'running', 'retry') LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| BlogError::internal("read blog sync queue failed"))?;
        if queued.is_none() {
            self.enqueue_job("full", None, None).await?;
        }
        Ok(())
    }

    pub async fn enqueue_admin_sync(
        &self,
        mode: &str,
        page_id: Option<&str>,
    ) -> BlogResult<String> {
        match mode {
            "full" => self.enqueue_job("full", None, None).await,
            "page" => {
                let page_id = page_id
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        BlogError::bad_request(
                            "page_id_required",
                            "pageId is required for page sync",
                        )
                    })?;
                // A page event is reconciled through the configured data source
                // rather than trusting a caller-provided upstream identity.
                self.enqueue_job("page", Some(page_id), None).await
            }
            _ => Err(BlogError::bad_request(
                "invalid_mode",
                "mode must be full or page",
            )),
        }
    }

    async fn enqueue_job(
        &self,
        kind: &str,
        page_id: Option<&str>,
        inbox_id: Option<&str>,
    ) -> BlogResult<String> {
        // Coalesce queued full snapshots. A running job is deliberately not
        // coalesced: its upstream query may already have completed before the
        // new event arrived, so a successor job is required for correctness.
        if kind == "full" {
            let queued: Option<String> = sqlx::query_scalar(
                "SELECT id FROM blog_sync_jobs WHERE kind = 'full' AND status IN ('queued', 'retry') ORDER BY created_at ASC LIMIT 1",
            )
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| BlogError::internal("read blog sync queue failed"))?;
            if let Some(id) = queued {
                return Ok(id);
            }
        } else if kind == "page" {
            let Some(page_id) = page_id else {
                return Err(BlogError::bad_request(
                    "page_id_required",
                    "pageId is required for page sync",
                ));
            };
            let queued: Option<String> = sqlx::query_scalar(
                "SELECT id FROM blog_sync_jobs WHERE kind = 'page' AND page_id = $1 AND status IN ('queued', 'retry') ORDER BY created_at ASC LIMIT 1",
            )
            .bind(page_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| BlogError::internal("read blog sync queue failed"))?;
            if let Some(id) = queued {
                return Ok(id);
            }
        }
        let id = new_id("job");
        let now = now_millis();
        sqlx::query(
            "INSERT INTO blog_sync_jobs (id, kind, page_id, inbox_id, status, attempts, next_attempt_at, created_at, updated_at) VALUES ($1, $2, $3, $4, 'queued', 0, $5, $5, $5)",
        )
        .bind(&id)
        .bind(kind)
        .bind(page_id)
        .bind(inbox_id)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|_| BlogError::internal("create blog sync job failed"))?;
        Ok(id)
    }

    async fn process_one_job(&self) -> BlogResult<bool> {
        let now = now_millis();
        let row = sqlx::query(
            "SELECT id, kind, page_id, inbox_id, attempts FROM blog_sync_jobs WHERE status IN ('queued', 'retry') AND next_attempt_at <= $1 ORDER BY created_at ASC LIMIT 1",
        )
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| BlogError::internal("read blog sync queue failed"))?;
        let Some(row) = row else {
            return Ok(false);
        };
        let id: String = row
            .try_get("id")
            .map_err(|_| BlogError::internal("decode blog job failed"))?;
        let kind: String = row
            .try_get("kind")
            .map_err(|_| BlogError::internal("decode blog job failed"))?;
        let page_id: Option<String> = row
            .try_get("page_id")
            .map_err(|_| BlogError::internal("decode blog job failed"))?;
        let attempts: i64 = row
            .try_get("attempts")
            .map_err(|_| BlogError::internal("decode blog job failed"))?;

        let claimed = sqlx::query(
            "UPDATE blog_sync_jobs SET status = 'running', attempts = attempts + 1, updated_at = $2 WHERE id = $1 AND status IN ('queued', 'retry')",
        )
        .bind(&id)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|_| BlogError::internal("claim blog sync job failed"))?
        .rows_affected();
        if claimed == 0 {
            return Ok(true);
        }

        // Page jobs retain the configured data-source query as the
        // authorization boundary, then fetch only that page's recursive body.
        let result = match kind.as_str() {
            "full" => self.sync_full_snapshot().await,
            "page" => match page_id.as_deref() {
                Some(page_id) => self.sync_page_snapshot(page_id).await,
                None => Err(BlogError::bad_request(
                    "invalid_job",
                    "page sync is missing pageId",
                )),
            },
            _ => Err(BlogError::bad_request(
                "invalid_job",
                "unknown blog job kind",
            )),
        };
        match result {
            Ok(()) => {
                let mut tx = self
                    .pool
                    .begin()
                    .await
                    .map_err(|_| BlogError::internal("complete blog job failed"))?;
                sqlx::query("UPDATE blog_sync_jobs SET status = 'succeeded', completed_at = $2, updated_at = $2, last_error = NULL WHERE id = $1")
                    .bind(&id)
                    .bind(now_millis())
                    .execute(&mut *tx)
                    .await
                    .map_err(|_| BlogError::internal("complete blog job failed"))?;
                // A coalesced job can represent several durable webhook
                // records.  Mark every record linked to this job, not only
                // the first one stored in blog_sync_jobs.inbox_id.
                sqlx::query(
                    "UPDATE blog_webhook_inbox SET status = 'processed', processed_at = $2 WHERE job_id = $1 AND status = 'queued'",
                )
                .bind(&id)
                .bind(now_millis())
                .execute(&mut *tx)
                .await
                .map_err(|_| BlogError::internal("complete webhook inbox entries failed"))?;
                tx.commit()
                    .await
                    .map_err(|_| BlogError::internal("complete blog job failed"))?;
            }
            Err(error) => {
                let delay = error
                    .retry_after_ms
                    .unwrap_or_else(|| retry_delay_ms(attempts + 1));
                let retry_at = now_millis().saturating_add(delay);
                sqlx::query("UPDATE blog_sync_jobs SET status = 'retry', next_attempt_at = $2, updated_at = $3, last_error = $4 WHERE id = $1")
                    .bind(&id)
                    .bind(retry_at)
                    .bind(now_millis())
                    .bind(error.message)
                    .execute(&self.pool)
                    .await
                    .map_err(|_| BlogError::internal("reschedule blog job failed"))?;
            }
        }
        Ok(true)
    }

    async fn sync_full_snapshot(&self) -> BlogResult<()> {
        let pages = self.query_all_data_source_pages().await?;
        let previous = self.load_all_posts().await?;
        // Validate the complete authoritative enumeration before making any
        // local decision. Once this succeeds, rows absent from it and rows
        // now explicitly hidden are safe negative facts even if a later,
        // unrelated document fetch fails.
        let mut candidates = pages
            .iter()
            .enumerate()
            .map(|(source_order, page)| self.map_page_to_candidate(page, source_order as i64))
            .collect::<BlogResult<Vec<_>>>()?;
        self.commit_confirmed_negative_changes(&candidates).await?;
        let refresh_before = now_millis().saturating_sub(
            i64::try_from(self.config.document_refresh_seconds)
                .unwrap_or(900)
                .saturating_mul(1_000),
        );
        for candidate in &mut candidates {
            if candidate.published {
                let reusable = previous.get(&candidate.post.id).filter(|old| {
                    old.published
                        && old.last_edited_time == candidate.last_edited_time
                        && old.document_json.is_some()
                        && old
                            .document_fetched_at
                            .is_some_and(|at| at >= refresh_before)
                });
                if let Some(old) = reusable {
                    candidate.document = old
                        .document_json
                        .as_deref()
                        .and_then(|document| serde_json::from_str(document).ok());
                    candidate.document_fetched_at = old.document_fetched_at;
                }
                if candidate.document.is_none() {
                    candidate.document = Some(self.fetch_document(&candidate.post.id).await?);
                    candidate.document_fetched_at = Some(now_millis());
                }
            }
        }
        self.commit_snapshot(candidates, &[], true).await
    }

    async fn sync_page_snapshot(&self, page_id: &str) -> BlogResult<()> {
        // The source query remains the authorization boundary. Unlike a full
        // sync, only the changed page's document is recursively fetched.
        let pages = self.query_all_data_source_pages().await?;
        let page = pages.into_iter().enumerate().find(|(_, page)| {
            page.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id == page_id)
        });
        let Some((source_order, page)) = page else {
            let removals = vec![page_id.to_string()];
            return self.commit_snapshot(Vec::new(), &removals, false).await;
        };
        let mut candidate = self.map_page_to_candidate(&page, source_order as i64)?;
        if candidate.published {
            candidate.document = Some(self.fetch_document(&candidate.post.id).await?);
            candidate.document_fetched_at = Some(now_millis());
        }
        self.commit_snapshot(vec![candidate], &[], false).await
    }

    async fn query_all_data_source_pages(&self) -> BlogResult<Vec<Value>> {
        let mut pages = Vec::new();
        let mut next_cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut request_pages = 0_usize;
        loop {
            if request_pages >= MAX_NOTION_DATA_SOURCE_QUERY_PAGES {
                return Err(BlogError::upstream(
                    "Notion data source pagination exceeded the configured limit",
                ));
            }
            request_pages += 1;
            let mut body = Map::new();
            body.insert("page_size".to_string(), json!(100));
            if let Some(cursor) = next_cursor.as_ref() {
                body.insert("start_cursor".to_string(), json!(cursor));
            }
            let value = self
                .notion_request(
                    reqwest::Method::POST,
                    &format!("/data_sources/{}/query", self.config.notion_data_source_id),
                    Some(Value::Object(body)),
                )
                .await?;
            let results = value
                .get("results")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    BlogError::upstream("Notion returned an invalid data source page")
                })?;
            if pages.len().saturating_add(results.len()) > MAX_NOTION_DATA_SOURCE_RESULTS {
                return Err(BlogError::upstream(
                    "Notion data source result count exceeded the configured limit",
                ));
            }
            pages.extend(results.iter().cloned());
            let has_more = value
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_more {
                break;
            }
            let cursor = value
                .get("next_cursor")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|value| !value.is_empty());
            let Some(cursor) = cursor else {
                return Err(BlogError::upstream(
                    "Notion returned an incomplete data source page",
                ));
            };
            if !seen_cursors.insert(cursor.clone()) {
                return Err(BlogError::upstream(
                    "Notion repeated a data source pagination cursor",
                ));
            }
            next_cursor = Some(cursor);
        }
        Ok(pages)
    }

    async fn fetch_document(&self, page_id: &str) -> BlogResult<Value> {
        let mut child_blocks: HashMap<String, Vec<Value>> = HashMap::new();
        let mut queue = VecDeque::from([page_id.to_string()]);
        let mut visited = HashSet::new();
        let mut total_blocks = 0_usize;
        while let Some(parent_id) = queue.pop_front() {
            if !visited.insert(parent_id.clone()) {
                continue;
            }
            if visited.len() > MAX_NOTION_DOCUMENT_PARENTS {
                return Err(BlogError::upstream(
                    "Notion document parent count exceeded the configured limit",
                ));
            }
            let children = self.list_all_block_children(&parent_id).await?;
            total_blocks = total_blocks.saturating_add(children.len());
            if total_blocks > MAX_NOTION_DOCUMENT_BLOCKS {
                return Err(BlogError::upstream(
                    "Notion document block count exceeded the configured limit",
                ));
            }
            for child in &children {
                let id = child.get("id").and_then(Value::as_str).unwrap_or("").trim();
                if !id.is_empty()
                    && child
                        .get("has_children")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    queue.push_back(id.to_string());
                }
            }
            child_blocks.insert(parent_id, children);
        }
        Ok(normalize_notion_document(page_id, child_blocks))
    }

    async fn list_all_block_children(&self, block_id: &str) -> BlogResult<Vec<Value>> {
        let mut blocks = Vec::new();
        let mut next_cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut request_pages = 0_usize;
        loop {
            if request_pages >= MAX_NOTION_BLOCK_CHILDREN_PAGES {
                return Err(BlogError::upstream(
                    "Notion block-child pagination exceeded the configured limit",
                ));
            }
            request_pages += 1;
            let mut path = format!("/blocks/{}/children?page_size=100", block_id);
            if let Some(cursor) = next_cursor.as_ref() {
                path.push_str("&start_cursor=");
                path.push_str(&urlencoding::encode(cursor));
            }
            let value = self
                .notion_request(reqwest::Method::GET, &path, None)
                .await?;
            let results = value
                .get("results")
                .and_then(Value::as_array)
                .ok_or_else(|| BlogError::upstream("Notion returned invalid block children"))?;
            if blocks.len().saturating_add(results.len()) > MAX_NOTION_BLOCK_CHILDREN {
                return Err(BlogError::upstream(
                    "Notion block-child result count exceeded the configured limit",
                ));
            }
            blocks.extend(results.iter().cloned());
            let has_more = value
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_more {
                break;
            }
            let cursor = value
                .get("next_cursor")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|value| !value.is_empty());
            let Some(cursor) = cursor else {
                return Err(BlogError::upstream(
                    "Notion returned incomplete block children",
                ));
            };
            if !seen_cursors.insert(cursor.clone()) {
                return Err(BlogError::upstream(
                    "Notion repeated a block-child pagination cursor",
                ));
            }
            next_cursor = Some(cursor);
        }
        Ok(blocks)
    }

    async fn notion_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> BlogResult<Value> {
        let url = format!("{}{}", self.config.notion_api_base_url, path);
        // Notion's sustained request limit is low. A single service worker
        // serializes requests through this gate and retries the same page/block
        // request in place, preserving completed pagination work on a 429.
        let mut last_retry_after = None;
        for attempt in 0..3_i64 {
            self.wait_for_notion_slot().await;
            let mut request = self
                .client
                .request(method.clone(), &url)
                .header(
                    "Authorization",
                    format!("Bearer {}", self.config.notion_integration_token),
                )
                .header("Notion-Version", &self.config.notion_api_version)
                .header("Accept", "application/json");
            if let Some(body) = body.as_ref() {
                request = request.json(body);
            }
            let response = request.send().await;
            let retryable = match response {
                Ok(response) => {
                    let retry_after_ms = response
                        .headers()
                        .get("retry-after")
                        .and_then(|value| value.to_str().ok())
                        .and_then(parse_retry_after_ms);
                    if response.status().is_success() {
                        return response
                            .json::<Value>()
                            .await
                            .map_err(|_| BlogError::upstream("Notion returned invalid JSON"));
                    }
                    last_retry_after = retry_after_ms;
                    response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || response.status().is_server_error()
                }
                Err(_) => true,
            };
            if !retryable || attempt == 2 {
                return Err(BlogError::upstream_with_retry(
                    "Notion request was rejected",
                    last_retry_after,
                ));
            }
            let delay = last_retry_after.unwrap_or_else(|| retry_delay_ms(attempt + 1));
            self.defer_notion_requests(delay).await;
        }
        Err(BlogError::upstream("Notion request failed"))
    }

    async fn wait_for_notion_slot(&self) {
        let wait_for = {
            let mut next = self.notion_next_request.lock().await;
            let now = tokio::time::Instant::now();
            let slot = (*next).max(now);
            let wait_for = slot.checked_duration_since(now);
            *next = slot + Duration::from_millis(350);
            wait_for
        };
        if let Some(wait_for) = wait_for {
            tokio::time::sleep(wait_for).await;
        }
    }

    async fn defer_notion_requests(&self, delay_ms: i64) {
        let delay = Duration::from_millis(u64::try_from(delay_ms.max(0)).unwrap_or(300_000));
        {
            let mut next = self.notion_next_request.lock().await;
            let deferred = tokio::time::Instant::now() + delay;
            if deferred > *next {
                *next = deferred;
            }
        }
        tokio::time::sleep(delay).await;
    }

    fn map_page_to_candidate(&self, page: &Value, source_order: i64) -> BlogResult<SyncCandidate> {
        let object = page
            .as_object()
            .ok_or_else(|| BlogError::upstream("Notion returned an invalid page"))?;
        let id = required_string(object, "id", "Notion page is missing id")?;
        let created_time = required_string(
            object,
            "created_time",
            "Notion page is missing created_time",
        )?;
        let last_edited_time = required_string(
            object,
            "last_edited_time",
            "Notion page is missing last_edited_time",
        )?;
        let properties = object
            .get("properties")
            .and_then(Value::as_object)
            .ok_or_else(|| BlogError::upstream("Notion page is missing properties"))?;
        if object.get("parent").and_then(Value::as_object).is_none() {
            return Err(BlogError::upstream("Notion page is missing parent"));
        }
        let parent = object
            .get("parent")
            .and_then(Value::as_object)
            .expect("checked above");
        let parent_data_source = parent
            .get("data_source_id")
            .or_else(|| {
                (parent.get("type").and_then(Value::as_str) == Some("data_source_id"))
                    .then(|| parent.get("id"))
                    .flatten()
            })
            .and_then(Value::as_str);
        if let Some(parent_data_source) = parent_data_source
            && normalize_notion_id(parent_data_source)
                != normalize_notion_id(&self.config.notion_data_source_id)
        {
            return Err(BlogError::upstream(
                "Notion returned a page outside the configured data source",
            ));
        }

        let title = read_text_property(properties, &["title", "name"]);
        let slug = read_text_property(properties, &["slug"]);
        let summary = read_text_property(properties, &["summary", "description"]);
        let lang = read_lang_property(properties);
        let post_type = read_select_property(properties, &["type"])
            .map(|value| vec![value])
            .unwrap_or_default();
        let status = read_select_property(properties, &["status"])
            .map(|value| vec![value])
            .unwrap_or_default();
        let tags = read_multi_select_property(properties, &["tags", "tag"]);
        let formats = normalize_formats(read_multi_select_property(
            properties,
            &["格式", "format", "formats"],
        ));
        let date = match read_date_property(properties, &["date"]) {
            Some(value) => parse_notion_date_millis(&value, &self.config.timezone)?,
            None => parse_notion_date_millis(&created_time, &self.config.timezone)?,
        };
        let post = PostData {
            id: id.clone(),
            title,
            slug,
            summary,
            lang,
            tags,
            post_type,
            status,
            full_width: formats.iter().any(|value| value == "wide"),
            formats,
            date,
        };
        let archived = object
            .get("archived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let in_trash = object
            .get("in_trash")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let published = !archived && !in_trash && is_published(&post, now_millis());
        let (cover_url, cover_type) = cover_from_page(page);
        Ok(SyncCandidate {
            post,
            published,
            source_order,
            document: None,
            document_fetched_at: None,
            last_edited_time,
            cover_url,
            cover_type,
        })
    }

    /// After a complete source enumeration, persist only negative facts that
    /// cannot depend on an unfinished document fetch. This closes the window
    /// where a page already known to be gone or hidden would remain public
    /// because another page's body happened to fail to load.
    async fn commit_confirmed_negative_changes(
        &self,
        candidates: &[SyncCandidate],
    ) -> BlogResult<()> {
        let current_publication: HashMap<String, bool> = candidates
            .iter()
            .map(|candidate| (candidate.post.id.clone(), candidate.published))
            .collect();
        let now = now_millis();
        let mut tx =
            self.pool.begin().await.map_err(|_| {
                BlogError::internal("begin negative blog snapshot transaction failed")
            })?;
        let meta = snapshot_meta_tx(&mut tx).await?;
        // A failed first sync must not make an empty database serve as a
        // ready snapshot merely because there was nothing to remove.
        if !meta.ready {
            tx.rollback()
                .await
                .map_err(|_| BlogError::internal("rollback unready blog snapshot failed"))?;
            return Ok(());
        }
        let old_posts = load_all_posts_tx(&mut tx).await?;
        let mut removals = Vec::new();
        let mut hide_ids = Vec::new();
        let mut changes = Vec::new();
        for (page_id, old) in &old_posts {
            match current_publication.get(page_id) {
                None => {
                    removals.push(page_id.clone());
                    if old.published {
                        changes.push(BlogChange {
                            page_id: page_id.clone(),
                            old_slug: Some(old.post.slug.clone()),
                            new_slug: None,
                            kind: "visibility".to_string(),
                        });
                    }
                }
                Some(false) if old.published => {
                    hide_ids.push(page_id.clone());
                    changes.push(BlogChange {
                        page_id: page_id.clone(),
                        old_slug: Some(old.post.slug.clone()),
                        new_slug: None,
                        kind: "visibility".to_string(),
                    });
                }
                _ => {}
            }
        }
        if changes.is_empty() && removals.is_empty() && hide_ids.is_empty() {
            tx.commit()
                .await
                .map_err(|_| BlogError::internal("complete negative blog snapshot failed"))?;
            return Ok(());
        }

        for page_id in &removals {
            sqlx::query("DELETE FROM blog_posts WHERE page_id = $1")
                .bind(page_id)
                .execute(&mut *tx)
                .await
                .map_err(|_| BlogError::internal("remove confirmed stale blog snapshot failed"))?;
        }
        for page_id in &hide_ids {
            sqlx::query("UPDATE blog_posts SET published = 0, updated_at = $2 WHERE page_id = $1")
                .bind(page_id)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|_| BlogError::internal("hide confirmed blog snapshot failed"))?;
        }

        if !changes.is_empty() {
            let revision = meta.revision + 1;
            // Keep synced_at and next_poll_at intact: the full body snapshot
            // is still incomplete and the durable job will retry it.
            sqlx::query("UPDATE blog_meta SET revision = $1 WHERE singleton = 1")
                .bind(revision)
                .execute(&mut *tx)
                .await
                .map_err(|_| {
                    BlogError::internal("update negative blog snapshot metadata failed")
                })?;
            insert_callback_outbox_tx(&mut tx, revision, &changes, now).await?;
        }
        tx.commit()
            .await
            .map_err(|_| BlogError::internal("commit negative blog snapshot failed"))?;
        Ok(())
    }

    async fn commit_snapshot(
        &self,
        candidates: Vec<SyncCandidate>,
        explicit_removals: &[String],
        remove_missing: bool,
    ) -> BlogResult<()> {
        let now = now_millis();
        let mut new_by_id = HashMap::new();
        for candidate in candidates {
            new_by_id.insert(candidate.post.id.clone(), candidate);
        }

        // Read the previous rows and update the new revision in one SQLite
        // transaction so a writer cannot make change detection race another
        // worker after upstream IO has completed.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|_| BlogError::internal("begin blog snapshot transaction failed"))?;
        let old_posts = load_all_posts_tx(&mut tx).await?;
        let meta = snapshot_meta_tx(&mut tx).await?;

        let mut changes = Vec::new();
        for (page_id, candidate) in &new_by_id {
            match old_posts.get(page_id) {
                None if candidate.published => changes.push(BlogChange {
                    page_id: page_id.clone(),
                    old_slug: None,
                    new_slug: Some(candidate.post.slug.clone()),
                    kind: "visibility".to_string(),
                }),
                Some(old) => {
                    if old.published != candidate.published {
                        changes.push(BlogChange {
                            page_id: page_id.clone(),
                            old_slug: old.published.then(|| old.post.slug.clone()),
                            new_slug: candidate.published.then(|| candidate.post.slug.clone()),
                            kind: "visibility".to_string(),
                        });
                    } else if candidate.published
                        && (old.properties_json != candidate.properties_json()
                            || old.source_order != candidate.source_order)
                    {
                        changes.push(BlogChange {
                            page_id: page_id.clone(),
                            old_slug: Some(old.post.slug.clone()),
                            new_slug: Some(candidate.post.slug.clone()),
                            // Somnium treats a properties change as a broader
                            // invalidation than a document-only change.
                            kind: "properties".to_string(),
                        });
                    } else if candidate.published && old.document_json != candidate.document_json()
                    {
                        changes.push(BlogChange {
                            page_id: page_id.clone(),
                            old_slug: Some(old.post.slug.clone()),
                            new_slug: Some(candidate.post.slug.clone()),
                            kind: "content".to_string(),
                        });
                    }
                }
                None => {}
            }
        }
        for (page_id, old) in &old_posts {
            let removed = explicit_removals
                .iter()
                .any(|candidate| candidate == page_id)
                || (remove_missing && !new_by_id.contains_key(page_id));
            if removed && old.published {
                changes.push(BlogChange {
                    page_id: page_id.clone(),
                    old_slug: Some(old.post.slug.clone()),
                    new_slug: None,
                    kind: "visibility".to_string(),
                });
            }
        }

        let changed = !changes.is_empty();
        let revision = if changed {
            meta.revision + 1
        } else {
            meta.revision
        };
        let next_poll_at = if remove_missing {
            next_poll_at(&new_by_id, now, self.config.sync_interval_seconds)
        } else {
            next_poll_at_from_partial(
                &old_posts,
                &new_by_id,
                explicit_removals,
                now,
                self.config.sync_interval_seconds,
            )
        };
        let synced_at = iso_now();

        for candidate in new_by_id.values() {
            sqlx::query(
                r#"
INSERT INTO blog_posts (
    page_id, title, slug, summary, lang, tags_json, type_json, status_json, formats_json,
    full_width, date_millis, published, source_order, document_json, document_fetched_at,
    last_edited_time, cover_url, cover_type, properties_json, updated_at
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20)
ON CONFLICT(page_id) DO UPDATE SET
    title = excluded.title,
    slug = excluded.slug,
    summary = excluded.summary,
    lang = excluded.lang,
    tags_json = excluded.tags_json,
    type_json = excluded.type_json,
    status_json = excluded.status_json,
    formats_json = excluded.formats_json,
    full_width = excluded.full_width,
    date_millis = excluded.date_millis,
    published = excluded.published,
    source_order = excluded.source_order,
    document_json = excluded.document_json,
    document_fetched_at = excluded.document_fetched_at,
    last_edited_time = excluded.last_edited_time,
    cover_url = excluded.cover_url,
    cover_type = excluded.cover_type,
    properties_json = excluded.properties_json,
    updated_at = excluded.updated_at
                "#,
            )
            .bind(&candidate.post.id)
            .bind(&candidate.post.title)
            .bind(&candidate.post.slug)
            .bind(&candidate.post.summary)
            .bind(&candidate.post.lang)
            .bind(json_string(&candidate.post.tags))
            .bind(json_string(&candidate.post.post_type))
            .bind(json_string(&candidate.post.status))
            .bind(json_string(&candidate.post.formats))
            .bind(if candidate.post.full_width {
                1_i64
            } else {
                0_i64
            })
            .bind(candidate.post.date)
            .bind(if candidate.published { 1_i64 } else { 0_i64 })
            .bind(candidate.source_order)
            .bind(candidate.document_json())
            .bind(candidate.document_fetched_at)
            .bind(&candidate.last_edited_time)
            .bind(&candidate.cover_url)
            .bind(&candidate.cover_type)
            .bind(candidate.properties_json())
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|_| BlogError::internal("write blog snapshot failed"))?;
        }
        for page_id in old_posts.keys() {
            let removed = explicit_removals
                .iter()
                .any(|candidate| candidate == page_id)
                || (remove_missing && !new_by_id.contains_key(page_id));
            if removed {
                sqlx::query("DELETE FROM blog_posts WHERE page_id = $1")
                    .bind(page_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|_| BlogError::internal("remove stale blog snapshot failed"))?;
            }
        }
        sqlx::query(
            "UPDATE blog_meta SET revision = $1, synced_at = $2, ready = 1, next_poll_at = $3 WHERE singleton = 1",
        )
        .bind(revision)
        .bind(&synced_at)
        .bind(next_poll_at)
        .execute(&mut *tx)
        .await
        .map_err(|_| BlogError::internal("update blog snapshot metadata failed"))?;

        if changed {
            insert_callback_outbox_tx(&mut tx, revision, &changes, now).await?;
        }
        tx.commit()
            .await
            .map_err(|_| BlogError::internal("commit blog snapshot failed"))?;
        Ok(())
    }

    async fn deliver_one_outbox(&self) -> BlogResult<bool> {
        let now = now_millis();
        let row = sqlx::query(
            "SELECT id, revision, scope, changes_json, attempts FROM blog_outbox WHERE status IN ('pending', 'retry') AND next_attempt_at <= $1 ORDER BY created_at ASC LIMIT 1",
        )
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| BlogError::internal("read blog outbox failed"))?;
        let Some(row) = row else {
            return Ok(false);
        };
        let id: String = row
            .try_get("id")
            .map_err(|_| BlogError::internal("decode outbox record failed"))?;
        let revision: String = row
            .try_get("revision")
            .map_err(|_| BlogError::internal("decode outbox record failed"))?;
        let scope: String = row
            .try_get("scope")
            .map_err(|_| BlogError::internal("decode outbox record failed"))?;
        let changes_json: String = row
            .try_get("changes_json")
            .map_err(|_| BlogError::internal("decode outbox record failed"))?;
        let attempts: i64 = row
            .try_get("attempts")
            .map_err(|_| BlogError::internal("decode outbox record failed"))?;
        let claimed = sqlx::query(
            "UPDATE blog_outbox SET status = 'sending', attempts = attempts + 1, updated_at = $2 WHERE id = $1 AND status IN ('pending', 'retry')",
        )
        .bind(&id)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|_| BlogError::internal("claim cache invalidation notification failed"))?
        .rows_affected();
        if claimed == 0 {
            return Ok(true);
        }

        let changes: Vec<BlogChange> = serde_json::from_str(&changes_json)
            .map_err(|_| BlogError::internal("decode cache invalidation notification failed"))?;
        // No SQLite transaction is held while the external callback is in flight.
        let delivery = self.send_callback(&id, &revision, &scope, &changes).await;
        match delivery {
            Ok(()) => {
                sqlx::query("UPDATE blog_outbox SET status = 'sent', sent_at = $2, updated_at = $2, last_error = NULL WHERE id = $1")
                    .bind(&id)
                    .bind(now_millis())
                    .execute(&self.pool)
                    .await
                    .map_err(|_| BlogError::internal("complete cache invalidation notification failed"))?;
            }
            Err(error) => {
                let retry_at = now_millis().saturating_add(
                    error
                        .retry_after_ms
                        .unwrap_or_else(|| retry_delay_ms(attempts + 1)),
                );
                sqlx::query("UPDATE blog_outbox SET status = 'retry', next_attempt_at = $2, updated_at = $3, last_error = $4 WHERE id = $1")
                    .bind(&id)
                    .bind(retry_at)
                    .bind(now_millis())
                    .bind(error.message)
                    .execute(&self.pool)
                    .await
                    .map_err(|_| BlogError::internal("reschedule cache invalidation notification failed"))?;
            }
        }
        Ok(true)
    }

    async fn send_callback(
        &self,
        notification_id: &str,
        revision: &str,
        scope: &str,
        changes: &[BlogChange],
    ) -> BlogResult<()> {
        let response = self
            .client
            .post(&self.config.revalidate_url)
            .header(
                "Authorization",
                format!("Bearer {}", self.config.revalidate_token),
            )
            .json(&json!({
                "notificationId": notification_id,
                "revision": revision,
                "scope": scope,
                "changes": changes,
            }))
            .send()
            .await
            .map_err(|_| BlogError::callback("cache invalidation callback failed"))?;
        if !response.status().is_success() {
            return Err(BlogError::callback(
                "cache invalidation callback was rejected",
            ));
        }
        let value = response.json::<Value>().await.map_err(|_| {
            BlogError::callback("cache invalidation callback returned invalid JSON")
        })?;
        if value.get("ok").and_then(Value::as_bool) != Some(true)
            || value.get("notificationId").and_then(Value::as_str) != Some(notification_id)
            || value.get("revision").and_then(Value::as_str) != Some(revision)
        {
            return Err(BlogError::callback(
                "cache invalidation callback did not acknowledge notification",
            ));
        }
        Ok(())
    }

    async fn snapshot_meta(&self) -> BlogResult<SnapshotMeta> {
        let row = sqlx::query(
            "SELECT revision, synced_at, ready, next_poll_at FROM blog_meta WHERE singleton = 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| BlogError::internal("read blog snapshot metadata failed"))?
        .ok_or_else(|| BlogError::internal("blog snapshot metadata is missing"))?;
        Ok(SnapshotMeta {
            revision: row
                .try_get("revision")
                .map_err(|_| BlogError::internal("decode blog snapshot metadata failed"))?,
            synced_at: row
                .try_get("synced_at")
                .map_err(|_| BlogError::internal("decode blog snapshot metadata failed"))?,
            ready: row
                .try_get::<i64, _>("ready")
                .map_err(|_| BlogError::internal("decode blog snapshot metadata failed"))?
                != 0,
            next_poll_at: row
                .try_get("next_poll_at")
                .map_err(|_| BlogError::internal("decode blog snapshot metadata failed"))?,
        })
    }

    async fn require_snapshot_meta(&self) -> BlogResult<SnapshotMeta> {
        let meta = self.snapshot_meta().await?;
        if !meta.ready {
            return Err(BlogError::unavailable("blog snapshot is not ready"));
        }
        Ok(meta)
    }

    async fn load_all_posts(&self) -> BlogResult<HashMap<String, StoredPost>> {
        let rows = sqlx::query(POST_SELECT_SQL)
            .fetch_all(&self.pool)
            .await
            .map_err(|_| BlogError::internal("read blog posts failed"))?;
        let mut posts = HashMap::new();
        for row in rows {
            let post = stored_post_from_row(&row)?;
            posts.insert(post.post.id.clone(), post);
        }
        Ok(posts)
    }

    async fn visible_posts(
        &self,
        kind: PostKind,
        tag: Option<&str>,
        lang: PostLangFilter,
    ) -> BlogResult<(SnapshotMeta, Vec<StoredPost>)> {
        // Hold one read transaction across metadata and rows. The cursor's
        // revision then always represents exactly the list it was issued for.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|_| BlogError::internal("begin blog read transaction failed"))?;
        let meta = snapshot_meta_tx(&mut tx).await?;
        if !meta.ready {
            return Err(BlogError::unavailable("blog snapshot is not ready"));
        }
        let mut posts: Vec<_> = load_all_posts_tx(&mut tx)
            .await?
            .into_values()
            .filter(|post| post.published && post.post.date <= now_millis())
            .filter(|post| kind.includes(&post.post.post_type))
            .filter(|post| lang.includes(&post.post.lang))
            .filter(|post| {
                tag.map(|tag| {
                    post.post
                        .tags
                        .iter()
                        .any(|item| item.eq_ignore_ascii_case(tag.trim()))
                })
                .unwrap_or(true)
            })
            .collect();
        if self.config.sort_by_date {
            posts.sort_by(|left, right| {
                right
                    .post
                    .date
                    .cmp(&left.post.date)
                    .then_with(|| left.post.id.cmp(&right.post.id))
            });
        } else {
            posts.sort_by(|left, right| {
                left.source_order
                    .cmp(&right.source_order)
                    .then_with(|| left.post.id.cmp(&right.post.id))
            });
        }
        tx.commit()
            .await
            .map_err(|_| BlogError::internal("complete blog read transaction failed"))?;
        Ok((meta, posts))
    }

    async fn post_by_slug(
        &self,
        slug: &str,
        lang: PostLangFilter,
    ) -> BlogResult<(SnapshotMeta, StoredPost)> {
        let (meta, posts) = self.visible_posts(PostKind::All, None, lang).await?;
        let matching: Vec<StoredPost> = posts
            .into_iter()
            .filter(|post| post.post.slug == slug)
            .collect();
        let post = if lang == PostLangFilter::All {
            matching
                .iter()
                .find(|post| normalize_post_lang(Some(&post.post.lang)) == "zh")
                .cloned()
                .or_else(|| matching.into_iter().next())
        } else {
            matching.into_iter().next()
        }
        .ok_or_else(|| BlogError::not_found("post_not_found", "post not found"))?;
        Ok((meta, post))
    }

    async fn post_by_id(&self, page_id: &str) -> BlogResult<(SnapshotMeta, StoredPost)> {
        let (meta, posts) = self
            .visible_posts(PostKind::All, None, PostLangFilter::All)
            .await?;
        let post = posts
            .into_iter()
            .find(|post| post.post.id == page_id)
            .ok_or_else(|| BlogError::not_found("post_not_found", "post not found"))?;
        Ok((meta, post))
    }

    async fn job_status(&self, id: &str) -> BlogResult<Value> {
        let row = sqlx::query(
            "SELECT id, kind, page_id, status, attempts, next_attempt_at, last_error, created_at, updated_at, completed_at FROM blog_sync_jobs WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| BlogError::internal("read blog sync job failed"))?
        .ok_or_else(|| BlogError::not_found("sync_job_not_found", "sync job not found"))?;
        Ok(json!({
            "id": row.try_get::<String, _>("id").map_err(|_| BlogError::internal("decode sync job failed"))?,
            "kind": row.try_get::<String, _>("kind").map_err(|_| BlogError::internal("decode sync job failed"))?,
            "pageId": row.try_get::<Option<String>, _>("page_id").map_err(|_| BlogError::internal("decode sync job failed"))?,
            "status": row.try_get::<String, _>("status").map_err(|_| BlogError::internal("decode sync job failed"))?,
            "attempts": row.try_get::<i64, _>("attempts").map_err(|_| BlogError::internal("decode sync job failed"))?,
            "nextAttemptAt": row.try_get::<i64, _>("next_attempt_at").map_err(|_| BlogError::internal("decode sync job failed"))?,
            "lastError": row.try_get::<Option<String>, _>("last_error").map_err(|_| BlogError::internal("decode sync job failed"))?,
            "createdAt": row.try_get::<i64, _>("created_at").map_err(|_| BlogError::internal("decode sync job failed"))?,
            "updatedAt": row.try_get::<i64, _>("updated_at").map_err(|_| BlogError::internal("decode sync job failed"))?,
            "completedAt": row.try_get::<Option<i64>, _>("completed_at").map_err(|_| BlogError::internal("decode sync job failed"))?,
        }))
    }

    async fn accept_webhook(
        &self,
        headers: &HeaderMap,
        body: &[u8],
    ) -> BlogResult<WebhookAccepted> {
        let token = match self.active_webhook_token().await? {
            Some(token) => token,
            None => return self.capture_pending_verification(body).await,
        };
        let signature = headers
            .get("x-notion-signature")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !verify_notion_signature(body, &token, signature) {
            return Err(BlogError::unauthorized(
                "webhook_signature_invalid",
                "Notion webhook signature is invalid",
            ));
        }
        let payload: Value = serde_json::from_slice(body).map_err(|_| {
            BlogError::bad_request("invalid_webhook_payload", "webhook body must be JSON")
        })?;
        if !payload.is_object() {
            return Err(BlogError::bad_request(
                "invalid_webhook_payload",
                "webhook body must be an object",
            ));
        }
        let event_id = payload
            .get("id")
            .or_else(|| payload.get("event_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| sha256_hex(body));
        let subscription_id = headers
            .get("x-notion-subscription-id")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                payload
                    .get("subscription_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| self.config.notion_data_source_id.clone());
        let verification = is_verification_request(&payload);
        let should_queue = !verification
            && webhook_requires_reconciliation(&payload, &self.config.notion_data_source_id);
        let page_target = should_queue
            .then(|| webhook_page_target(&payload, &self.config.notion_data_source_id))
            .flatten();
        let job_kind = if page_target.is_some() {
            "page"
        } else {
            "full"
        };
        let inbox_id = new_id("inbox");
        let now = now_millis();
        let payload_json = serde_json::to_string(&payload)
            .map_err(|_| BlogError::internal("serialize webhook payload failed"))?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|_| BlogError::internal("persist webhook failed"))?;
        let inserted = sqlx::query(
            "INSERT INTO blog_webhook_inbox (id, subscription_id, event_id, payload_json, status, received_at) VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT(subscription_id, event_id) DO NOTHING",
        )
        .bind(&inbox_id)
        .bind(&subscription_id)
        .bind(&event_id)
        .bind(payload_json)
        .bind(if should_queue { "queued" } else { "ignored" })
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|_| BlogError::internal("persist webhook failed"))?
        .rows_affected();
        if inserted == 0 {
            tx.commit()
                .await
                .map_err(|_| BlogError::internal("persist webhook failed"))?;
            return Ok(WebhookAccepted {
                duplicate: true,
                verification,
                job_id: None,
            });
        }
        let job_id = if should_queue {
            let queued: Option<String> = if let Some(page_id) = page_target.as_deref() {
                sqlx::query_scalar(
                    "SELECT id FROM blog_sync_jobs WHERE kind = 'page' AND page_id = $1 AND status IN ('queued', 'retry') ORDER BY created_at ASC LIMIT 1",
                )
                .bind(page_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| BlogError::internal("read webhook sync queue failed"))?
            } else {
                sqlx::query_scalar(
                    "SELECT id FROM blog_sync_jobs WHERE kind = 'full' AND status IN ('queued', 'retry') ORDER BY created_at ASC LIMIT 1",
                )
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| BlogError::internal("read webhook sync queue failed"))?
            };
            let job_id = match queued {
                Some(id) => id,
                None => {
                    let id = new_id("job");
                    sqlx::query(
                        "INSERT INTO blog_sync_jobs (id, kind, page_id, inbox_id, status, attempts, next_attempt_at, created_at, updated_at) VALUES ($1, $2, $3, $4, 'queued', 0, $5, $5, $5)",
                    )
                    .bind(&id)
                    .bind(job_kind)
                    .bind(page_target.as_deref())
                    .bind(&inbox_id)
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .map_err(|_| BlogError::internal("create webhook sync job failed"))?;
                    id
                }
            };
            sqlx::query("UPDATE blog_webhook_inbox SET job_id = $2 WHERE id = $1")
                .bind(&inbox_id)
                .bind(&job_id)
                .execute(&mut *tx)
                .await
                .map_err(|_| BlogError::internal("link webhook sync job failed"))?;
            Some(job_id)
        } else {
            None
        };
        tx.commit()
            .await
            .map_err(|_| BlogError::internal("persist webhook failed"))?;
        Ok(WebhookAccepted {
            duplicate: false,
            verification,
            job_id,
        })
    }

    async fn active_webhook_token(&self) -> BlogResult<Option<String>> {
        if let Some(token) = self.config.webhook_verification_token.as_ref() {
            return Ok(Some(token.clone()));
        }
        let token: Option<Option<String>> = sqlx::query_scalar(
            "SELECT active_token FROM blog_webhook_enrollment WHERE singleton = 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| BlogError::internal("read webhook enrollment failed"))?;
        Ok(token
            .flatten()
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty()))
    }

    async fn capture_pending_verification(&self, body: &[u8]) -> BlogResult<WebhookAccepted> {
        let payload: Value = serde_json::from_slice(body).map_err(|_| {
            BlogError::bad_request("invalid_webhook_payload", "webhook body must be JSON")
        })?;
        if !is_verification_request(&payload) {
            return Err(BlogError::unavailable(
                "Notion webhook verification is not configured",
            ));
        }
        let token = payload
            .get("verification_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                BlogError::bad_request("invalid_webhook_payload", "verification token is required")
            })?;
        let row = sqlx::query(
            "SELECT state, expires_at, pending_token, active_token FROM blog_webhook_enrollment WHERE singleton = 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| BlogError::internal("read webhook enrollment failed"))?
        .ok_or_else(|| BlogError::internal("webhook enrollment is missing"))?;
        let state: String = row
            .try_get("state")
            .map_err(|_| BlogError::internal("decode webhook enrollment failed"))?;
        let expires_at: Option<i64> = row
            .try_get("expires_at")
            .map_err(|_| BlogError::internal("decode webhook enrollment failed"))?;
        let pending: Option<String> = row
            .try_get("pending_token")
            .map_err(|_| BlogError::internal("decode webhook enrollment failed"))?;
        let active: Option<String> = row
            .try_get("active_token")
            .map_err(|_| BlogError::internal("decode webhook enrollment failed"))?;
        if active.is_some()
            || state == "closed"
            || expires_at.is_none_or(|expires| expires < now_millis())
        {
            return Err(BlogError::unavailable(
                "Notion webhook enrollment is not open",
            ));
        }
        if state == "pending" && pending.as_deref() != Some(token) {
            return Err(BlogError::new(
                StatusCode::CONFLICT,
                "webhook_enrollment_pending",
                "a different pending verification token already exists",
            ));
        }
        if state == "open" {
            let updated = sqlx::query(
                "UPDATE blog_webhook_enrollment SET state = 'pending', pending_token = $1, updated_at = $2 WHERE singleton = 1 AND state = 'open' AND active_token IS NULL AND expires_at >= $2",
            )
            .bind(token)
            .bind(now_millis())
            .execute(&self.pool)
            .await
            .map_err(|_| BlogError::internal("persist pending webhook token failed"))?
            .rows_affected();
            if updated != 1 {
                return Err(BlogError::new(
                    StatusCode::CONFLICT,
                    "webhook_enrollment_changed",
                    "webhook enrollment changed before verification could be recorded",
                ));
            }
        }
        Ok(WebhookAccepted {
            duplicate: state == "pending",
            verification: true,
            job_id: None,
        })
    }

    async fn webhook_enrollment_status(&self) -> BlogResult<Value> {
        let row = sqlx::query(
            "SELECT state, expires_at, pending_token, active_token, updated_at FROM blog_webhook_enrollment WHERE singleton = 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| BlogError::internal("read webhook enrollment failed"))?
        .ok_or_else(|| BlogError::internal("webhook enrollment is missing"))?;
        let state: String = row
            .try_get("state")
            .map_err(|_| BlogError::internal("decode webhook enrollment failed"))?;
        let active: Option<String> = row
            .try_get("active_token")
            .map_err(|_| BlogError::internal("decode webhook enrollment failed"))?;
        Ok(json!({
            "state": if self.config.webhook_verification_token.is_some() { "environment" } else { state.as_str() },
            "expiresAt": row.try_get::<Option<i64>, _>("expires_at").map_err(|_| BlogError::internal("decode webhook enrollment failed"))?,
            "pendingToken": if self.config.webhook_verification_token.is_none() { row.try_get::<Option<String>, _>("pending_token").map_err(|_| BlogError::internal("decode webhook enrollment failed"))? } else { None },
            "active": self.config.webhook_verification_token.is_some() || active.is_some(),
            "updatedAt": row.try_get::<i64, _>("updated_at").map_err(|_| BlogError::internal("decode webhook enrollment failed"))?,
        }))
    }

    async fn update_webhook_enrollment(&self, input: &WebhookEnrollmentInput) -> BlogResult<Value> {
        if self.config.webhook_verification_token.is_some() {
            return Err(BlogError::new(
                StatusCode::CONFLICT,
                "webhook_enrollment_locked",
                "NOTION_WEBHOOK_VERIFICATION_TOKEN is configured",
            ));
        }
        match input.mode.as_str() {
            "begin" => {
                let expires_at = now_millis().saturating_add(15 * 60 * 1_000);
                let updated = sqlx::query(
                    "UPDATE blog_webhook_enrollment SET state = 'open', expires_at = $1, pending_token = NULL, updated_at = $2 WHERE singleton = 1 AND active_token IS NULL",
                )
                .bind(expires_at)
                .bind(now_millis())
                .execute(&self.pool)
                .await
                .map_err(|_| BlogError::internal("open webhook enrollment failed"))?
                .rows_affected();
                if updated != 1 {
                    return Err(BlogError::new(
                        StatusCode::CONFLICT,
                        "webhook_enrollment_locked",
                        "an active webhook token already exists",
                    ));
                }
                Ok(json!({"state": "open", "expiresAt": expires_at}))
            }
            "confirm" => {
                let token = input
                    .token
                    .as_deref()
                    .map(str::trim)
                    .filter(|token| !token.is_empty())
                    .ok_or_else(|| {
                        BlogError::bad_request(
                            "token_required",
                            "token is required to confirm enrollment",
                        )
                    })?;
                let row = sqlx::query(
                    "SELECT state, expires_at, pending_token FROM blog_webhook_enrollment WHERE singleton = 1",
                )
                .fetch_optional(&self.pool)
                .await
                .map_err(|_| BlogError::internal("read webhook enrollment failed"))?
                .ok_or_else(|| BlogError::internal("webhook enrollment is missing"))?;
                let state: String = row
                    .try_get("state")
                    .map_err(|_| BlogError::internal("decode webhook enrollment failed"))?;
                let expires_at: Option<i64> = row
                    .try_get("expires_at")
                    .map_err(|_| BlogError::internal("decode webhook enrollment failed"))?;
                let pending: Option<String> = row
                    .try_get("pending_token")
                    .map_err(|_| BlogError::internal("decode webhook enrollment failed"))?;
                if state != "pending" || expires_at.is_none_or(|expires| expires < now_millis()) {
                    return Err(BlogError::new(
                        StatusCode::CONFLICT,
                        "webhook_enrollment_not_ready",
                        "no pending webhook token is ready to confirm",
                    ));
                }
                if pending
                    .as_deref()
                    .is_none_or(|pending| !constant_time_eq(pending.as_bytes(), token.as_bytes()))
                {
                    return Err(BlogError::forbidden(
                        "webhook_enrollment_token_mismatch",
                        "pending webhook token does not match",
                    ));
                }
                let updated = sqlx::query(
                    "UPDATE blog_webhook_enrollment SET state = 'closed', active_token = $1, pending_token = NULL, expires_at = NULL, updated_at = $2 WHERE singleton = 1 AND state = 'pending' AND active_token IS NULL AND pending_token = $1 AND expires_at >= $2",
                )
                .bind(token)
                .bind(now_millis())
                .execute(&self.pool)
                .await
                .map_err(|_| BlogError::internal("confirm webhook enrollment failed"))?
                .rows_affected();
                if updated != 1 {
                    return Err(BlogError::new(
                        StatusCode::CONFLICT,
                        "webhook_enrollment_changed",
                        "webhook enrollment changed before confirmation",
                    ));
                }
                Ok(json!({"state": "active", "active": true}))
            }
            _ => Err(BlogError::bad_request(
                "invalid_enrollment_mode",
                "mode must be begin or confirm",
            )),
        }
    }
}

async fn insert_callback_outbox_tx(
    tx: &mut Transaction<'_, Postgres>,
    revision: i64,
    changes: &[BlogChange],
    now: i64,
) -> BlogResult<()> {
    let notification_id = new_id("outbox");
    let (scope, payload_changes): (&str, Vec<BlogChange>) = if changes.len() > 200
        || changes
            .iter()
            .any(|change| !callback_change_is_safe(change))
    {
        // Somnium bounds a pages notification to 200 entries and validates
        // per-page slugs as safe route segments. Preserve the public snapshot
        // even for legacy slugs it rejects with a broad site notification.
        ("site", Vec::new())
    } else {
        ("pages", changes.to_vec())
    };
    let changes_json = serde_json::to_string(&payload_changes)
        .map_err(|_| BlogError::internal("serialize blog change notification failed"))?;
    sqlx::query(
        "INSERT INTO blog_outbox (id, revision, scope, changes_json, status, attempts, next_attempt_at, created_at, updated_at) VALUES ($1, $2, $3, $4, 'pending', 0, $5, $5, $5)",
    )
    .bind(notification_id)
    .bind(revision.to_string())
    .bind(scope)
    .bind(changes_json)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(|_| BlogError::internal("create cache invalidation notification failed"))?;
    Ok(())
}

#[derive(Clone, Debug)]
struct SnapshotMeta {
    revision: i64,
    synced_at: Option<String>,
    ready: bool,
    next_poll_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BlogChange {
    page_id: String,
    old_slug: Option<String>,
    new_slug: Option<String>,
    kind: String,
}

#[derive(Clone, Debug)]
struct SyncCandidate {
    post: PostData,
    published: bool,
    source_order: i64,
    document: Option<Value>,
    document_fetched_at: Option<i64>,
    last_edited_time: String,
    cover_url: Option<String>,
    cover_type: Option<String>,
}

impl SyncCandidate {
    fn document_json(&self) -> Option<String> {
        self.document.as_ref().map(Value::to_string)
    }

    fn properties_json(&self) -> String {
        json!({
            "post": self.post,
            "coverUrl": self.cover_url,
            "coverType": self.cover_type,
        })
        .to_string()
    }
}

#[derive(Clone, Debug)]
struct StoredPost {
    post: PostData,
    published: bool,
    source_order: i64,
    document_json: Option<String>,
    document_fetched_at: Option<i64>,
    last_edited_time: String,
    cover_url: Option<String>,
    cover_type: Option<String>,
    properties_json: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PostData {
    pub id: String,
    pub title: String,
    pub slug: String,
    pub summary: String,
    pub lang: String,
    pub tags: Vec<String>,
    #[serde(rename = "type")]
    pub post_type: Vec<String>,
    pub status: Vec<String>,
    pub formats: Vec<String>,
    pub full_width: bool,
    pub date: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostLangFilter {
    Zh,
    En,
    All,
}

impl PostLangFilter {
    fn parse(value: Option<&String>, default: Self) -> BlogResult<Self> {
        let raw = match value.map(|item| item.trim()).filter(|item| !item.is_empty()) {
            Some(raw) => raw.to_ascii_lowercase(),
            None => return Ok(default),
        };
        match raw.as_str() {
            "all" => Ok(Self::All),
            "zh" | "zh-cn" | "zh_cn" | "zh-hans" | "zh-hant" | "chinese" | "中文" => {
                Ok(Self::Zh)
            }
            "en" | "en-us" | "en_us" | "en-gb" | "en_gb" | "english" => Ok(Self::En),
            _ => Err(BlogError::bad_request(
                "invalid_lang",
                "lang must be zh, en, or all",
            )),
        }
    }

    fn includes(self, post_lang: &str) -> bool {
        let normalized = normalize_post_lang(Some(post_lang));
        match self {
            Self::Zh => normalized == "zh",
            Self::En => normalized == "en",
            Self::All => true,
        }
    }

    fn as_cursor_opt(self) -> Option<String> {
        match self {
            Self::Zh => Some("zh".to_string()),
            Self::En => Some("en".to_string()),
            Self::All => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostKind {
    Post,
    Page,
    All,
}

impl PostKind {
    fn parse(value: Option<&String>, default: Self) -> BlogResult<Self> {
        match value.map(String::as_str).unwrap_or(match default {
            Self::Post => "post",
            Self::Page => "page",
            Self::All => "all",
        }) {
            "post" => Ok(Self::Post),
            "page" => Ok(Self::Page),
            "all" => Ok(Self::All),
            _ => Err(BlogError::bad_request(
                "invalid_kind",
                "kind must be post, page, or all",
            )),
        }
    }

    fn includes(self, post_type: &[String]) -> bool {
        let value = post_type.first().map(String::as_str).unwrap_or_default();
        match self {
            Self::Post => value == "Post",
            Self::Page => value == "Page",
            Self::All => matches!(value, "Post" | "Page"),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorPayload {
    revision: String,
    kind: String,
    tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lang: Option<String>,
    offset: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdminSyncInput {
    mode: String,
    page_id: Option<String>,
}

#[derive(Deserialize)]
struct WebhookEnrollmentInput {
    mode: String,
    token: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WebhookAccepted {
    duplicate: bool,
    verification: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct BlogError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retry_after_ms: Option<i64>,
}

type BlogResult<T> = std::result::Result<T, BlogError>;

impl BlogError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after_ms: None,
        }
    }

    fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn unauthorized(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, code, message)
    }

    fn forbidden(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "snapshot_unavailable",
            message,
        )
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
    }

    fn upstream(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "notion_upstream", message)
    }

    fn upstream_with_retry(message: impl Into<String>, retry_after_ms: Option<i64>) -> Self {
        let mut error = Self::upstream(message);
        error.retry_after_ms = retry_after_ms;
        error
    }

    fn callback(message: impl Into<String>) -> Self {
        let mut error = Self::new(StatusCode::BAD_GATEWAY, "callback_failed", message);
        error.retry_after_ms = Some(1_000);
        error
    }
}

impl std::fmt::Display for BlogError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for BlogError {}

fn error_response(error: BlogError) -> Response {
    (
        error.status,
        Json(json!({"error": {"code": error.code, "message": error.message}})),
    )
        .into_response()
}

fn blog_service(state: &BlogRouteState) -> BlogResult<&Arc<BlogService>> {
    state
        .service
        .as_ref()
        .ok_or_else(|| BlogError::not_found("blog_disabled", "blog content service is disabled"))
}

fn read_envelope(
    data: Value,
    meta: &SnapshotMeta,
    next_cursor: Option<Option<String>>,
) -> Response {
    let mut meta_json = json!({
        "schemaVersion": SCHEMA_VERSION,
        "revision": meta.revision.to_string(),
        "syncedAt": meta.synced_at,
    });
    if let Some(cursor) = next_cursor {
        meta_json["nextCursor"] = cursor.map(Value::String).unwrap_or(Value::Null);
    }
    Json(json!({"data": data, "meta": meta_json})).into_response()
}

async fn list_posts(
    State(state): State<BlogRouteState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let result = async {
        let service = blog_service(&state)?;
        let kind = PostKind::parse(query.get("kind"), PostKind::Post)?;
        let lang = PostLangFilter::parse(query.get("lang"), PostLangFilter::All)?;
        let tag = query
            .get("tag")
            .map(String::as_str)
            .filter(|value| !value.trim().is_empty());
        let limit = parse_limit(query.get("limit"), 20, 100)?;
        let (meta, posts) = service.visible_posts(kind, tag, lang).await?;
        let kind_name = kind_to_str(kind);
        let cursor_lang = lang.as_cursor_opt();
        let cursor = decode_cursor(query.get("cursor"))?;
        let offset = if let Some(cursor) = cursor {
            if cursor.revision != meta.revision.to_string()
                || cursor.kind != kind_name
                || cursor.tag.as_deref() != tag
                || cursor.lang != cursor_lang
            {
                return Err(BlogError::new(
                    StatusCode::CONFLICT,
                    "cursor_expired",
                    "cursor no longer matches the current snapshot",
                ));
            }
            cursor.offset
        } else {
            0
        };
        if offset > posts.len() {
            return Err(BlogError::bad_request(
                "invalid_cursor",
                "cursor offset is invalid",
            ));
        }
        let end = (offset + limit).min(posts.len());
        let data: Vec<Value> = posts[offset..end]
            .iter()
            .map(|post| serde_json::to_value(&post.post).expect("PostData is serializable"))
            .collect();
        let next_cursor = if end < posts.len() {
            Some(encode_cursor(&CursorPayload {
                revision: meta.revision.to_string(),
                kind: kind_name.to_string(),
                tag: tag.map(str::to_string),
                lang: cursor_lang,
                offset: end,
            })?)
        } else {
            None
        };
        Ok::<_, BlogError>(read_envelope(Value::Array(data), &meta, Some(next_cursor)))
    }
    .await;
    result.unwrap_or_else(error_response)
}

async fn get_post_by_slug(
    State(state): State<BlogRouteState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let result = async {
        let slug = query
            .get("slug")
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| BlogError::bad_request("slug_required", "slug is required"))?;
        let lang = PostLangFilter::parse(query.get("lang"), PostLangFilter::All)?;
        let service = blog_service(&state)?;
        let (meta, post) = service.post_by_slug(slug, lang).await?;
        let data = serde_json::to_value(post.post)
            .map_err(|_| BlogError::internal("serialize post failed"))?;
        Ok::<_, BlogError>(read_envelope(data, &meta, None))
    }
    .await;
    result.unwrap_or_else(error_response)
}

async fn get_document(
    State(state): State<BlogRouteState>,
    Path(page_id): Path<String>,
) -> Response {
    let result = async {
        let service = blog_service(&state)?;
        let (meta, post) = service.post_by_id(&page_id).await?;
        let document = post
            .document_json
            .as_deref()
            .ok_or_else(|| BlogError::not_found("document_not_found", "document not found"))?;
        let value = serde_json::from_str(document)
            .map_err(|_| BlogError::internal("stored document is invalid"))?;
        Ok::<_, BlogError>(read_envelope(value, &meta, None))
    }
    .await;
    result.unwrap_or_else(error_response)
}

async fn get_og(State(state): State<BlogRouteState>, Path(page_id): Path<String>) -> Response {
    let result = async {
        let service = blog_service(&state)?;
        let (meta, post) = service.post_by_id(&page_id).await?;
        let cover_url = post.cover_url.clone().unwrap_or_default();
        let data = json!({
            "id": post.post.id,
            "title": post.post.title,
            "summary": post.post.summary,
            "coverUrl": cover_url,
            "coverType": post.cover_type,
        });
        Ok::<_, BlogError>(read_envelope(data, &meta, None))
    }
    .await;
    result.unwrap_or_else(error_response)
}

async fn list_tags(
    State(state): State<BlogRouteState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let result = async {
        let service = blog_service(&state)?;
        let lang = PostLangFilter::parse(query.get("lang"), PostLangFilter::All)?;
        let (meta, posts) = service.visible_posts(PostKind::Post, None, lang).await?;
        let mut counts: HashMap<String, i64> = HashMap::new();
        for post in posts {
            for tag in post.post.tags {
                *counts.entry(tag).or_default() += 1;
            }
        }
        let mut tags: Vec<_> = counts
            .into_iter()
            .map(|(name, count)| json!({"name": name, "count": count}))
            .collect();
        tags.sort_by(|left, right| {
            left["name"]
                .as_str()
                .unwrap_or_default()
                .cmp(right["name"].as_str().unwrap_or_default())
        });
        Ok::<_, BlogError>(read_envelope(Value::Array(tags), &meta, None))
    }
    .await;
    result.unwrap_or_else(error_response)
}

async fn search_posts(
    State(state): State<BlogRouteState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let result = async {
        let service = blog_service(&state)?;
        let kind = PostKind::parse(query.get("kind"), PostKind::Post)?;
        let lang = PostLangFilter::parse(query.get("lang"), PostLangFilter::All)?;
        let limit = parse_limit(query.get("limit"), 20, 50)?;
        let keyword = query
            .get("q")
            .map(String::as_str)
            .unwrap_or_default()
            .trim();
        if keyword.chars().count() < 2 {
            let meta = service.require_snapshot_meta().await?;
            return Ok::<_, BlogError>(read_envelope(Value::Array(Vec::new()), &meta, None));
        }
        let tokens: Vec<String> = keyword
            .split_whitespace()
            .map(|token| token.chars().take(64).collect::<String>().to_lowercase())
            .filter(|token| !token.is_empty())
            .take(6)
            .collect();
        if tokens.is_empty() {
            let meta = service.require_snapshot_meta().await?;
            return Ok(read_envelope(Value::Array(Vec::new()), &meta, None));
        }
        let tag = query
            .get("tag")
            .map(String::as_str)
            .filter(|value| !value.trim().is_empty());
        let (meta, posts) = service.visible_posts(kind, tag, lang).await?;
        let data = posts
            .into_iter()
            .filter(|post| {
                let combined = format!(
                    "{} {} {}",
                    post.post.title,
                    post.post.summary,
                    post.post.tags.join(" ")
                )
                .to_lowercase();
                tokens.iter().all(|token| combined.contains(token))
            })
            .take(limit)
            .map(|post| serde_json::to_value(post.post).expect("PostData is serializable"))
            .collect();
        Ok::<_, BlogError>(read_envelope(Value::Array(data), &meta, None))
    }
    .await;
    result.unwrap_or_else(error_response)
}

async fn notion_webhook(
    State(state): State<BlogRouteState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let result = async {
        let service = blog_service(&state)?;
        let accepted = service.accept_webhook(&headers, &body).await?;
        Ok::<_, BlogError>(Json(accepted).into_response())
    }
    .await;
    result.unwrap_or_else(error_response)
}

async fn admin_sync(
    State(state): State<BlogRouteState>,
    headers: HeaderMap,
    Json(input): Json<AdminSyncInput>,
) -> Response {
    let result = async {
        let service = blog_service(&state)?;
        require_admin(&headers, service)?;
        let job_id = service
            .enqueue_admin_sync(&input.mode, input.page_id.as_deref())
            .await?;
        Ok::<_, BlogError>((StatusCode::ACCEPTED, Json(json!({"jobId": job_id}))).into_response())
    }
    .await;
    result.unwrap_or_else(error_response)
}

async fn sync_status(
    State(state): State<BlogRouteState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Response {
    let result = async {
        let service = blog_service(&state)?;
        require_admin(&headers, service)?;
        let data = service.job_status(&job_id).await?;
        let meta = service.snapshot_meta().await?;
        Ok::<_, BlogError>(read_envelope(data, &meta, None))
    }
    .await;
    result.unwrap_or_else(error_response)
}

async fn webhook_enrollment_status(
    State(state): State<BlogRouteState>,
    headers: HeaderMap,
) -> Response {
    let result = async {
        let service = blog_service(&state)?;
        require_admin(&headers, service)?;
        let data = service.webhook_enrollment_status().await?;
        Ok::<_, BlogError>(no_store(Json(data).into_response()))
    }
    .await;
    no_store(result.unwrap_or_else(error_response))
}

async fn webhook_enrollment(
    State(state): State<BlogRouteState>,
    headers: HeaderMap,
    Json(input): Json<WebhookEnrollmentInput>,
) -> Response {
    let result = async {
        let service = blog_service(&state)?;
        require_admin(&headers, service)?;
        let data = service.update_webhook_enrollment(&input).await?;
        Ok::<_, BlogError>(no_store(Json(data).into_response()))
    }
    .await;
    no_store(result.unwrap_or_else(error_response))
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn require_admin(headers: &HeaderMap, service: &BlogService) -> BlogResult<()> {
    let expected = format!("Bearer {}", service.config.admin_sync_token);
    let actual = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if constant_time_eq(actual.as_bytes(), expected.as_bytes()) {
        return Ok(());
    }
    Err(BlogError::forbidden(
        "admin_unauthorized",
        "blog admin authorization is required",
    ))
}

fn parse_limit(value: Option<&String>, default: usize, max: usize) -> BlogResult<usize> {
    let value = match value {
        None => return Ok(default),
        Some(value) => value,
    };
    let parsed = value
        .parse::<usize>()
        .map_err(|_| BlogError::bad_request("invalid_limit", "limit must be a positive integer"))?;
    if parsed == 0 || parsed > max {
        return Err(BlogError::bad_request(
            "invalid_limit",
            format!("limit must be between 1 and {}", max),
        ));
    }
    Ok(parsed)
}

fn kind_to_str(kind: PostKind) -> &'static str {
    match kind {
        PostKind::Post => "post",
        PostKind::Page => "page",
        PostKind::All => "all",
    }
}

fn encode_cursor(payload: &CursorPayload) -> BlogResult<String> {
    let bytes =
        serde_json::to_vec(payload).map_err(|_| BlogError::internal("serialize cursor failed"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn decode_cursor(value: Option<&String>) -> BlogResult<Option<CursorPayload>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| BlogError::bad_request("invalid_cursor", "cursor is invalid"))?;
    let cursor = serde_json::from_slice(&bytes)
        .map_err(|_| BlogError::bad_request("invalid_cursor", "cursor is invalid"))?;
    Ok(Some(cursor))
}

async fn initialize_schema(pool: &PgPool) -> BlogResult<()> {
    let statements = [
        r#"
CREATE TABLE IF NOT EXISTS blog_meta (
    singleton BIGINT PRIMARY KEY CHECK(singleton = 1),
    revision BIGINT NOT NULL DEFAULT 0,
    synced_at TEXT,
    ready BIGINT NOT NULL DEFAULT 0,
    next_poll_at BIGINT NOT NULL DEFAULT 0
)
        "#,
        r#"
CREATE TABLE IF NOT EXISTS blog_posts (
    page_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    slug TEXT NOT NULL,
    summary TEXT NOT NULL,
    lang TEXT NOT NULL DEFAULT 'zh',
    tags_json TEXT NOT NULL,
    type_json TEXT NOT NULL,
    status_json TEXT NOT NULL,
    formats_json TEXT NOT NULL,
    full_width BIGINT NOT NULL,
    date_millis BIGINT NOT NULL,
    published BIGINT NOT NULL,
    source_order BIGINT NOT NULL,
    document_json TEXT,
    document_fetched_at BIGINT,
    last_edited_time TEXT NOT NULL,
    cover_url TEXT,
    cover_type TEXT CHECK(cover_type IN ('external', 'file') OR cover_type IS NULL),
    properties_json TEXT NOT NULL,
    updated_at BIGINT NOT NULL
)
        "#,
        "ALTER TABLE blog_posts ADD COLUMN IF NOT EXISTS lang TEXT NOT NULL DEFAULT 'zh'",
        r#"
CREATE TABLE IF NOT EXISTS blog_webhook_inbox (
    id TEXT PRIMARY KEY,
    subscription_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('queued', 'ignored', 'processed')),
    job_id TEXT,
    received_at BIGINT NOT NULL,
    processed_at BIGINT,
    UNIQUE(subscription_id, event_id)
)
        "#,
        r#"
CREATE TABLE IF NOT EXISTS blog_webhook_enrollment (
    singleton BIGINT PRIMARY KEY CHECK(singleton = 1),
    state TEXT NOT NULL CHECK(state IN ('closed', 'open', 'pending')),
    expires_at BIGINT,
    pending_token TEXT,
    active_token TEXT,
    updated_at BIGINT NOT NULL
)
        "#,
        r#"
CREATE TABLE IF NOT EXISTS blog_sync_jobs (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK(kind IN ('full', 'page')),
    page_id TEXT,
    inbox_id TEXT,
    status TEXT NOT NULL CHECK(status IN ('queued', 'running', 'retry', 'succeeded')),
    attempts BIGINT NOT NULL DEFAULT 0,
    next_attempt_at BIGINT NOT NULL,
    last_error TEXT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    completed_at BIGINT
)
        "#,
        r#"
CREATE TABLE IF NOT EXISTS blog_outbox (
    id TEXT PRIMARY KEY,
    revision TEXT NOT NULL,
    scope TEXT NOT NULL CHECK(scope IN ('pages', 'site')),
    changes_json TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('pending', 'sending', 'retry', 'sent')),
    attempts BIGINT NOT NULL DEFAULT 0,
    next_attempt_at BIGINT NOT NULL,
    last_error TEXT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    sent_at BIGINT
)
        "#,
        "CREATE INDEX IF NOT EXISTS idx_blog_posts_visible ON blog_posts(published, date_millis, source_order)",
        "CREATE INDEX IF NOT EXISTS idx_blog_sync_jobs_due ON blog_sync_jobs(status, next_attempt_at, created_at)",
        "CREATE INDEX IF NOT EXISTS idx_blog_outbox_due ON blog_outbox(status, next_attempt_at, created_at)",
        "CREATE INDEX IF NOT EXISTS idx_blog_inbox_received ON blog_webhook_inbox(received_at)",
    ];
    for statement in statements {
        sqlx::query(statement)
            .execute(pool)
            .await
            .map_err(|_| BlogError::internal("initialize blog database failed"))?;
    }
    sqlx::query(
        "INSERT INTO blog_meta (singleton, revision, ready, next_poll_at) VALUES (1, 0, 0, 0) ON CONFLICT DO NOTHING",
    )
    .execute(pool)
    .await
    .map_err(|_| BlogError::internal("initialize blog metadata failed"))?;
    sqlx::query(
        r#"UPDATE blog_meta SET next_poll_at = 0 WHERE singleton = 1 AND EXISTS (SELECT 1 FROM blog_posts WHERE properties_json NOT LIKE '%"lang":%')"#,
    )
    .execute(pool)
    .await
    .map_err(|_| BlogError::internal("schedule blog language backfill failed"))?;
    sqlx::query(
        "INSERT INTO blog_webhook_enrollment (singleton, state, updated_at) VALUES (1, 'closed', $1) ON CONFLICT DO NOTHING",
    )
    .bind(now_millis())
    .execute(pool)
    .await
    .map_err(|_| BlogError::internal("initialize webhook enrollment failed"))?;
    Ok(())
}

fn stored_post_from_row(row: &sqlx::postgres::PgRow) -> BlogResult<StoredPost> {
    let tags_json: String = row
        .try_get("tags_json")
        .map_err(|_| BlogError::internal("decode blog post failed"))?;
    let type_json: String = row
        .try_get("type_json")
        .map_err(|_| BlogError::internal("decode blog post failed"))?;
    let status_json: String = row
        .try_get("status_json")
        .map_err(|_| BlogError::internal("decode blog post failed"))?;
    let formats_json: String = row
        .try_get("formats_json")
        .map_err(|_| BlogError::internal("decode blog post failed"))?;
    Ok(StoredPost {
        post: PostData {
            id: row
                .try_get("page_id")
                .map_err(|_| BlogError::internal("decode blog post failed"))?,
            title: row
                .try_get("title")
                .map_err(|_| BlogError::internal("decode blog post failed"))?,
            slug: row
                .try_get("slug")
                .map_err(|_| BlogError::internal("decode blog post failed"))?,
            summary: row
                .try_get("summary")
                .map_err(|_| BlogError::internal("decode blog post failed"))?,
            lang: normalize_post_lang(
                row.try_get::<String, _>("lang").ok().as_deref(),
            ),
            tags: decode_string_list(&tags_json)?,
            post_type: decode_string_list(&type_json)?,
            status: decode_string_list(&status_json)?,
            formats: decode_string_list(&formats_json)?,
            full_width: row
                .try_get::<i64, _>("full_width")
                .map_err(|_| BlogError::internal("decode blog post failed"))?
                != 0,
            date: row
                .try_get("date_millis")
                .map_err(|_| BlogError::internal("decode blog post failed"))?,
        },
        published: row
            .try_get::<i64, _>("published")
            .map_err(|_| BlogError::internal("decode blog post failed"))?
            != 0,
        source_order: row
            .try_get("source_order")
            .map_err(|_| BlogError::internal("decode blog post failed"))?,
        document_json: row
            .try_get("document_json")
            .map_err(|_| BlogError::internal("decode blog post failed"))?,
        document_fetched_at: row
            .try_get("document_fetched_at")
            .map_err(|_| BlogError::internal("decode blog post failed"))?,
        last_edited_time: row
            .try_get("last_edited_time")
            .map_err(|_| BlogError::internal("decode blog post failed"))?,
        cover_url: row
            .try_get("cover_url")
            .map_err(|_| BlogError::internal("decode blog post failed"))?,
        cover_type: row
            .try_get("cover_type")
            .map_err(|_| BlogError::internal("decode blog post failed"))?,
        properties_json: row
            .try_get("properties_json")
            .map_err(|_| BlogError::internal("decode blog post failed"))?,
    })
}

async fn load_all_posts_tx(
    tx: &mut Transaction<'_, Postgres>,
) -> BlogResult<HashMap<String, StoredPost>> {
    let rows = sqlx::query(POST_SELECT_SQL)
        .fetch_all(&mut **tx)
        .await
        .map_err(|_| BlogError::internal("read blog posts failed"))?;
    let mut posts = HashMap::new();
    for row in rows {
        let post = stored_post_from_row(&row)?;
        posts.insert(post.post.id.clone(), post);
    }
    Ok(posts)
}

async fn snapshot_meta_tx(tx: &mut Transaction<'_, Postgres>) -> BlogResult<SnapshotMeta> {
    let row = sqlx::query(
        "SELECT revision, synced_at, ready, next_poll_at FROM blog_meta WHERE singleton = 1",
    )
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| BlogError::internal("read blog snapshot metadata failed"))?
    .ok_or_else(|| BlogError::internal("blog snapshot metadata is missing"))?;
    Ok(SnapshotMeta {
        revision: row
            .try_get("revision")
            .map_err(|_| BlogError::internal("decode blog snapshot metadata failed"))?,
        synced_at: row
            .try_get("synced_at")
            .map_err(|_| BlogError::internal("decode blog snapshot metadata failed"))?,
        ready: row
            .try_get::<i64, _>("ready")
            .map_err(|_| BlogError::internal("decode blog snapshot metadata failed"))?
            != 0,
        next_poll_at: row
            .try_get("next_poll_at")
            .map_err(|_| BlogError::internal("decode blog snapshot metadata failed"))?,
    })
}

fn decode_string_list(value: &str) -> BlogResult<Vec<String>> {
    serde_json::from_str(value).map_err(|_| BlogError::internal("stored blog post is invalid"))
}

fn json_string<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("known serializable blog value")
}

fn required_string(
    object: &Map<String, Value>,
    key: &str,
    message: &'static str,
) -> BlogResult<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| BlogError::upstream(message))
}

fn property_by_name<'a>(properties: &'a Map<String, Value>, names: &[&str]) -> Option<&'a Value> {
    for name in names {
        if let Some(value) = properties.get(*name) {
            return Some(value);
        }
        if let Some((_, value)) = properties
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            return Some(value);
        }
    }
    None
}

fn read_text_property(properties: &Map<String, Value>, names: &[&str]) -> String {
    let Some(property) = property_by_name(properties, names) else {
        return String::new();
    };
    match property.get("type").and_then(Value::as_str) {
        Some("title") => plain_text(property.get("title")),
        Some("rich_text") => plain_text(property.get("rich_text")),
        Some("url") => property
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
        _ => String::new(),
    }
}

fn read_lang_property(properties: &Map<String, Value>) -> String {
    let names = ["lang", "language", "语言"];
    let raw = read_select_property(properties, &names)
        .or_else(|| {
            let text = read_text_property(properties, &names);
            (!text.is_empty()).then_some(text)
        })
        .or_else(|| read_multi_select_property(properties, &names).into_iter().next());
    normalize_post_lang(raw.as_deref())
}

fn normalize_post_lang(raw: Option<&str>) -> String {
    let value = raw.unwrap_or_default().trim().to_ascii_lowercase();
    if value == "en"
        || value.starts_with("en-")
        || value.starts_with("en_")
        || value == "english"
    {
        "en".to_string()
    } else {
        "zh".to_string()
    }
}

fn read_select_property(properties: &Map<String, Value>, names: &[&str]) -> Option<String> {
    let property = property_by_name(properties, names)?;
    match property.get("type").and_then(Value::as_str) {
        Some("select") => property
            .get("select")
            .and_then(Value::as_object)
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string),
        Some("status") => property
            .get("status")
            .and_then(Value::as_object)
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}

fn read_multi_select_property(properties: &Map<String, Value>, names: &[&str]) -> Vec<String> {
    let Some(property) = property_by_name(properties, names) else {
        return Vec::new();
    };
    if property.get("type").and_then(Value::as_str) != Some("multi_select") {
        return Vec::new();
    }
    let mut unique = HashSet::new();
    property
        .get("multi_select")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| value.get("name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .filter(|value| unique.insert((*value).to_string()))
        .map(str::to_string)
        .collect()
}

fn read_date_property(properties: &Map<String, Value>, names: &[&str]) -> Option<String> {
    let property = property_by_name(properties, names)?;
    if property.get("type").and_then(Value::as_str) != Some("date") {
        return None;
    }
    property
        .get("date")
        .and_then(Value::as_object)
        .and_then(|value| value.get("start"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn plain_text(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("plain_text").and_then(Value::as_str))
        .collect()
}

fn normalize_formats(values: Vec<String>) -> Vec<String> {
    let selected: HashSet<_> = values
        .iter()
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty())
        .collect();
    let mut formats = Vec::new();
    if selected.contains("全宽")
        || selected.contains("wide")
        || selected.contains("full width")
        || selected.contains("fullwidth")
    {
        formats.push("wide".to_string());
    }
    if selected.contains("多代码")
        || selected.contains("codeheavy")
        || selected.contains("code heavy")
        || selected.contains("multi code")
        || selected.contains("multicode")
    {
        formats.push("codeHeavy".to_string());
    }
    formats
}

fn parse_notion_date_millis(value: &str, timezone: &str) -> BlogResult<i64> {
    let value = value.trim();
    if let Ok(value) = DateTime::parse_from_rfc3339(value) {
        return Ok(value.timestamp_millis());
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| BlogError::upstream("Notion page has an invalid date"))?;
    let offset = timezone_offset(timezone)?;
    offset
        .from_local_datetime(&date.and_hms_opt(0, 0, 0).expect("valid midnight"))
        .single()
        .map(|value| value.timestamp_millis())
        .ok_or_else(|| BlogError::upstream("Notion page has an ambiguous date"))
}

fn timezone_offset(timezone: &str) -> BlogResult<FixedOffset> {
    if timezone == "Asia/Shanghai" {
        return FixedOffset::east_opt(8 * 3600)
            .ok_or_else(|| BlogError::internal("invalid default timezone offset"));
    }
    let bytes = timezone.as_bytes();
    if bytes.len() == 6
        && matches!(bytes[0], b'+' | b'-')
        && bytes[3] == b':'
        && bytes[1..3].iter().all(u8::is_ascii_digit)
        && bytes[4..6].iter().all(u8::is_ascii_digit)
    {
        let hours = timezone[1..3].parse::<i32>().unwrap_or(99);
        let minutes = timezone[4..6].parse::<i32>().unwrap_or(99);
        let sign = if bytes[0] == b'-' { -1 } else { 1 };
        return FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
            .ok_or_else(|| BlogError::bad_request("invalid_timezone", "BLOG_TIMEZONE is invalid"));
    }
    Err(BlogError::bad_request(
        "invalid_timezone",
        "BLOG_TIMEZONE must be Asia/Shanghai or a fixed +HH:MM offset",
    ))
}

fn is_published(post: &PostData, now: i64) -> bool {
    post.post_type
        .first()
        .map(String::as_str)
        .is_some_and(|value| matches!(value, "Post" | "Page"))
        && post.status.first().map(String::as_str) == Some("Published")
        && !post.title.is_empty()
        && !post.slug.is_empty()
        && post.date <= now
}

fn cover_from_page(page: &Value) -> (Option<String>, Option<String>) {
    let Some(cover) = page.get("cover").and_then(Value::as_object) else {
        return (None, None);
    };
    let kind = cover.get("type").and_then(Value::as_str);
    match kind {
        Some("external") => (
            cover
                .get("external")
                .and_then(Value::as_object)
                .and_then(|value| value.get("url"))
                .and_then(Value::as_str)
                .map(str::to_string),
            Some("external".to_string()),
        ),
        Some("file") => (
            cover
                .get("file")
                .and_then(Value::as_object)
                .and_then(|value| value.get("url"))
                .and_then(Value::as_str)
                .map(str::to_string),
            Some("file".to_string()),
        ),
        _ => (None, None),
    }
}

/// Mirrors `packages/notion-type/src/normalize.ts`: raw blocks are retained
/// when valid, unknown or malformed block payloads become `unsupported`, and
/// child relationships are represented separately from block objects.
pub fn normalize_notion_document(
    page_id: &str,
    child_blocks: HashMap<String, Vec<Value>>,
) -> Value {
    let page_id = page_id.trim();
    let mut blocks_by_id = Map::new();
    let mut children_by_id = Map::new();
    let mut visited_parents = HashSet::new();

    fn visit(
        parent_id: &str,
        collection: &[Value],
        child_blocks: &HashMap<String, Vec<Value>>,
        blocks_by_id: &mut Map<String, Value>,
        children_by_id: &mut Map<String, Value>,
        visited_parents: &mut HashSet<String>,
    ) {
        if !visited_parents.insert(parent_id.to_string()) {
            return;
        }
        let mut ids = Vec::new();
        for raw in collection {
            let nested_children = raw
                .get("children")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let Some(block) = normalize_notion_block(raw) else {
                continue;
            };
            let Some(id) = block.get("id").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            let has_children = block
                .get("has_children")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            blocks_by_id.insert(id.clone(), block);
            ids.push(Value::String(id.clone()));
            if !nested_children.is_empty() {
                visit(
                    &id,
                    &nested_children,
                    child_blocks,
                    blocks_by_id,
                    children_by_id,
                    visited_parents,
                );
            } else if let Some(children) = child_blocks.get(&id) {
                visit(
                    &id,
                    children,
                    child_blocks,
                    blocks_by_id,
                    children_by_id,
                    visited_parents,
                );
            } else if has_children {
                children_by_id
                    .entry(id)
                    .or_insert_with(|| Value::Array(Vec::new()));
            }
        }
        children_by_id.insert(parent_id.to_string(), Value::Array(ids));
    }

    let roots = child_blocks.get(page_id).cloned().unwrap_or_default();
    visit(
        page_id,
        &roots,
        &child_blocks,
        &mut blocks_by_id,
        &mut children_by_id,
        &mut visited_parents,
    );
    let root_ids = children_by_id
        .get(page_id)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut document = json!({
        "pageId": page_id,
        "rootIds": root_ids,
        "blocksById": blocks_by_id,
        "childrenById": children_by_id,
        "toc": [],
    });
    let toc = build_toc(&document);
    document["toc"] = Value::Array(toc);
    document
}

fn normalize_notion_block(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    let id = object.get("id").and_then(Value::as_str)?.trim();
    if id.is_empty() {
        return None;
    }
    let raw_type = object
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unsupported");
    let known = is_known_block_type(raw_type);
    let valid = known && valid_block_payload(raw_type, object);
    let mut normalized = object.clone();
    normalized.remove("children");
    normalized.insert("id".to_string(), Value::String(id.to_string()));
    // The TypeScript contract also retains an explicit provenance payload for
    // blocks already labelled `unsupported` by an upstream response.
    if raw_type == "unsupported" || !known || !valid {
        normalized.insert("type".to_string(), Value::String("unsupported".to_string()));
        normalized.insert("unsupported".to_string(), json!({"originalType": raw_type}));
    } else {
        normalized.insert("type".to_string(), Value::String(raw_type.to_string()));
    }
    Some(Value::Object(normalized))
}

fn is_known_block_type(value: &str) -> bool {
    matches!(
        value,
        "paragraph"
            | "heading_1"
            | "heading_2"
            | "heading_3"
            | "heading_4"
            | "quote"
            | "callout"
            | "equation"
            | "code"
            | "image"
            | "column"
            | "column_list"
            | "toggle"
            | "template"
            | "tab"
            | "table_of_contents"
            | "link_to_page"
            | "child_page"
            | "child_database"
            | "synced_block"
            | "breadcrumb"
            | "embed"
            | "bookmark"
            | "video"
            | "audio"
            | "pdf"
            | "file"
            | "table"
            | "table_row"
            | "link_preview"
            | "divider"
            | "bulleted_list_item"
            | "numbered_list_item"
            | "to_do"
            | "unsupported"
    )
}

fn valid_block_payload(block_type: &str, object: &Map<String, Value>) -> bool {
    let payload = |key: &str| object.get(key).and_then(Value::as_object);
    let has_rich_text = |key: &str| {
        payload(key)
            .and_then(|value| value.get("rich_text"))
            .and_then(Value::as_array)
            .is_some()
    };
    let string_field = |key: &str, field: &str| {
        payload(key)
            .and_then(|value| value.get(field))
            .and_then(Value::as_str)
            .is_some()
    };
    match block_type {
        "paragraph" | "heading_1" | "heading_2" | "heading_3" | "heading_4" | "quote"
        | "callout" | "toggle" | "template" | "bulleted_list_item" | "numbered_list_item"
        | "to_do" => has_rich_text(block_type),
        "equation" | "image" | "column" | "tab" | "link_to_page" | "synced_block" | "video"
        | "audio" | "pdf" | "file" => payload(block_type).is_some(),
        "code" => has_rich_text("code") && string_field("code", "language"),
        "child_page" | "child_database" => string_field(block_type, "title"),
        "embed" | "bookmark" | "link_preview" => string_field(block_type, "url"),
        "table" => {
            let Some(table) = payload("table") else {
                return false;
            };
            table.get("table_width").and_then(Value::as_i64).is_some()
                && table
                    .get("has_column_header")
                    .and_then(Value::as_bool)
                    .is_some()
                && table
                    .get("has_row_header")
                    .and_then(Value::as_bool)
                    .is_some()
        }
        "table_row" => payload("table_row")
            .and_then(|value| value.get("cells"))
            .and_then(Value::as_array)
            .is_some(),
        "column_list" | "table_of_contents" | "breadcrumb" | "divider" | "unsupported" => true,
        _ => false,
    }
}

fn build_toc(document: &Value) -> Vec<Value> {
    let blocks = document
        .get("blocksById")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let children = document
        .get("childrenById")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let roots = document
        .get("rootIds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut toc = Vec::new();
    let mut visited = HashSet::new();
    fn walk(
        ids: &[Value],
        blocks: &Map<String, Value>,
        children: &Map<String, Value>,
        visited: &mut HashSet<String>,
        toc: &mut Vec<Value>,
    ) {
        for id_value in ids {
            let Some(id) = id_value.as_str() else {
                continue;
            };
            if !visited.insert(id.to_string()) {
                continue;
            }
            if let Some(block) = blocks.get(id) {
                let block_type = block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let level = match block_type {
                    "heading_1" => Some(0),
                    "heading_2" => Some(1),
                    "heading_3" => Some(2),
                    "heading_4" => Some(3),
                    _ => None,
                };
                if let Some(indent_level) = level {
                    let text = block
                        .get(block_type)
                        .and_then(Value::as_object)
                        .and_then(|value| value.get("rich_text"));
                    let text = plain_text(text).trim().to_string();
                    if !text.is_empty() {
                        toc.push(json!({"id": id, "text": text, "indentLevel": indent_level}));
                    }
                }
            }
            if let Some(child_ids) = children.get(id).and_then(Value::as_array) {
                walk(child_ids, blocks, children, visited, toc);
            }
        }
    }
    walk(&roots, &blocks, &children, &mut visited, &mut toc);
    toc
}

fn verify_notion_signature(body: &[u8], token: &str, actual: &str) -> bool {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(token.as_bytes()) else {
        return false;
    };
    mac.update(body);
    let expected = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    constant_time_eq(expected.as_bytes(), actual.trim().as_bytes())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let max_len = left.len().max(right.len());
    let mut difference = left.len() ^ right.len();
    for index in 0..max_len {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        difference |= usize::from(a ^ b);
    }
    difference == 0
}

fn is_verification_request(payload: &Value) -> bool {
    payload
        .get("verification_token")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        && payload
            .get("type")
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
}

fn webhook_requires_reconciliation(payload: &Value, configured_data_source_id: &str) -> bool {
    let event_type = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if event_type.is_empty() {
        return false;
    }
    let entity_id = payload
        .get("entity")
        .and_then(Value::as_object)
        .and_then(|entity| entity.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if event_type.starts_with("data_source.") {
        return normalize_notion_id(entity_id) == normalize_notion_id(configured_data_source_id);
    }
    if event_type.starts_with("database.") {
        // A database ID is not interchangeable with a data source ID in new
        // Notion APIs. Reconcile from the configured query instead of trusting
        // the event's container identifier.
        return true;
    }
    if !event_type.starts_with("page.") {
        return false;
    }
    if event_type == "page.moved" {
        // A moved page can report its new, foreign parent. Reconcile the
        // configured source instead of trusting that parent so a previously
        // public member is promptly removed, while the foreign page itself
        // can never enter the snapshot.
        return !entity_id.trim().is_empty();
    }
    let parent_source = webhook_parent_data_source(payload);
    // Missing parent metadata is intentionally reconciled through the
    // configured data-source query; it cannot authorize a public page itself.
    parent_source
        .map(|source| normalize_notion_id(source) == normalize_notion_id(configured_data_source_id))
        .unwrap_or(true)
}

/// Use a narrow, page-level reconciliation only when the webhook explicitly
/// identifies the configured data source and the event cannot change source
/// membership or the ordering of other pages. Everything else gets an
/// authoritative full source query.
fn webhook_page_target(payload: &Value, configured_data_source_id: &str) -> Option<String> {
    let event_type = payload.get("type").and_then(Value::as_str)?;
    if !matches!(
        event_type,
        "page.content_updated" | "page.properties_updated"
    ) {
        return None;
    }
    let parent_source = webhook_parent_data_source(payload)?;
    if normalize_notion_id(parent_source) != normalize_notion_id(configured_data_source_id) {
        return None;
    }
    payload
        .get("entity")
        .and_then(Value::as_object)
        .and_then(|entity| entity.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn webhook_parent_data_source(payload: &Value) -> Option<&str> {
    let data_parent = payload
        .get("data")
        .and_then(Value::as_object)
        .and_then(|data| data.get("parent"));
    let entity_parent = payload
        .get("entity")
        .and_then(Value::as_object)
        .and_then(|entity| entity.get("parent"));
    data_parent
        .or(entity_parent)
        .and_then(Value::as_object)
        .and_then(|parent| {
            parent
                .get("data_source_id")
                .or_else(|| {
                    (parent.get("type").and_then(Value::as_str) == Some("data_source_id"))
                        .then(|| parent.get("id"))
                        .flatten()
                })
                .and_then(Value::as_str)
        })
}

fn normalize_notion_id(value: &str) -> String {
    let compact = value.trim().replace('-', "").to_lowercase();
    if compact.len() == 32 && compact.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return compact;
    }
    value.trim().to_lowercase()
}

fn next_poll_at(
    candidates: &HashMap<String, SyncCandidate>,
    now: i64,
    interval_seconds: u64,
) -> i64 {
    let interval = i64::try_from(interval_seconds)
        .unwrap_or(i64::MAX / 1_000)
        .saturating_mul(1_000);
    let first_future = candidates
        .values()
        .filter(|candidate| {
            candidate
                .post
                .post_type
                .first()
                .map(String::as_str)
                .is_some_and(|value| matches!(value, "Post" | "Page"))
                && candidate.post.status.first().map(String::as_str) == Some("Published")
                && !candidate.post.title.is_empty()
                && !candidate.post.slug.is_empty()
                && candidate.post.date > now
        })
        .map(|candidate| candidate.post.date)
        .min();
    first_future
        .unwrap_or_else(|| now.saturating_add(interval))
        .min(now.saturating_add(interval))
}

fn next_poll_at_from_partial(
    old_posts: &HashMap<String, StoredPost>,
    updates: &HashMap<String, SyncCandidate>,
    removals: &[String],
    now: i64,
    interval_seconds: u64,
) -> i64 {
    let interval = i64::try_from(interval_seconds)
        .unwrap_or(i64::MAX / 1_000)
        .saturating_mul(1_000);
    let mut earliest = None;
    for (id, old) in old_posts {
        if removals.iter().any(|removed| removed == id) || updates.contains_key(id) {
            continue;
        }
        if old
            .post
            .post_type
            .first()
            .map(String::as_str)
            .is_some_and(|value| matches!(value, "Post" | "Page"))
            && old.post.status.first().map(String::as_str) == Some("Published")
            && !old.post.title.is_empty()
            && !old.post.slug.is_empty()
            && old.post.date > now
        {
            earliest =
                Some(earliest.map_or(old.post.date, |current: i64| current.min(old.post.date)));
        }
    }
    for candidate in updates.values() {
        if candidate
            .post
            .post_type
            .first()
            .map(String::as_str)
            .is_some_and(|value| matches!(value, "Post" | "Page"))
            && candidate.post.status.first().map(String::as_str) == Some("Published")
            && !candidate.post.title.is_empty()
            && !candidate.post.slug.is_empty()
            && candidate.post.date > now
        {
            earliest = Some(earliest.map_or(candidate.post.date, |current| {
                current.min(candidate.post.date)
            }));
        }
    }
    earliest
        .unwrap_or_else(|| now.saturating_add(interval))
        .min(now.saturating_add(interval))
}

fn parse_retry_after_ms(value: &str) -> Option<i64> {
    let value = value.trim();
    value
        .parse::<i64>()
        .ok()
        .filter(|value| *value >= 0)
        .map(|value| value.saturating_mul(1_000))
        .or_else(|| {
            DateTime::parse_from_rfc2822(value).ok().map(|retry_at| {
                retry_at
                    .with_timezone(&Utc)
                    .timestamp_millis()
                    .saturating_sub(now_millis())
                    .max(0)
            })
        })
}

fn retry_delay_ms(attempt: i64) -> i64 {
    let exponent = u32::try_from(attempt.clamp(0, 8)).unwrap_or(8);
    1_000_i64
        .saturating_mul(2_i64.saturating_pow(exponent))
        .min(300_000)
}

fn callback_change_is_safe(change: &BlogChange) -> bool {
    callback_required_string_is_safe(&change.page_id, 512)
        && change
            .old_slug
            .as_deref()
            .is_none_or(|slug| callback_slug_is_safe(slug))
        && change
            .new_slug
            .as_deref()
            .is_none_or(|slug| callback_slug_is_safe(slug))
}

fn callback_slug_is_safe(slug: &str) -> bool {
    callback_required_string_is_safe(slug, 256)
        && slug != "."
        && slug != ".."
        && !slug.starts_with('/')
        && !slug
            .chars()
            .any(|character| matches!(character, '\\' | '/' | '#' | '?'))
}

fn callback_required_string_is_safe(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value.trim() == value
        && !value
            .chars()
            .any(|character| character.is_control() || character == '\u{7f}')
}

fn now_millis() -> i64 {
    Utc::now().timestamp_millis()
}

fn iso_now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn new_id(prefix: &str) -> String {
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let entropy = format!("{}:{}:{}", prefix, now_millis(), counter);
    format!("{}-{}", prefix, sha256_hex(entropy.as_bytes()))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        net::SocketAddr,
        sync::{Arc, Mutex},
    };

    use axum::{
        Json, Router,
        extract::{Path as AxumPath, State},
        http::{HeaderMap, HeaderValue, StatusCode, header},
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use tokio::{net::TcpListener, task::JoinHandle};

    use super::{
        BlogChange, BlogConfig, BlogService, PostLangFilter, WebhookEnrollmentInput,
        callback_change_is_safe, normalize_notion_document, normalize_post_lang,
        read_lang_property, router, verify_notion_signature,
    };

    #[derive(Clone)]
    struct FakeUpstream {
        inner: Arc<Mutex<FakeState>>,
    }

    struct FakeState {
        pages: Vec<Value>,
        query_cursors: Vec<Option<String>>,
        repeat_query_cursor: bool,
        block_requests: HashMap<String, usize>,
        repeat_block_cursor_for: Option<String>,
        rejected_blocks: HashSet<String>,
        heading_429_remaining: usize,
        paragraph_text: String,
        callback_requests: Vec<Value>,
        callback_failures_remaining: usize,
        callback_authorized: bool,
    }

    impl FakeState {
        fn new() -> Self {
            Self {
                pages: vec![
                    fixture_page("page-one", "Welcome", "welcome", "Post"),
                    fixture_page("page-two", "About", "about", "Page"),
                ],
                query_cursors: Vec::new(),
                repeat_query_cursor: false,
                block_requests: HashMap::new(),
                repeat_block_cursor_for: None,
                rejected_blocks: HashSet::new(),
                heading_429_remaining: 1,
                paragraph_text: "Initial body".to_string(),
                callback_requests: Vec::new(),
                callback_failures_remaining: 1,
                callback_authorized: true,
            }
        }
    }

    fn fixture_page(id: &str, title: &str, slug: &str, post_type: &str) -> Value {
        json!({
            "id": id,
            "created_time": "2025-01-02T03:04:05.000Z",
            "last_edited_time": "2025-01-03T03:04:05.000Z",
            "parent": {"type": "data_source_id", "data_source_id": "ds"},
            "archived": false,
            "in_trash": false,
            "cover": {"type": "external", "external": {"url": "https://notion.example/signed-cover"}},
            "properties": {
                "title": {"type": "title", "title": [{"plain_text": title}]},
                "slug": {"type": "rich_text", "rich_text": [{"plain_text": slug}]},
                "summary": {"type": "rich_text", "rich_text": [{"plain_text": format!("{} summary", title)}]},
                "type": {"type": "select", "select": {"name": post_type}},
                "status": {"type": "status", "status": {"name": "Published"}},
                "tags": {"type": "multi_select", "multi_select": [{"name": "Rust"}]},
                "format": {"type": "multi_select", "multi_select": [{"name": "wide"}]},
                "date": {"type": "date", "date": {"start": "2025-01-02"}}
            }
        })
    }

    async fn fake_query(
        State(fake): State<FakeUpstream>,
        Json(payload): Json<Value>,
    ) -> Json<Value> {
        let cursor = payload
            .get("start_cursor")
            .and_then(Value::as_str)
            .map(str::to_string);
        let state = &mut *fake.inner.lock().expect("fake state");
        state.query_cursors.push(cursor.clone());
        let (results, has_more, next_cursor) = if state.repeat_query_cursor {
            (
                state.pages.first().cloned().into_iter().collect::<Vec<_>>(),
                true,
                Some("repeated-query-cursor"),
            )
        } else {
            let page_index = match cursor.as_deref() {
                None => Some(0),
                Some("cursor-two") => Some(1),
                _ => None,
            };
            let results = page_index
                .and_then(|index| state.pages.get(index))
                .cloned()
                .into_iter()
                .collect::<Vec<_>>();
            let has_more =
                page_index.is_some_and(|index| index.saturating_add(1) < state.pages.len());
            (results, has_more, has_more.then_some("cursor-two"))
        };
        Json(json!({
            "object": "list",
            "results": results,
            "has_more": has_more,
            "next_cursor": next_cursor,
        }))
    }

    async fn fake_children(
        State(fake): State<FakeUpstream>,
        AxumPath(block_id): AxumPath<String>,
    ) -> Response {
        let state = &mut *fake.inner.lock().expect("fake state");
        *state.block_requests.entry(block_id.clone()).or_default() += 1;
        if state.rejected_blocks.contains(&block_id) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"code": "restricted_resource"})),
            )
                .into_response();
        }
        if block_id == "heading-one" && state.heading_429_remaining > 0 {
            state.heading_429_remaining -= 1;
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"code": "rate_limited"})),
            )
                .into_response();
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("0"));
            return response;
        }
        let results = match block_id.as_str() {
            "page-one" => vec![
                json!({
                    "id": "heading-one",
                    "type": "heading_2",
                    "has_children": true,
                    "heading_2": {"rich_text": [{"plain_text": "A heading"}]}
                }),
                json!({
                    "id": "unknown-one",
                    "type": "new_upstream_block",
                    "has_children": false,
                    "new_upstream_block": {"value": true}
                }),
            ],
            "heading-one" => vec![json!({
                "id": "paragraph-one",
                "type": "paragraph",
                "has_children": false,
                "paragraph": {"rich_text": [{"plain_text": state.paragraph_text}]}
            })],
            "page-two" => Vec::new(),
            _ => Vec::new(),
        };
        let repeated_cursor = state.repeat_block_cursor_for.as_deref() == Some(block_id.as_str());
        Json(json!({
            "object": "list",
            "results": results,
            "has_more": repeated_cursor,
            "next_cursor": if repeated_cursor { json!("repeated-block-cursor") } else { Value::Null },
        }))
            .into_response()
    }

    async fn fake_callback(
        State(fake): State<FakeUpstream>,
        headers: HeaderMap,
        Json(payload): Json<Value>,
    ) -> Response {
        let state = &mut *fake.inner.lock().expect("fake state");
        state.callback_authorized &= headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            == Some("Bearer callback-token");
        state.callback_requests.push(payload.clone());
        if state.callback_failures_remaining > 0 {
            state.callback_failures_remaining -= 1;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false})),
            )
                .into_response();
        }
        Json(json!({
            "ok": true,
            "notificationId": payload.get("notificationId").cloned().unwrap_or(Value::Null),
            "revision": payload.get("revision").cloned().unwrap_or(Value::Null),
        }))
        .into_response()
    }

    async fn spawn_router(app: Router) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let address: SocketAddr = listener.local_addr().expect("test listener address");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve test router");
        });
        (format!("http://{}", address), task)
    }

    async fn spawn_fake_upstream() -> (String, FakeUpstream, JoinHandle<()>) {
        let fake = FakeUpstream {
            inner: Arc::new(Mutex::new(FakeState::new())),
        };
        let app = Router::new()
            .route("/v1/data_sources/ds/query", post(fake_query))
            .route("/v1/blocks/{block_id}/children", get(fake_children))
            .route("/api/cache/revalidate", post(fake_callback))
            .with_state(fake.clone());
        let (base, task) = spawn_router(app).await;
        (base, fake, task)
    }

    async fn service_for(
        base: &str,
        webhook_token: Option<&str>,
    ) -> (tempfile::TempDir, Arc<BlogService>) {
        let directory = tempfile::tempdir().expect("temporary blog directory");
        let database_url = crate::platform::server::postgres::test_database_url().await;
        let service = BlogService::from_config(BlogConfig {
            database_url,
            notion_api_base_url: format!("{}/v1", base),
            notion_integration_token: "notion-token".to_string(),
            notion_data_source_id: "ds".to_string(),
            notion_api_version: "2025-09-03".to_string(),
            webhook_verification_token: webhook_token.map(str::to_string),
            revalidate_url: format!("{}/api/cache/revalidate", base),
            revalidate_token: "callback-token".to_string(),
            admin_sync_token: "admin-token".to_string(),
            sort_by_date: false,
            timezone: "Asia/Shanghai".to_string(),
            sync_interval_seconds: 300,
            document_refresh_seconds: 60,
            callback_timeout_seconds: 3,
        })
        .await
        .expect("create test blog service");
        (directory, service)
    }

    fn signed_headers(body: &[u8], token: &str) -> HeaderMap {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;

        let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("test HMAC");
        mac.update(body);
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-notion-signature",
            HeaderValue::from_str(&signature).expect("signature header"),
        );
        headers.insert(
            "x-notion-subscription-id",
            HeaderValue::from_static("subscription-one"),
        );
        headers
    }

    #[tokio::test]
    async fn fake_upstream_sync_serves_snapshot_retries_429_and_recovers_callback() {
        let (base, fake, fake_task) = spawn_fake_upstream().await;
        let (_directory, service) = service_for(&base, Some("webhook-token")).await;

        service.process_due_work().await.expect("initial sync");
        let retry_status: String =
            sqlx::query_scalar("SELECT status FROM blog_outbox ORDER BY created_at ASC LIMIT 1")
                .fetch_one(&service.pool)
                .await
                .expect("read retry outbox");
        assert_eq!(retry_status, "retry");
        {
            let state = fake.inner.lock().expect("fake state");
            assert_eq!(
                state.query_cursors,
                vec![None, Some("cursor-two".to_string())]
            );
            assert_eq!(state.block_requests.get("heading-one"), Some(&2));
            assert_eq!(state.block_requests.get("page-one"), Some(&1));
            assert_eq!(state.callback_requests.len(), 1);
            assert!(state.callback_authorized);
        }

        sqlx::query("UPDATE blog_outbox SET next_attempt_at = 0 WHERE status = 'retry'")
            .execute(&service.pool)
            .await
            .expect("make callback due");
        service.process_due_work().await.expect("callback retry");
        let sent_status: String =
            sqlx::query_scalar("SELECT status FROM blog_outbox ORDER BY created_at ASC LIMIT 1")
                .fetch_one(&service.pool)
                .await
                .expect("read sent outbox");
        assert_eq!(sent_status, "sent");
        assert_eq!(
            fake.inner
                .lock()
                .expect("fake state")
                .callback_requests
                .len(),
            2
        );

        let (public_base, public_task) = spawn_router(router(Some(Arc::clone(&service)))).await;
        let client = reqwest::Client::new();
        let list: Value = client
            .get(format!("{}/api/v1/blog/posts", public_base))
            .send()
            .await
            .expect("list request")
            .json()
            .await
            .expect("list JSON");
        assert_eq!(list["data"].as_array().expect("post array").len(), 1);
        assert_eq!(list["data"][0]["id"], "page-one");
        assert_eq!(list["data"][0]["lang"], "zh");
        assert_eq!(list["data"][0]["fullWidth"], true);
        assert!(list["meta"]["revision"].as_str().is_some());

        let all_response: Value = client
            .get(format!(
                "{}/api/v1/blog/posts?kind=all&limit=1",
                public_base
            ))
            .send()
            .await
            .expect("all post request")
            .json()
            .await
            .expect("all post JSON");
        assert_eq!(all_response["data"][0]["id"], "page-one");
        let prior_cursor = all_response["meta"]["nextCursor"]
            .as_str()
            .expect("page cursor")
            .to_string();
        let tags: Value = client
            .get(format!("{}/api/v1/blog/tags", public_base))
            .send()
            .await
            .expect("tags request")
            .json()
            .await
            .expect("tags JSON");
        assert_eq!(tags["data"][0], json!({"name": "Rust", "count": 1}));
        let search: Value = client
            .get(format!("{}/api/v1/blog/search?q=welcome", public_base))
            .send()
            .await
            .expect("search request")
            .json()
            .await
            .expect("search JSON");
        assert_eq!(search["data"][0]["slug"], "welcome");
        let document: Value = client
            .get(format!(
                "{}/api/v1/blog/posts/page-one/document",
                public_base
            ))
            .send()
            .await
            .expect("document request")
            .json()
            .await
            .expect("document JSON");
        assert_eq!(document["data"]["toc"][0]["text"], "A heading");
        assert_eq!(
            document["data"]["blocksById"]["unknown-one"]["type"],
            "unsupported"
        );
        let og: Value = client
            .get(format!("{}/api/v1/blog/posts/page-one/og", public_base))
            .send()
            .await
            .expect("og request")
            .json()
            .await
            .expect("og JSON");
        assert_eq!(
            og["data"]["coverUrl"],
            "https://notion.example/signed-cover"
        );
        assert_eq!(og["data"]["coverType"], "external");

        {
            let state = &mut *fake.inner.lock().expect("fake state");
            {
                let page = state
                    .pages
                    .iter_mut()
                    .find(|page| page["id"] == "page-one")
                    .expect("published page");
                page["last_edited_time"] = json!("2026-01-03T03:04:05.000Z");
                page["properties"]["title"]["title"][0]["plain_text"] = json!("Renamed");
                page["properties"]["slug"]["rich_text"][0]["plain_text"] = json!("renamed");
            }
            state.paragraph_text = "Updated body".to_string();
            state.pages.swap(0, 1);
        }
        service
            .enqueue_admin_sync("full", None)
            .await
            .expect("enqueue property sync");
        service.process_due_work().await.expect("property sync");
        let callback = fake
            .inner
            .lock()
            .expect("fake state")
            .callback_requests
            .last()
            .cloned()
            .expect("property callback");
        let changed_page = callback["changes"]
            .as_array()
            .expect("callback changes")
            .iter()
            .find(|change| change["pageId"] == "page-one")
            .expect("page callback change");
        assert_eq!(changed_page["kind"], "properties");
        assert_eq!(changed_page["oldSlug"], "welcome");
        assert_eq!(changed_page["newSlug"], "renamed");
        let updated_document: Value = client
            .get(format!(
                "{}/api/v1/blog/posts/page-one/document",
                public_base
            ))
            .send()
            .await
            .expect("updated document request")
            .json()
            .await
            .expect("updated document JSON");
        assert_eq!(
            updated_document["data"]["blocksById"]["paragraph-one"]["paragraph"]["rich_text"][0]["plain_text"],
            "Updated body"
        );
        let expired_cursor = client
            .get(format!(
                "{}/api/v1/blog/posts?kind=all&limit=1&cursor={}",
                public_base, prior_cursor
            ))
            .send()
            .await
            .expect("expired cursor request");
        assert_eq!(expired_cursor.status().as_u16(), 409);

        {
            let state = &mut *fake.inner.lock().expect("fake state");
            let page = state
                .pages
                .iter_mut()
                .find(|page| page["id"] == "page-one")
                .expect("published page");
            page["archived"] = json!(true);
            page["last_edited_time"] = json!("2026-01-04T03:04:05.000Z");
        }
        service
            .enqueue_admin_sync("full", None)
            .await
            .expect("enqueue unpublish sync");
        service.process_due_work().await.expect("unpublish sync");
        let posts_after_unpublish: Value = client
            .get(format!("{}/api/v1/blog/posts", public_base))
            .send()
            .await
            .expect("post list after unpublish")
            .json()
            .await
            .expect("post list JSON");
        assert!(
            posts_after_unpublish["data"]
                .as_array()
                .expect("posts")
                .is_empty()
        );
        let hidden_og = client
            .get(format!("{}/api/v1/blog/posts/page-one/og", public_base))
            .send()
            .await
            .expect("hidden og request");
        assert_eq!(hidden_og.status().as_u16(), 404);

        public_task.abort();
        fake_task.abort();
    }

    #[tokio::test]
    async fn webhook_signature_is_durable_and_coalesces_page_events() {
        let (base, fake, fake_task) = spawn_fake_upstream().await;
        let (_directory, service) = service_for(&base, Some("webhook-token")).await;
        let event_one = json!({
            "id": "event-one",
            "type": "page.properties_updated",
            "entity": {
                "id": "page-one",
                "parent": {"type": "data_source_id", "data_source_id": "ds"}
            }
        });
        let body_one = serde_json::to_vec(&event_one).expect("event body");
        let invalid = service
            .accept_webhook(&HeaderMap::new(), &body_one)
            .await
            .expect_err("unsigned event rejected");
        assert_eq!(invalid.status, StatusCode::UNAUTHORIZED);
        assert!(!verify_notion_signature(
            &body_one,
            "webhook-token",
            "sha256=bad"
        ));

        let accepted_one = service
            .accept_webhook(&signed_headers(&body_one, "webhook-token"), &body_one)
            .await
            .expect("signed event accepted");
        let duplicate = service
            .accept_webhook(&signed_headers(&body_one, "webhook-token"), &body_one)
            .await
            .expect("duplicate accepted");
        assert!(duplicate.duplicate);

        let event_two = json!({
            "id": "event-two",
            "type": "page.content_updated",
            "entity": {
                "id": "page-one",
                "parent": {"type": "data_source_id", "data_source_id": "ds"}
            }
        });
        let body_two = serde_json::to_vec(&event_two).expect("second event body");
        let accepted_two = service
            .accept_webhook(&signed_headers(&body_two, "webhook-token"), &body_two)
            .await
            .expect("second signed event accepted");
        assert_eq!(accepted_one.job_id, accepted_two.job_id);

        service.process_one_job().await.expect("coalesced page job");
        let processed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM blog_webhook_inbox WHERE status = 'processed'",
        )
        .fetch_one(&service.pool)
        .await
        .expect("processed inbox count");
        assert_eq!(processed, 2);
        let durable_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blog_webhook_inbox")
            .fetch_one(&service.pool)
            .await
            .expect("durable inbox count");
        assert_eq!(durable_count, 2);

        drop(fake);
        fake_task.abort();
    }

    #[tokio::test]
    async fn full_sync_commits_confirmed_negative_removals_before_document_failure() {
        let (base, fake, fake_task) = spawn_fake_upstream().await;
        let (_directory, service) = service_for(&base, Some("webhook-token")).await;
        service.process_due_work().await.expect("initial snapshot");

        {
            let state = &mut *fake.inner.lock().expect("fake state");
            // The source query has authoritatively removed page-one, while
            // page-two needs a new body that the upstream now forbids.
            let mut retained = fixture_page("page-two", "About", "about", "Page");
            retained["last_edited_time"] = json!("2026-02-03T03:04:05.000Z");
            state.pages = vec![retained];
            state.rejected_blocks.insert("page-two".to_string());
        }
        let job_id = service
            .enqueue_admin_sync("full", None)
            .await
            .expect("enqueue failing full sync");
        assert!(service.process_one_job().await.expect("process full job"));

        let status: String = sqlx::query_scalar("SELECT status FROM blog_sync_jobs WHERE id = $1")
            .bind(&job_id)
            .fetch_one(&service.pool)
            .await
            .expect("failed job status");
        assert_eq!(status, "retry");
        assert!(service.post_by_id("page-one").await.is_err());
        assert!(service.post_by_id("page-two").await.is_ok());

        let outboxes: Vec<String> =
            sqlx::query_scalar("SELECT changes_json FROM blog_outbox ORDER BY created_at ASC")
                .fetch_all(&service.pool)
                .await
                .expect("read durable invalidations");
        assert!(outboxes.iter().any(|encoded| {
            serde_json::from_str::<Vec<Value>>(encoded)
                .expect("outbox change JSON")
                .iter()
                .any(|change| {
                    change["pageId"] == "page-one"
                        && change["oldSlug"] == "welcome"
                        && change["newSlug"].is_null()
                        && change["kind"] == "visibility"
                })
        }));
        assert!(
            service
                .snapshot_meta()
                .await
                .expect("snapshot metadata")
                .ready
        );

        // A first synchronization that fails after enumeration may not turn
        // an empty database into a ready public snapshot.
        let (_unready_directory, unready_service) = service_for(&base, Some("webhook-token")).await;
        assert!(unready_service.sync_full_snapshot().await.is_err());
        assert!(
            !unready_service
                .snapshot_meta()
                .await
                .expect("unready snapshot metadata")
                .ready
        );

        drop(fake);
        fake_task.abort();
    }

    #[tokio::test]
    async fn foreign_page_move_runs_authoritative_reconciliation_for_cached_member() {
        let (base, fake, fake_task) = spawn_fake_upstream().await;
        {
            let state = &mut *fake.inner.lock().expect("fake state");
            state.heading_429_remaining = 0;
            state.callback_failures_remaining = 0;
        }
        let (_directory, service) = service_for(&base, Some("webhook-token")).await;
        service.process_due_work().await.expect("initial snapshot");
        {
            let state = &mut *fake.inner.lock().expect("fake state");
            state.pages.retain(|page| page["id"] != "page-one");
        }
        let moved = json!({
            "id": "event-moved-foreign",
            "type": "page.moved",
            "entity": {
                "id": "page-one",
                "parent": {"type": "data_source_id", "data_source_id": "foreign-source"}
            }
        });
        let body = serde_json::to_vec(&moved).expect("moved event body");
        let accepted = service
            .accept_webhook(&signed_headers(&body, "webhook-token"), &body)
            .await
            .expect("accept foreign move event");
        let job_id = accepted.job_id.expect("full reconciliation job");
        let kind: String = sqlx::query_scalar("SELECT kind FROM blog_sync_jobs WHERE id = $1")
            .bind(&job_id)
            .fetch_one(&service.pool)
            .await
            .expect("moved event job kind");
        assert_eq!(kind, "full");
        assert!(
            service
                .process_one_job()
                .await
                .expect("reconcile moved page")
        );
        assert!(service.post_by_id("page-one").await.is_err());
        assert!(service.post_by_id("page-two").await.is_ok());

        drop(fake);
        fake_task.abort();
    }

    #[tokio::test]
    async fn repeated_notion_cursors_retry_and_preserve_the_prior_snapshot() {
        let (base, fake, fake_task) = spawn_fake_upstream().await;
        {
            let state = &mut *fake.inner.lock().expect("fake state");
            state.heading_429_remaining = 0;
            state.callback_failures_remaining = 0;
        }
        let (_directory, service) = service_for(&base, Some("webhook-token")).await;
        service.process_due_work().await.expect("initial snapshot");
        {
            let state = &mut *fake.inner.lock().expect("fake state");
            state.query_cursors.clear();
            state.repeat_query_cursor = true;
        }
        let job_id = service
            .enqueue_admin_sync("full", None)
            .await
            .expect("enqueue repeated cursor job");
        assert!(
            service
                .process_one_job()
                .await
                .expect("process repeated cursor job")
        );
        let status: String = sqlx::query_scalar("SELECT status FROM blog_sync_jobs WHERE id = $1")
            .bind(&job_id)
            .fetch_one(&service.pool)
            .await
            .expect("cursor job status");
        assert_eq!(status, "retry");
        assert!(service.post_by_id("page-one").await.is_ok());
        assert_eq!(
            fake.inner.lock().expect("fake state").query_cursors,
            vec![None, Some("repeated-query-cursor".to_string())]
        );

        {
            let state = &mut *fake.inner.lock().expect("fake state");
            state.repeat_block_cursor_for = Some("page-one".to_string());
        }
        let child_error = service
            .list_all_block_children("page-one")
            .await
            .expect_err("repeated block cursor is rejected");
        assert!(child_error.message.contains("repeated a block-child"));

        {
            let state = &mut *fake.inner.lock().expect("fake state");
            state.repeat_query_cursor = false;
            state.repeat_block_cursor_for = None;
        }
        sqlx::query("UPDATE blog_sync_jobs SET next_attempt_at = 0 WHERE id = $1")
            .bind(&job_id)
            .execute(&service.pool)
            .await
            .expect("make cursor retry due");
        assert!(service.process_one_job().await.expect("recover cursor job"));
        let recovered: String =
            sqlx::query_scalar("SELECT status FROM blog_sync_jobs WHERE id = $1")
                .bind(&job_id)
                .fetch_one(&service.pool)
                .await
                .expect("recovered cursor job status");
        assert_eq!(recovered, "succeeded");

        drop(fake);
        fake_task.abort();
    }

    #[tokio::test]
    async fn enrollment_requires_admin_confirmation_and_is_no_store() {
        let (base, fake, fake_task) = spawn_fake_upstream().await;
        let (_directory, service) = service_for(&base, None).await;
        let (public_base, public_task) = spawn_router(router(Some(Arc::clone(&service)))).await;
        let client = reqwest::Client::new();

        let begin = client
            .post(format!(
                "{}/api/v1/blog/admin/webhook-enrollment",
                public_base
            ))
            .header(header::AUTHORIZATION, "Bearer admin-token")
            .json(&json!({"mode": "begin"}))
            .send()
            .await
            .expect("open enrollment");
        assert_eq!(begin.status().as_u16(), 200);
        assert_eq!(
            begin
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let denied = client
            .get(format!(
                "{}/api/v1/blog/admin/webhook-enrollment",
                public_base
            ))
            .send()
            .await
            .expect("unauthorized enrollment request");
        assert_eq!(denied.status().as_u16(), 403);
        assert_eq!(
            denied
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );

        let verification = client
            .post(format!("{}/api/v1/blog/webhooks/notion", public_base))
            .body(r#"{"verification_token":"pending-token"}"#)
            .send()
            .await
            .expect("unsigned initial verification");
        assert_eq!(verification.status().as_u16(), 200);
        let status: Value = client
            .get(format!(
                "{}/api/v1/blog/admin/webhook-enrollment",
                public_base
            ))
            .header(header::AUTHORIZATION, "Bearer admin-token")
            .send()
            .await
            .expect("read pending enrollment")
            .json()
            .await
            .expect("pending enrollment JSON");
        assert_eq!(status["state"], "pending");
        assert_eq!(status["pendingToken"], "pending-token");

        let confirm = client
            .post(format!(
                "{}/api/v1/blog/admin/webhook-enrollment",
                public_base
            ))
            .header(header::AUTHORIZATION, "Bearer admin-token")
            .json(&json!({"mode": "confirm", "token": "pending-token"}))
            .send()
            .await
            .expect("confirm enrollment");
        assert_eq!(confirm.status().as_u16(), 200);
        assert_eq!(
            service.active_webhook_token().await.expect("active token"),
            Some("pending-token".to_string())
        );
        assert!(
            service
                .update_webhook_enrollment(&WebhookEnrollmentInput {
                    mode: "begin".to_string(),
                    token: None,
                })
                .await
                .is_err()
        );

        public_task.abort();
        drop(fake);
        fake_task.abort();
    }

    #[test]
    fn callback_site_fallback_rejects_only_callback_unsafe_slugs() {
        assert!(callback_change_is_safe(&BlogChange {
            page_id: "page-one".to_string(),
            old_slug: Some("old".to_string()),
            new_slug: Some("new".to_string()),
            kind: "properties".to_string(),
        }));
        assert!(!callback_change_is_safe(&BlogChange {
            page_id: "page-one".to_string(),
            old_slug: Some("legacy/slug".to_string()),
            new_slug: None,
            kind: "visibility".to_string(),
        }));

        let document = normalize_notion_document(
            "page",
            HashMap::from([(
                "page".to_string(),
                vec![json!({"id": "unsupported", "type": "unsupported", "has_children": false})],
            )]),
        );
        assert_eq!(
            document["blocksById"]["unsupported"]["unsupported"]["originalType"],
            "unsupported"
        );
    }

    #[test]
    fn lang_property_and_filter_normalize_zh_and_en() {
        assert_eq!(normalize_post_lang(None), "zh");
        assert_eq!(normalize_post_lang(Some("")), "zh");
        assert_eq!(normalize_post_lang(Some("zh-CN")), "zh");
        assert_eq!(normalize_post_lang(Some("en")), "en");
        assert_eq!(normalize_post_lang(Some("EN-US")), "en");
        assert_eq!(normalize_post_lang(Some("English")), "en");

        let zh_props = json!({
            "lang": {"type": "select", "select": {"name": "zh"}}
        });
        let en_props = json!({
            "lang": {"type": "select", "select": {"name": "en"}}
        });
        let empty_props = json!({});
        assert_eq!(
            read_lang_property(zh_props.as_object().expect("zh object")),
            "zh"
        );
        assert_eq!(
            read_lang_property(en_props.as_object().expect("en object")),
            "en"
        );
        assert_eq!(
            read_lang_property(empty_props.as_object().expect("empty object")),
            "zh"
        );

        assert_eq!(
            PostLangFilter::parse(None, PostLangFilter::All).expect("default all"),
            PostLangFilter::All
        );
        assert_eq!(
            PostLangFilter::parse(Some(&"zh".to_string()), PostLangFilter::All).expect("zh"),
            PostLangFilter::Zh
        );
        assert_eq!(
            PostLangFilter::parse(Some(&"en".to_string()), PostLangFilter::All).expect("en"),
            PostLangFilter::En
        );
        assert!(PostLangFilter::parse(Some(&"fr".to_string()), PostLangFilter::All).is_err());
    }
}
