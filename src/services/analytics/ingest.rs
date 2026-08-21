use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    MarkerRow, PERIOD_ALL, SCOPE_PAGE, SCOPE_SITE, client, day_period, i64_field, online_visitors,
    require_enabled, settings, sql_days_ago, sql_seconds_ago, str_field, today, visitor_salt,
};
use crate::{
    AppContext, Result,
    db::{self, DbValue},
    error::ApiError,
    services::native,
};

const MAX_TITLE_LEN: usize = 200;
const MAX_URL_LEN: usize = 2048;
const MAX_REPORTED_DURATION: i64 = 30 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Event {
    Pageview,
    Heartbeat,
    Leave,
}

impl Event {
    fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.unwrap_or("pageview").to_ascii_lowercase().as_str() {
            "pageview" | "view" | "pv" => Ok(Self::Pageview),
            "heartbeat" | "ping" | "hb" => Ok(Self::Heartbeat),
            "leave" | "unload" | "exit" => Ok(Self::Leave),
            _ => Err(ApiError::validation("Analytics", "event", "invalid")),
        }
    }
}

#[derive(Debug)]
struct Payload {
    event: Event,
    url: Option<String>,
    referrer: Option<String>,
    visitor_id: Option<String>,
    session_id: Option<String>,
    timezone: Option<String>,
    language: Option<String>,
    screen: String,
    title: String,
    duration_seconds: i64,
}

impl Payload {
    fn parse(body: &[u8]) -> Result<Self> {
        let input: Value = if body.is_empty() {
            Value::Object(Default::default())
        } else {
            serde_json::from_slice(body)
                .map_err(|_| ApiError::bad_request("Invalid analytics payload"))?
        };

        let width = i64_field(&input, &["screen_width", "sw"]).unwrap_or(0);
        let height = i64_field(&input, &["screen_height", "sh"]).unwrap_or(0);
        let screen = if width > 0 && height > 0 {
            format!("{}x{}", width.clamp(0, 20_000), height.clamp(0, 20_000))
        } else {
            String::new()
        };

        Ok(Self {
            event: Event::parse(str_field(&input, &["event", "e"]).as_deref())?,
            url: str_field(&input, &["url", "u"]).map(|value| truncate(&value, MAX_URL_LEN)),
            referrer: str_field(&input, &["referrer", "ref", "r"]),
            visitor_id: str_field(&input, &["visitor_id", "vid"]),
            session_id: str_field(&input, &["session_id", "sid"]),
            timezone: str_field(&input, &["timezone", "tz"]),
            language: str_field(&input, &["language", "lang", "l"]),
            screen,
            title: str_field(&input, &["title", "t"])
                .map(|value| truncate(&value, MAX_TITLE_LEN))
                .unwrap_or_default(),
            duration_seconds: i64_field(&input, &["duration", "d"])
                .unwrap_or(0)
                .clamp(0, MAX_REPORTED_DURATION),
        })
    }
}

#[derive(Debug, Deserialize)]
struct SessionStateRow {
    #[serde(default)]
    last_page_key: String,
    #[serde(default)]
    recent_pageview: i64,
}

/// Records one client beacon. See `docs/analytics.md` §5.1 for the payload
/// contract and the shape of the response.
pub async fn collect(
    ctx: &AppContext<'_>,
    headers: &HashMap<String, String>,
    body: &[u8],
) -> Result<Value> {
    require_enabled(ctx)?;
    let payload = Payload::parse(body)?;

    let page_url = payload
        .url
        .clone()
        .or_else(|| client::header(headers, "referer").map(str::to_string))
        .or_else(|| client::header(headers, "referrer").map(str::to_string))
        .ok_or_else(|| ApiError::bad_request("missing page url"))?;

    let (website, normalized_url, page_key) =
        native::resolve_website_for_url(ctx, &page_url).await?;

    let user_agent = client::header(headers, "user-agent");
    let device = client::classify_user_agent(
        user_agent.unwrap_or_default(),
        client::header(headers, "sec-ch-ua-mobile"),
        client::header(headers, "sec-ch-ua-platform"),
    );
    let day = today();

    if device.is_bot {
        record_bot_pageview(ctx, website.id, &day).await?;
        maybe_run_maintenance(ctx).await;
        return Ok(json!({
            "ok": true,
            "counted": false,
            "reason": "bot",
        }));
    }

    let accept_language = client::header(headers, "accept-language");
    let language = normalize_language(payload.language.as_deref().or(accept_language));
    let visitor_key =
        resolve_visitor_key(ctx, headers, &website.key, &payload, user_agent, &language);
    let session_key = resolve_session_key(ctx, &payload, &visitor_key);

    let effective_event = match payload.event {
        Event::Pageview => {
            let repeated = is_repeat_pageview(ctx, website.id, &session_key, &page_key).await?;
            if repeated {
                Event::Heartbeat
            } else {
                Event::Pageview
            }
        }
        other => other,
    };

    let counted = match effective_event {
        Event::Pageview => {
            let geo = client::resolve_geo(
                headers,
                payload.timezone.as_deref(),
                trusts_forwarded_geo(ctx, headers),
            );
            record_pageview(
                ctx,
                &website,
                &page_key,
                &normalized_url,
                &payload,
                &visitor_key,
                &session_key,
                &geo,
                &device,
                &language,
                referrer_host(payload.referrer.as_deref(), &normalized_url),
                &day,
            )
            .await?;
            true
        }
        Event::Heartbeat => {
            touch_session(
                ctx,
                website.id,
                &session_key,
                payload.duration_seconds,
                true,
            )
            .await?;
            false
        }
        Event::Leave => {
            touch_session(
                ctx,
                website.id,
                &session_key,
                payload.duration_seconds,
                false,
            )
            .await?;
            false
        }
    };

    maybe_run_maintenance(ctx).await;

    let mut response = json!({
        "ok": true,
        "counted": counted,
        "visitor_id": visitor_key,
        "session_id": session_key,
        "website_key": website.key,
        "page_key": page_key,
    });

    if effective_event != Event::Leave {
        let online = online_visitors(ctx, website.id).await?;
        if counted {
            let page = page_counters(ctx, website.id, &page_key).await?;
            let site = site_counters(ctx, website.id).await?;
            response["page"] = json!({
                "pageviews": page.pageviews,
                "visitors": page.visitors,
            });
            response["site"] = json!({
                "pageviews": site.pageviews,
                "visitors": site.visitors,
                "online": online,
            });
        } else {
            response["site"] = json!({ "online": online });
        }
        response["online"] = json!(online);
    }

    Ok(response)
}

fn trusts_forwarded_geo(ctx: &AppContext<'_>, headers: &HashMap<String, String>) -> bool {
    let Some(expected) = settings(ctx).ingest_token.as_deref() else {
        return false;
    };
    client::header(headers, "x-atrium-ingest-token").is_some_and(|token| token == expected)
}

fn resolve_visitor_key(
    ctx: &AppContext<'_>,
    headers: &HashMap<String, String>,
    website_key: &str,
    payload: &Payload,
    user_agent: Option<&str>,
    language: &str,
) -> String {
    if settings(ctx).trust_client_id
        && let Some(id) = client::sanitize_client_id(payload.visitor_id.as_deref())
    {
        return id;
    }
    client::derive_visitor_key(
        visitor_salt(ctx),
        website_key,
        client::client_ip(headers),
        user_agent,
        Some(language),
    )
}

fn resolve_session_key(ctx: &AppContext<'_>, payload: &Payload, visitor_key: &str) -> String {
    if settings(ctx).trust_client_id
        && let Some(id) = client::sanitize_client_id(payload.session_id.as_deref())
    {
        return id;
    }
    client::derive_session_key(
        visitor_salt(ctx),
        visitor_key,
        chrono::Utc::now().timestamp(),
    )
}

/// True when this session already reported the same page moments ago. Guards
/// against double-fired beacons and SPA route thrash inflating pageviews.
async fn is_repeat_pageview(
    ctx: &AppContext<'_>,
    website_id: i64,
    session_key: &str,
    page_key: &str,
) -> Result<bool> {
    let dedup_seconds = settings(ctx).pageview_dedup_seconds;
    if dedup_seconds <= 0 {
        return Ok(false);
    }
    let state = db::query_opt::<SessionStateRow>(
        ctx.db,
        "SELECT last_page_key, \
         CASE WHEN last_pageview_at IS NOT NULL AND last_pageview_at >= datetime('now', ?3) \
         THEN 1 ELSE 0 END AS recent_pageview \
         FROM analytics_sessions WHERE website_id = ?1 AND session_key = ?2",
        &[
            DbValue::Integer(website_id),
            DbValue::Text(session_key.to_string()),
            sql_seconds_ago(dedup_seconds),
        ],
    )
    .await?;
    Ok(state.is_some_and(|row| row.recent_pageview == 1 && row.last_page_key == page_key))
}

#[allow(clippy::too_many_arguments)]
async fn record_pageview(
    ctx: &AppContext<'_>,
    website: &native::WebsiteRow,
    page_key: &str,
    normalized_url: &str,
    payload: &Payload,
    visitor_key: &str,
    session_key: &str,
    geo: &client::GeoInfo,
    device: &client::DeviceInfo,
    language: &str,
    referrer_host: String,
    day: &str,
) -> Result<()> {
    let user_id = ctx.user.map(|user| user.id);
    let new_session = upsert_session(
        ctx,
        website.id,
        session_key,
        visitor_key,
        user_id,
        page_key,
        normalized_url,
        payload,
        geo,
        device,
        language,
        &referrer_host,
    )
    .await?;

    let period = day_period(day);
    let new_today = claim_unique(ctx, website.id, SCOPE_SITE, "", &period, visitor_key).await?;
    let new_ever = claim_unique(ctx, website.id, SCOPE_SITE, "", PERIOD_ALL, visitor_key).await?;
    let new_page_today =
        claim_unique(ctx, website.id, SCOPE_PAGE, page_key, &period, visitor_key).await?;
    let new_page_ever = claim_unique(
        ctx,
        website.id,
        SCOPE_PAGE,
        page_key,
        PERIOD_ALL,
        visitor_key,
    )
    .await?;

    let site_visitor = bit(new_today);
    let session_delta = bit(new_session);

    let mut stmts: Vec<(&str, Vec<DbValue>)> = vec![
        (
            "INSERT INTO analytics_site_daily (website_id, day, pageviews, visitors, sessions, bot_pageviews) \
             VALUES (?1, ?2, 1, ?3, ?4, 0) \
             ON CONFLICT(website_id, day) DO UPDATE SET \
             pageviews = pageviews + 1, visitors = visitors + ?3, sessions = sessions + ?4",
            vec![
                DbValue::Integer(website.id),
                DbValue::Text(day.to_string()),
                DbValue::Integer(site_visitor),
                DbValue::Integer(session_delta),
            ],
        ),
        (
            "INSERT INTO analytics_site_totals (website_id, pageviews, visitors, sessions, updated_at) \
             VALUES (?1, 1, ?2, ?3, datetime('now')) \
             ON CONFLICT(website_id) DO UPDATE SET \
             pageviews = pageviews + 1, visitors = visitors + ?2, sessions = sessions + ?3, \
             updated_at = datetime('now')",
            vec![
                DbValue::Integer(website.id),
                DbValue::Integer(bit(new_ever)),
                DbValue::Integer(session_delta),
            ],
        ),
        (
            "INSERT INTO analytics_page_daily (website_id, page_key, day, pageviews, visitors) \
             VALUES (?1, ?2, ?3, 1, ?4) \
             ON CONFLICT(website_id, page_key, day) DO UPDATE SET \
             pageviews = pageviews + 1, visitors = visitors + ?4",
            vec![
                DbValue::Integer(website.id),
                DbValue::Text(page_key.to_string()),
                DbValue::Text(day.to_string()),
                DbValue::Integer(bit(new_page_today)),
            ],
        ),
        (
            "INSERT INTO analytics_page_totals \
             (website_id, page_key, page_url, title, pageviews, visitors, first_seen_at, last_seen_at) \
             VALUES (?1, ?2, ?3, ?4, 1, ?5, datetime('now'), datetime('now')) \
             ON CONFLICT(website_id, page_key) DO UPDATE SET \
             pageviews = pageviews + 1, visitors = visitors + ?5, \
             page_url = excluded.page_url, \
             title = CASE WHEN excluded.title = '' THEN analytics_page_totals.title \
             ELSE excluded.title END, \
             last_seen_at = datetime('now')",
            vec![
                DbValue::Integer(website.id),
                DbValue::Text(page_key.to_string()),
                DbValue::Text(normalized_url.to_string()),
                DbValue::Text(payload.title.clone()),
                DbValue::Integer(bit(new_page_ever)),
            ],
        ),
    ];

    for (dimension, value) in dimension_values(geo, device, language, &referrer_host) {
        stmts.push((
            "INSERT INTO analytics_dimension_daily (website_id, day, dimension, value, pageviews, sessions) \
             VALUES (?1, ?2, ?3, ?4, 1, ?5) \
             ON CONFLICT(website_id, day, dimension, value) DO UPDATE SET \
             pageviews = pageviews + 1, sessions = sessions + ?5",
            vec![
                DbValue::Integer(website.id),
                DbValue::Text(day.to_string()),
                DbValue::Text(dimension.to_string()),
                DbValue::Text(value),
                DbValue::Integer(session_delta),
            ],
        ));
    }

    ctx.db.batch(stmts).await
}

/// Dimension rows for one pageview. Empty values are dropped rather than
/// bucketed as "unknown" so breakdowns stay readable.
fn dimension_values(
    geo: &client::GeoInfo,
    device: &client::DeviceInfo,
    language: &str,
    referrer_host: &str,
) -> Vec<(&'static str, String)> {
    let candidates = [
        ("country", geo.country.clone()),
        ("region", geo.region.clone()),
        ("city", geo.city.clone()),
        ("device", device.device_type.to_string()),
        ("os", device.os.to_string()),
        ("browser", device.browser.to_string()),
        ("referrer", referrer_host.to_string()),
        ("language", language.to_string()),
    ];
    candidates
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn upsert_session(
    ctx: &AppContext<'_>,
    website_id: i64,
    session_key: &str,
    visitor_key: &str,
    user_id: Option<i64>,
    page_key: &str,
    normalized_url: &str,
    payload: &Payload,
    geo: &client::GeoInfo,
    device: &client::DeviceInfo,
    language: &str,
    referrer_host: &str,
) -> Result<bool> {
    let inserted = db::query_opt::<MarkerRow>(
        ctx.db,
        "INSERT INTO analytics_sessions \
         (website_id, session_key, visitor_key, user_id, country, region, city, geo_source, \
          device_type, os, browser, language, screen, referrer_host, entry_page_key, \
          last_page_key, last_page_url, last_page_title, pageviews, engaged_seconds, is_active, \
          started_at, last_seen_at, last_pageview_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, \
          1, 0, 1, datetime('now'), datetime('now'), datetime('now')) \
         ON CONFLICT(website_id, session_key) DO NOTHING \
         RETURNING id",
        &[
            DbValue::Integer(website_id),
            DbValue::Text(session_key.to_string()),
            DbValue::Text(visitor_key.to_string()),
            user_id.map(DbValue::Integer).unwrap_or(DbValue::Null),
            DbValue::Text(geo.country.clone()),
            DbValue::Text(geo.region.clone()),
            DbValue::Text(geo.city.clone()),
            DbValue::Text(geo.source.to_string()),
            DbValue::Text(device.device_type.to_string()),
            DbValue::Text(device.os.to_string()),
            DbValue::Text(device.browser.to_string()),
            DbValue::Text(language.to_string()),
            DbValue::Text(payload.screen.clone()),
            DbValue::Text(referrer_host.to_string()),
            DbValue::Text(page_key.to_string()),
            DbValue::Text(page_key.to_string()),
            DbValue::Text(normalized_url.to_string()),
            DbValue::Text(payload.title.clone()),
        ],
    )
    .await?
    .is_some();

    if inserted {
        return Ok(true);
    }

    ctx.db
        .execute(
            "UPDATE analytics_sessions SET \
             pageviews = pageviews + 1, last_page_key = ?3, last_page_url = ?4, \
             last_page_title = CASE WHEN ?5 = '' THEN last_page_title ELSE ?5 END, \
             user_id = COALESCE(?6, user_id), is_active = 1, \
             last_seen_at = datetime('now'), last_pageview_at = datetime('now') \
             WHERE website_id = ?1 AND session_key = ?2",
            &[
                DbValue::Integer(website_id),
                DbValue::Text(session_key.to_string()),
                DbValue::Text(page_key.to_string()),
                DbValue::Text(normalized_url.to_string()),
                DbValue::Text(payload.title.clone()),
                user_id.map(DbValue::Integer).unwrap_or(DbValue::Null),
            ],
        )
        .await?;
    Ok(false)
}

async fn claim_unique(
    ctx: &AppContext<'_>,
    website_id: i64,
    scope: &str,
    scope_key: &str,
    period: &str,
    visitor_key: &str,
) -> Result<bool> {
    Ok(db::query_opt::<MarkerRow>(
        ctx.db,
        "INSERT INTO analytics_unique_marks \
         (website_id, scope, scope_key, period, visitor_key, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, datetime('now')) \
         ON CONFLICT(website_id, scope, scope_key, period, visitor_key) DO NOTHING \
         RETURNING visitor_key",
        &[
            DbValue::Integer(website_id),
            DbValue::Text(scope.to_string()),
            DbValue::Text(scope_key.to_string()),
            DbValue::Text(period.to_string()),
            DbValue::Text(visitor_key.to_string()),
        ],
    )
    .await?
    .is_some())
}

async fn touch_session(
    ctx: &AppContext<'_>,
    website_id: i64,
    session_key: &str,
    duration_seconds: i64,
    still_active: bool,
) -> Result<()> {
    ctx.db
        .execute(
            "UPDATE analytics_sessions SET last_seen_at = datetime('now'), \
             engaged_seconds = engaged_seconds + ?3, is_active = ?4 \
             WHERE website_id = ?1 AND session_key = ?2",
            &[
                DbValue::Integer(website_id),
                DbValue::Text(session_key.to_string()),
                DbValue::Integer(duration_seconds),
                DbValue::Integer(bit(still_active)),
            ],
        )
        .await?;
    Ok(())
}

async fn record_bot_pageview(ctx: &AppContext<'_>, website_id: i64, day: &str) -> Result<()> {
    ctx.db
        .execute(
            "INSERT INTO analytics_site_daily \
             (website_id, day, pageviews, visitors, sessions, bot_pageviews) \
             VALUES (?1, ?2, 0, 0, 0, 1) \
             ON CONFLICT(website_id, day) DO UPDATE SET bot_pageviews = bot_pageviews + 1",
            &[DbValue::Integer(website_id), DbValue::Text(day.to_string())],
        )
        .await?;
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
struct Counters {
    #[serde(default)]
    pageviews: i64,
    #[serde(default)]
    visitors: i64,
}

async fn page_counters(ctx: &AppContext<'_>, website_id: i64, page_key: &str) -> Result<Counters> {
    Ok(db::query_opt::<Counters>(
        ctx.db,
        "SELECT pageviews, visitors FROM analytics_page_totals \
         WHERE website_id = ?1 AND page_key = ?2",
        &[
            DbValue::Integer(website_id),
            DbValue::Text(page_key.to_string()),
        ],
    )
    .await?
    .unwrap_or_default())
}

async fn site_counters(ctx: &AppContext<'_>, website_id: i64) -> Result<Counters> {
    Ok(db::query_opt::<Counters>(
        ctx.db,
        "SELECT pageviews, visitors FROM analytics_site_totals WHERE website_id = ?1",
        &[DbValue::Integer(website_id)],
    )
    .await?
    .unwrap_or_default())
}

/// Opportunistic retention pass. There is no scheduler in either runtime, so
/// the first request past the interval wins a lock in `analytics_meta` and does
/// the deletes. Failures are swallowed: the next tick retries.
async fn maybe_run_maintenance(ctx: &AppContext<'_>) {
    let settings = settings(ctx);
    if settings.gc_interval_seconds <= 0 {
        return;
    }
    let claimed = db::query_opt::<MarkerRow>(
        ctx.db,
        "INSERT INTO analytics_meta (key, value, updated_at) \
         VALUES ('gc_last_run_at', datetime('now'), datetime('now')) \
         ON CONFLICT(key) DO UPDATE SET value = datetime('now'), updated_at = datetime('now') \
         WHERE analytics_meta.value < datetime('now', ?1) \
         RETURNING value",
        &[sql_seconds_ago(settings.gc_interval_seconds)],
    )
    .await;

    if !matches!(claimed, Ok(Some(_))) {
        return;
    }

    let mark_cutoff = day_period(
        &(chrono::Utc::now() - chrono::Duration::days(settings.mark_retention_days))
            .format("%Y-%m-%d")
            .to_string(),
    );
    let _ = ctx
        .db
        .batch(vec![
            (
                "DELETE FROM analytics_sessions WHERE last_seen_at < datetime('now', ?1)",
                vec![sql_days_ago(settings.session_retention_days)],
            ),
            (
                "DELETE FROM analytics_unique_marks WHERE period LIKE 'd:%' AND period < ?1",
                vec![DbValue::Text(mark_cutoff)],
            ),
        ])
        .await;
}

fn referrer_host(referrer: Option<&str>, page_url: &str) -> String {
    let Some(referrer) = referrer.map(str::trim).filter(|value| !value.is_empty()) else {
        return "direct".to_string();
    };
    let Ok(url) = url::Url::parse(referrer) else {
        return "direct".to_string();
    };
    let Some(host) = url.host_str() else {
        return "direct".to_string();
    };
    let host = host.to_ascii_lowercase();
    // Internal navigation is not a traffic source.
    let same_site = url::Url::parse(page_url)
        .ok()
        .and_then(|page| page.host_str().map(|value| value.to_ascii_lowercase()))
        .is_some_and(|page_host| page_host == host);
    if same_site {
        "internal".to_string()
    } else {
        host
    }
}

fn normalize_language(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    // Accept-Language can be "zh-CN,zh;q=0.9,en;q=0.8"; keep the top choice.
    let primary = raw
        .split(',')
        .next()
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    if primary.is_empty() || primary == "*" || primary.len() > 20 {
        return String::new();
    }
    if !primary
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return String::new();
    }
    primary.to_ascii_lowercase()
}

fn truncate(value: &str, max_len: usize) -> String {
    value.chars().take(max_len).collect()
}

fn bit(flag: bool) -> i64 {
    if flag { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_parsing_accepts_aliases_and_rejects_unknown() {
        assert_eq!(Event::parse(None).unwrap(), Event::Pageview);
        assert_eq!(Event::parse(Some("PV")).unwrap(), Event::Pageview);
        assert_eq!(Event::parse(Some("ping")).unwrap(), Event::Heartbeat);
        assert_eq!(Event::parse(Some("unload")).unwrap(), Event::Leave);
        assert_eq!(Event::parse(Some("nope")).unwrap_err().status, 422);
    }

    #[test]
    fn payload_parsing_normalizes_screen_title_and_duration() {
        let payload = Payload::parse(
            br#"{"e":"pageview","u":"https://blog.example.com/a","sw":1920,"sh":1080,
                 "t":"Hello","d":99999,"vid":"visitor-1234","tz":"Asia/Shanghai"}"#,
        )
        .expect("payload");

        assert_eq!(payload.event, Event::Pageview);
        assert_eq!(payload.screen, "1920x1080");
        assert_eq!(payload.title, "Hello");
        assert_eq!(payload.duration_seconds, MAX_REPORTED_DURATION);
        assert_eq!(payload.visitor_id.as_deref(), Some("visitor-1234"));
        assert_eq!(payload.timezone.as_deref(), Some("Asia/Shanghai"));

        let empty = Payload::parse(b"").expect("empty payload defaults to pageview");
        assert_eq!(empty.event, Event::Pageview);
        assert_eq!(empty.screen, "");
        assert_eq!(empty.duration_seconds, 0);

        assert_eq!(Payload::parse(b"not json").unwrap_err().status, 400);
    }

    #[test]
    fn screen_is_dropped_when_either_dimension_is_missing() {
        let partial = Payload::parse(br#"{"sw":1920}"#).expect("payload");
        assert_eq!(partial.screen, "");
    }

    #[test]
    fn referrer_host_separates_direct_internal_and_external() {
        let page = "https://blog.example.com/posts/a";
        assert_eq!(referrer_host(None, page), "direct");
        assert_eq!(referrer_host(Some("   "), page), "direct");
        assert_eq!(referrer_host(Some("not a url"), page), "direct");
        assert_eq!(
            referrer_host(Some("https://blog.example.com/posts/b"), page),
            "internal"
        );
        assert_eq!(
            referrer_host(Some("https://News.YCombinator.com/"), page),
            "news.ycombinator.com"
        );
    }

    #[test]
    fn language_keeps_the_top_accept_language_choice() {
        assert_eq!(normalize_language(Some("zh-CN,zh;q=0.9,en;q=0.8")), "zh-cn");
        assert_eq!(normalize_language(Some("en-US")), "en-us");
        assert_eq!(normalize_language(Some("*")), "");
        assert_eq!(normalize_language(Some("bad lang")), "");
        assert_eq!(normalize_language(None), "");
    }

    #[test]
    fn dimension_values_skip_empty_slots() {
        let geo = client::GeoInfo {
            country: "CN".to_string(),
            region: String::new(),
            city: "Shanghai".to_string(),
            source: "timezone",
        };
        let device = client::DeviceInfo {
            device_type: "mobile",
            os: "iOS",
            browser: "Safari",
            is_bot: false,
        };

        let values = dimension_values(&geo, &device, "", "direct");
        let names: Vec<&str> = values.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            vec!["country", "city", "device", "os", "browser", "referrer"]
        );
    }

    #[test]
    fn truncate_counts_characters_not_bytes() {
        assert_eq!(truncate("中文标题很长", 3), "中文标");
        assert_eq!(truncate("short", 100), "short");
    }
}

#[cfg(all(test, feature = "server"))]
mod sqlite_tests {
    use std::collections::HashMap;

    use async_trait::async_trait;
    use bytes::Bytes;

    use super::*;
    use crate::{
        AppContext,
        auth::{HttpClient, UpstreamResponse},
        db::{Database, DbValue},
        error::ApiError,
        platform::server::sqlite::SqliteDatabase,
        types::GitHubApiUser,
    };

    struct NoopHttp;

    #[async_trait]
    impl HttpClient for NoopHttp {
        async fn get_github_user(&self, _token: &str) -> crate::Result<GitHubApiUser> {
            Err(ApiError::internal("not used"))
        }

        async fn get_jwks(&self, _url: &str) -> crate::Result<UpstreamResponse> {
            Err(ApiError::internal("not used"))
        }

        async fn post_utterances_token(
            &self,
            _body: &[u8],
            _headers: &HashMap<String, String>,
        ) -> crate::Result<UpstreamResponse> {
            Ok(UpstreamResponse {
                status: 200,
                headers: Vec::new(),
                body: Bytes::new(),
            })
        }
    }

    async fn make_db() -> (tempfile::TempPath, SqliteDatabase) {
        let db_file = tempfile::NamedTempFile::new()
            .expect("temp file")
            .into_temp_path();
        let db_url = format!("sqlite://{}", db_file.to_string_lossy().replace('\\', "/"));
        let db = SqliteDatabase::connect_and_migrate(&db_url)
            .await
            .expect("connect db");
        (db_file, db)
    }

    async fn seed_website(db: &SqliteDatabase) -> i64 {
        #[derive(serde::Deserialize)]
        struct IdRow {
            id: i64,
        }
        let website = db::query_opt::<IdRow>(
            db,
            "INSERT INTO websites (key, name, created_at, updated_at) \
             VALUES ('blog', 'Blog', datetime('now'), datetime('now')) \
             RETURNING id",
            &[],
        )
        .await
        .expect("insert website")
        .expect("website id");
        db.execute(
            "INSERT INTO website_origins (website_id, origin, created_at) \
             VALUES (?1, 'https://blog.example.com', datetime('now'))",
            &[DbValue::Integer(website.id)],
        )
        .await
        .expect("insert origin");
        website.id
    }

    fn context<'a>(
        db: &'a SqliteDatabase,
        http: &'a NoopHttp,
        secret: &'a [u8],
        settings: &'a super::super::AnalyticsSettings,
    ) -> AppContext<'a> {
        AppContext {
            db,
            http,
            comment_cache: None,
            base_url: "http://localhost",
            user: None,
            jwt_secret: secret,
            analytics: settings,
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
        }
    }

    async fn count(db: &SqliteDatabase, sql: &str, params: &[DbValue]) -> i64 {
        #[derive(serde::Deserialize)]
        struct CountRow {
            total: i64,
        }
        db::query_opt::<CountRow>(db, sql, params)
            .await
            .expect("count")
            .map(|row| row.total)
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn maintenance_deletes_expired_sessions_and_day_marks_only() {
        let (_file, db) = make_db().await;
        let website_id = seed_website(&db).await;
        let http = NoopHttp;
        let secret = b"test-jwt-secret-at-least-32-bytes!!";
        let settings = super::super::AnalyticsSettings {
            session_retention_days: 30,
            mark_retention_days: 90,
            gc_interval_seconds: 60,
            ..super::super::AnalyticsSettings::default()
        };
        let ctx = context(&db, &http, secret, &settings);

        db.execute(
            "INSERT INTO analytics_sessions \
             (website_id, session_key, visitor_key, last_seen_at, started_at) \
             VALUES (?1, 'old-session', 'old-visitor', datetime('now', '-40 days'), datetime('now', '-40 days'))",
            &[DbValue::Integer(website_id)],
        )
        .await
        .expect("seed old session");
        db.execute(
            "INSERT INTO analytics_sessions \
             (website_id, session_key, visitor_key, last_seen_at, started_at) \
             VALUES (?1, 'fresh-session', 'fresh-visitor', datetime('now'), datetime('now'))",
            &[DbValue::Integer(website_id)],
        )
        .await
        .expect("seed fresh session");
        db.execute(
            "INSERT INTO analytics_unique_marks \
             (website_id, scope, scope_key, period, visitor_key, created_at) \
             VALUES (?1, 'site', '', 'd:2020-01-01', 'old-visitor', datetime('now', '-400 days'))",
            &[DbValue::Integer(website_id)],
        )
        .await
        .expect("seed old mark");
        db.execute(
            "INSERT INTO analytics_unique_marks \
             (website_id, scope, scope_key, period, visitor_key, created_at) \
             VALUES (?1, 'site', '', ?2, 'fresh-visitor', datetime('now'))",
            &[
                DbValue::Integer(website_id),
                DbValue::Text(format!("d:{}", super::super::today())),
            ],
        )
        .await
        .expect("seed today mark");
        db.execute(
            "INSERT INTO analytics_unique_marks \
             (website_id, scope, scope_key, period, visitor_key, created_at) \
             VALUES (?1, 'site', '', 'all', 'lifetime-visitor', datetime('now', '-400 days'))",
            &[DbValue::Integer(website_id)],
        )
        .await
        .expect("seed all-time mark");

        maybe_run_maintenance(&ctx).await;

        let sessions = count(
            &db,
            "SELECT COUNT(*) AS total FROM analytics_sessions WHERE website_id = ?1",
            &[DbValue::Integer(website_id)],
        )
        .await;
        let old_sessions = count(
            &db,
            "SELECT COUNT(*) AS total FROM analytics_sessions WHERE session_key = 'old-session'",
            &[],
        )
        .await;
        let fresh_sessions = count(
            &db,
            "SELECT COUNT(*) AS total FROM analytics_sessions WHERE session_key = 'fresh-session'",
            &[],
        )
        .await;
        let old_marks = count(
            &db,
            "SELECT COUNT(*) AS total FROM analytics_unique_marks WHERE period = 'd:2020-01-01'",
            &[],
        )
        .await;
        let today_marks = count(
            &db,
            "SELECT COUNT(*) AS total FROM analytics_unique_marks WHERE period = ?1",
            &[DbValue::Text(format!("d:{}", super::super::today()))],
        )
        .await;
        let all_marks = count(
            &db,
            "SELECT COUNT(*) AS total FROM analytics_unique_marks WHERE period = 'all'",
            &[],
        )
        .await;

        assert_eq!(sessions, 1);
        assert_eq!(old_sessions, 0);
        assert_eq!(fresh_sessions, 1);
        assert_eq!(old_marks, 0);
        assert_eq!(today_marks, 1);
        assert_eq!(all_marks, 1);
    }

    #[tokio::test]
    async fn maintenance_is_skipped_when_disabled_or_when_the_lock_is_held() {
        let (_file, db) = make_db().await;
        let website_id = seed_website(&db).await;
        let http = NoopHttp;
        let secret = b"test-jwt-secret-at-least-32-bytes!!";

        db.execute(
            "INSERT INTO analytics_sessions \
             (website_id, session_key, visitor_key, last_seen_at, started_at) \
             VALUES (?1, 'old-session', 'old-visitor', datetime('now', '-40 days'), datetime('now', '-40 days'))",
            &[DbValue::Integer(website_id)],
        )
        .await
        .expect("seed session");

        let disabled = super::super::AnalyticsSettings {
            session_retention_days: 30,
            gc_interval_seconds: 0,
            ..super::super::AnalyticsSettings::default()
        };
        maybe_run_maintenance(&context(&db, &http, secret, &disabled)).await;
        assert_eq!(
            count(&db, "SELECT COUNT(*) AS total FROM analytics_sessions", &[]).await,
            1,
            "gc_interval_seconds = 0 must not delete anything"
        );

        let settings = super::super::AnalyticsSettings {
            session_retention_days: 30,
            gc_interval_seconds: 3600,
            ..super::super::AnalyticsSettings::default()
        };
        maybe_run_maintenance(&context(&db, &http, secret, &settings)).await;
        assert_eq!(
            count(&db, "SELECT COUNT(*) AS total FROM analytics_sessions", &[]).await,
            0,
            "first maintenance pass should claim the lock and delete"
        );

        db.execute(
            "INSERT INTO analytics_sessions \
             (website_id, session_key, visitor_key, last_seen_at, started_at) \
             VALUES (?1, 'another-old', 'old-visitor', datetime('now', '-40 days'), datetime('now', '-40 days'))",
            &[DbValue::Integer(website_id)],
        )
        .await
        .expect("seed another expired session");
        maybe_run_maintenance(&context(&db, &http, secret, &settings)).await;
        assert_eq!(
            count(&db, "SELECT COUNT(*) AS total FROM analytics_sessions", &[]).await,
            1,
            "a second pass inside the interval must not run again"
        );
    }

    #[tokio::test]
    async fn collect_trusts_forwarded_geo_only_with_the_ingest_token() {
        let (_file, db) = make_db().await;
        seed_website(&db).await;
        let http = NoopHttp;
        let secret = b"test-jwt-secret-at-least-32-bytes!!";
        let settings = super::super::AnalyticsSettings {
            ingest_token: Some("ingest-secret".to_string()),
            gc_interval_seconds: 0,
            ..super::super::AnalyticsSettings::default()
        };
        let ctx = context(&db, &http, secret, &settings);
        let body = br#"{"e":"pageview","u":"https://blog.example.com/hello","vid":"visitor-geo-aaaa","sid":"session-geo-aaaa","tz":"Asia/Shanghai"}"#;

        let mut untrusted = HashMap::new();
        untrusted.insert(
            "user-agent".to_string(),
            "Mozilla/5.0 Chrome/128".to_string(),
        );
        untrusted.insert("x-atrium-geo-country".to_string(), "JP".to_string());
        collect(&ctx, &untrusted, body)
            .await
            .expect("collect without token");

        #[derive(serde::Deserialize)]
        struct GeoRow {
            country: String,
            geo_source: String,
        }
        let untrusted_row = db::query_opt::<GeoRow>(
            &db,
            "SELECT country, geo_source FROM analytics_sessions WHERE session_key = 'session-geo-aaaa'",
            &[],
        )
        .await
        .expect("query")
        .expect("session");
        assert_eq!(untrusted_row.country, "CN");
        assert_eq!(untrusted_row.geo_source, "timezone");

        let mut trusted = untrusted;
        trusted.insert(
            "x-atrium-ingest-token".to_string(),
            "ingest-secret".to_string(),
        );
        let trusted_body = br#"{"e":"pageview","u":"https://blog.example.com/hello","vid":"visitor-geo-bbbb","sid":"session-geo-bbbb","tz":"Asia/Shanghai"}"#;
        collect(&ctx, &trusted, trusted_body)
            .await
            .expect("collect with token");
        let trusted_row = db::query_opt::<GeoRow>(
            &db,
            "SELECT country, geo_source FROM analytics_sessions WHERE session_key = 'session-geo-bbbb'",
            &[],
        )
        .await
        .expect("query")
        .expect("session");
        assert_eq!(trusted_row.country, "JP");
        assert_eq!(trusted_row.geo_source, "forwarded");
    }

    #[tokio::test]
    async fn collect_returns_not_found_when_analytics_is_disabled() {
        let (_file, db) = make_db().await;
        seed_website(&db).await;
        let http = NoopHttp;
        let secret = b"test-jwt-secret-at-least-32-bytes!!";
        let settings = super::super::AnalyticsSettings {
            enabled: false,
            ..super::super::AnalyticsSettings::default()
        };
        let ctx = context(&db, &http, secret, &settings);
        let err = collect(&ctx, &HashMap::new(), b"{}")
            .await
            .expect_err("disabled");
        assert_eq!(err.status, 404);
    }
}
