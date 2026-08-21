use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    PERIOD_ALL, SCOPE_PAGE, SCOPE_SITE, client, day_period, days_ago, limit_param, online_visitors,
    require_enabled, scalar, settings, sql_seconds_ago, today,
};
use crate::{
    AppContext, Result,
    db::{self, DbValue},
    error::ApiError,
    services::native,
};

const EARLIEST_DAY: &str = "0000-01-01";
const MAX_FILLED_DAYS: i64 = 400;
const REALTIME_BREAKDOWN_LIMIT: i64 = 20;

/// Inclusive day range, both bounds formatted as `YYYY-MM-DD`.
#[derive(Debug, Clone)]
struct DayRange {
    from: String,
    to: String,
    all_time: bool,
}

impl DayRange {
    fn parse(query: &HashMap<String, String>) -> Result<Self> {
        let to = match query.get("to") {
            Some(raw) => valid_day(raw)?,
            None => today(),
        };

        if let Some(raw) = query.get("from") {
            let from = valid_day(raw)?;
            if from > to {
                return Err(ApiError::validation("Analytics", "from", "invalid"));
            }
            return Ok(Self {
                from,
                to,
                all_time: false,
            });
        }

        let range = query.get("range").map(String::as_str).unwrap_or("7d");
        if range == "all" {
            return Ok(Self {
                from: EARLIEST_DAY.to_string(),
                to,
                all_time: true,
            });
        }
        let days = match range {
            "today" => 1,
            other => other
                .strip_suffix('d')
                .and_then(|value| value.parse::<i64>().ok())
                .filter(|days| (1..=3650).contains(days))
                .ok_or_else(|| ApiError::validation("Analytics", "range", "invalid"))?,
        };

        Ok(Self {
            from: days_ago(days - 1),
            to,
            all_time: false,
        })
    }

    fn day_params(&self) -> [DbValue; 2] {
        [
            DbValue::Text(self.from.clone()),
            DbValue::Text(self.to.clone()),
        ]
    }

    fn period_params(&self) -> [DbValue; 2] {
        [
            DbValue::Text(day_period(&self.from)),
            DbValue::Text(day_period(&self.to)),
        ]
    }

    /// Session timestamps are `YYYY-MM-DD HH:MM:SS`, so the upper bound needs a
    /// time component to include the whole final day.
    fn timestamp_params(&self) -> [DbValue; 2] {
        [
            DbValue::Text(self.from.clone()),
            DbValue::Text(format!("{} 23:59:59", self.to)),
        ]
    }

    fn to_json(&self) -> Value {
        json!({
            "from": if self.all_time { Value::Null } else { Value::String(self.from.clone()) },
            "to": self.to,
            "all_time": self.all_time,
        })
    }
}

fn valid_day(raw: &str) -> Result<String> {
    let value = raw.trim();
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| ApiError::validation("Analytics", "date", "invalid"))?;
    Ok(value.to_string())
}

#[derive(Debug, Default, Deserialize)]
struct SiteTotalsRow {
    #[serde(default)]
    pageviews: i64,
    #[serde(default)]
    visitors: i64,
    #[serde(default)]
    sessions: i64,
}

#[derive(Debug, Default, Deserialize)]
struct PageTotalsRow {
    #[serde(default)]
    pageviews: i64,
    #[serde(default)]
    visitors: i64,
    #[serde(default)]
    title: String,
}

#[derive(Debug, Default, Deserialize)]
struct RangeTotalsRow {
    #[serde(default)]
    pageviews: i64,
    #[serde(default)]
    sessions: i64,
    #[serde(default)]
    bot_pageviews: i64,
}

#[derive(Debug, Default, Deserialize)]
struct EngagementRow {
    #[serde(default)]
    sessions: i64,
    #[serde(default)]
    engaged_seconds: i64,
    #[serde(default)]
    bounced: i64,
}

#[derive(Debug, Deserialize)]
struct DailyRow {
    day: String,
    #[serde(default)]
    pageviews: i64,
    #[serde(default)]
    visitors: i64,
    #[serde(default)]
    sessions: i64,
    #[serde(default)]
    bot_pageviews: i64,
}

#[derive(Debug, Deserialize)]
struct BucketRow {
    bucket: String,
    #[serde(default)]
    pageviews: i64,
    #[serde(default)]
    sessions: i64,
    #[serde(default)]
    bot_pageviews: i64,
}

#[derive(Debug, Deserialize)]
struct BucketVisitorsRow {
    bucket: String,
    #[serde(default)]
    visitors: i64,
}

#[derive(Debug, Deserialize)]
struct DimensionRow {
    value: String,
    #[serde(default)]
    pageviews: i64,
    #[serde(default)]
    sessions: i64,
}

#[derive(Debug, Deserialize)]
struct PageRankRow {
    page_key: String,
    #[serde(default)]
    pageviews: i64,
    #[serde(default)]
    page_url: String,
    #[serde(default)]
    title: String,
}

#[derive(Debug, Deserialize)]
struct PageVisitorsRow {
    page_key: String,
    #[serde(default)]
    visitors: i64,
}

#[derive(Debug, Deserialize)]
struct RealtimeRow {
    #[serde(default)]
    value: String,
    #[serde(default)]
    visitors: i64,
}

/// Public per-page counters, resolved from the `Referer` like the comment
/// endpoints. Only page counts, site counts and the live visitor count are
/// exposed here; everything else needs website admin rights.
pub async fn current_metrics(ctx: &AppContext<'_>, referer: Option<&str>) -> Result<Value> {
    require_enabled(ctx)?;
    let referer = referer.ok_or_else(|| ApiError::bad_request("missing Referer header"))?;
    let (website, normalized_url, page_key) = native::resolve_website_for_url(ctx, referer).await?;

    let page = db::query_opt::<PageTotalsRow>(
        ctx.db,
        "SELECT pageviews, visitors, title FROM analytics_page_totals \
         WHERE website_id = ?1 AND page_key = ?2",
        &[
            DbValue::Integer(website.id),
            DbValue::Text(page_key.clone()),
        ],
    )
    .await?
    .unwrap_or_default();
    let site = site_totals(ctx, website.id).await?;
    let online = online_visitors(ctx, website.id).await?;

    Ok(json!({
        "website_key": website.key,
        "page": {
            "key": page_key,
            "url": normalized_url,
            "title": page.title,
            "pageviews": page.pageviews,
            "visitors": page.visitors,
        },
        "site": {
            "pageviews": site.pageviews,
            "visitors": site.visitors,
            "sessions": site.sessions,
        },
        "online": online,
    }))
}

pub async fn overview(
    ctx: &AppContext<'_>,
    website_key: &str,
    query: &HashMap<String, String>,
) -> Result<Value> {
    require_enabled(ctx)?;
    let website = native::require_website_admin_or_super(ctx, website_key).await?;
    let range = DayRange::parse(query)?;

    let totals = range_totals(ctx, website.id, &range).await?;
    let visitors = range_visitors(ctx, website.id, &range).await?;
    let engagement = engagement(ctx, website.id, &range).await?;
    let all_time = site_totals(ctx, website.id).await?;

    Ok(json!({
        "website_key": website.key,
        "range": range.to_json(),
        "totals": {
            "pageviews": totals.pageviews,
            "visitors": visitors,
            "sessions": totals.sessions,
            "bot_pageviews": totals.bot_pageviews,
            "views_per_visitor": ratio(totals.pageviews, visitors),
            "avg_engaged_seconds": ratio(engagement.engaged_seconds, engagement.sessions),
            "bounce_rate": ratio(engagement.bounced * 100, engagement.sessions),
        },
        "all_time": {
            "pageviews": all_time.pageviews,
            "visitors": all_time.visitors,
            "sessions": all_time.sessions,
        },
        "online": realtime_totals(ctx, website.id).await?,
        "timeseries": daily_series(ctx, website.id, &range).await?,
        "top_pages": page_breakdown(ctx, website.id, &range, limit_param(query, 10)).await?,
        "countries": dimension_breakdown(ctx, website.id, &range, "country", 10).await?,
        "devices": dimension_breakdown(ctx, website.id, &range, "device", 10).await?,
        "operating_systems": dimension_breakdown(ctx, website.id, &range, "os", 10).await?,
        "browsers": dimension_breakdown(ctx, website.id, &range, "browser", 10).await?,
        "referrers": dimension_breakdown(ctx, website.id, &range, "referrer", 10).await?,
    }))
}

pub async fn timeseries(
    ctx: &AppContext<'_>,
    website_key: &str,
    query: &HashMap<String, String>,
) -> Result<Value> {
    require_enabled(ctx)?;
    let website = native::require_website_admin_or_super(ctx, website_key).await?;
    let range = DayRange::parse(query)?;
    let interval = query.get("interval").map(String::as_str).unwrap_or("day");

    let data = match interval {
        "day" => daily_series(ctx, website.id, &range).await?,
        "month" => monthly_series(ctx, website.id, &range).await?,
        _ => return Err(ApiError::validation("Analytics", "interval", "invalid")),
    };

    Ok(json!({
        "website_key": website.key,
        "range": range.to_json(),
        "interval": interval,
        "data": data,
    }))
}

pub async fn breakdown(
    ctx: &AppContext<'_>,
    website_key: &str,
    query: &HashMap<String, String>,
) -> Result<Value> {
    require_enabled(ctx)?;
    let website = native::require_website_admin_or_super(ctx, website_key).await?;
    let range = DayRange::parse(query)?;
    let limit = limit_param(query, 20);
    let dimension = query
        .get("dimension")
        .map(String::as_str)
        .unwrap_or("country");

    let data = if dimension == SCOPE_PAGE {
        page_breakdown(ctx, website.id, &range, limit).await?
    } else if super::DIMENSIONS.contains(&dimension) {
        dimension_breakdown(ctx, website.id, &range, dimension, limit).await?
    } else {
        return Err(ApiError::validation("Analytics", "dimension", "invalid"));
    };

    Ok(json!({
        "website_key": website.key,
        "range": range.to_json(),
        "dimension": dimension,
        "data": data,
    }))
}

pub async fn realtime(
    ctx: &AppContext<'_>,
    website_key: &str,
    query: &HashMap<String, String>,
) -> Result<Value> {
    require_enabled(ctx)?;
    let website = native::require_website_admin_or_super(ctx, website_key).await?;
    let window = query
        .get("window")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(settings(ctx).presence_window_seconds)
        .clamp(30, 3600);

    Ok(json!({
        "website_key": website.key,
        "window_seconds": window,
        "totals": presence_totals(ctx, website.id, window).await?,
        "countries": presence_breakdown(ctx, website.id, window, "country").await?,
        "devices": presence_breakdown(ctx, website.id, window, "device_type").await?,
        "pages": presence_pages(ctx, website.id, window).await?,
    }))
}

async fn site_totals(ctx: &AppContext<'_>, website_id: i64) -> Result<SiteTotalsRow> {
    Ok(db::query_opt::<SiteTotalsRow>(
        ctx.db,
        "SELECT pageviews, visitors, sessions FROM analytics_site_totals WHERE website_id = ?1",
        &[DbValue::Integer(website_id)],
    )
    .await?
    .unwrap_or_default())
}

async fn range_totals(
    ctx: &AppContext<'_>,
    website_id: i64,
    range: &DayRange,
) -> Result<RangeTotalsRow> {
    let [from, to] = range.day_params();
    Ok(db::query_opt::<RangeTotalsRow>(
        ctx.db,
        "SELECT COALESCE(SUM(pageviews), 0) AS pageviews, \
         COALESCE(SUM(sessions), 0) AS sessions, \
         COALESCE(SUM(bot_pageviews), 0) AS bot_pageviews \
         FROM analytics_site_daily WHERE website_id = ?1 AND day >= ?2 AND day <= ?3",
        &[DbValue::Integer(website_id), from, to],
    )
    .await?
    .unwrap_or_default())
}

/// Exact unique visitors for the range. Summing daily visitor counts would
/// double-count returning visitors, so this counts distinct dedup marks instead.
async fn range_visitors(ctx: &AppContext<'_>, website_id: i64, range: &DayRange) -> Result<i64> {
    if range.all_time {
        return Ok(site_totals(ctx, website_id).await?.visitors);
    }
    let [from, to] = range.period_params();
    scalar(
        ctx,
        "SELECT COUNT(DISTINCT visitor_key) AS total FROM analytics_unique_marks \
         WHERE website_id = ?1 AND scope = ?2 AND scope_key = '' AND period >= ?3 AND period <= ?4",
        &[
            DbValue::Integer(website_id),
            DbValue::Text(SCOPE_SITE.to_string()),
            from,
            to,
        ],
    )
    .await
}

async fn engagement(
    ctx: &AppContext<'_>,
    website_id: i64,
    range: &DayRange,
) -> Result<EngagementRow> {
    let [from, to] = range.timestamp_params();
    Ok(db::query_opt::<EngagementRow>(
        ctx.db,
        "SELECT COUNT(*) AS sessions, \
         COALESCE(SUM(engaged_seconds), 0) AS engaged_seconds, \
         COALESCE(SUM(CASE WHEN pageviews <= 1 THEN 1 ELSE 0 END), 0) AS bounced \
         FROM analytics_sessions \
         WHERE website_id = ?1 AND started_at >= ?2 AND started_at <= ?3",
        &[DbValue::Integer(website_id), from, to],
    )
    .await?
    .unwrap_or_default())
}

async fn realtime_totals(ctx: &AppContext<'_>, website_id: i64) -> Result<Value> {
    presence_totals(ctx, website_id, settings(ctx).presence_window_seconds).await
}

async fn presence_totals(ctx: &AppContext<'_>, website_id: i64, window: i64) -> Result<Value> {
    #[derive(Debug, Default, Deserialize)]
    struct PresenceRow {
        #[serde(default)]
        visitors: i64,
        #[serde(default)]
        sessions: i64,
    }
    let row = db::query_opt::<PresenceRow>(
        ctx.db,
        "SELECT COUNT(DISTINCT visitor_key) AS visitors, COUNT(*) AS sessions \
         FROM analytics_sessions \
         WHERE website_id = ?1 AND is_active = 1 AND last_seen_at >= datetime('now', ?2)",
        &[DbValue::Integer(website_id), sql_seconds_ago(window)],
    )
    .await?
    .unwrap_or_default();
    Ok(json!({ "visitors": row.visitors, "sessions": row.sessions }))
}

async fn presence_breakdown(
    ctx: &AppContext<'_>,
    website_id: i64,
    window: i64,
    column: &str,
) -> Result<Value> {
    // `column` is chosen from a fixed set by the caller, never from user input.
    let sql = format!(
        "SELECT {column} AS value, COUNT(DISTINCT visitor_key) AS visitors \
         FROM analytics_sessions \
         WHERE website_id = ?1 AND is_active = 1 AND last_seen_at >= datetime('now', ?2) \
         GROUP BY {column} ORDER BY visitors DESC, value ASC LIMIT ?3"
    );
    let rows = db::query_all::<RealtimeRow>(
        ctx.db,
        &sql,
        &[
            DbValue::Integer(website_id),
            sql_seconds_ago(window),
            DbValue::Integer(REALTIME_BREAKDOWN_LIMIT),
        ],
    )
    .await?;
    Ok(Value::Array(
        rows.into_iter()
            .map(|row| json!({ "value": row.value, "visitors": row.visitors }))
            .collect(),
    ))
}

async fn presence_pages(ctx: &AppContext<'_>, website_id: i64, window: i64) -> Result<Value> {
    #[derive(Debug, Deserialize)]
    struct Row {
        #[serde(default)]
        page_key: String,
        #[serde(default)]
        page_url: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        visitors: i64,
    }
    let rows = db::query_all::<Row>(
        ctx.db,
        "SELECT last_page_key AS page_key, MAX(last_page_url) AS page_url, \
         MAX(last_page_title) AS title, COUNT(DISTINCT visitor_key) AS visitors \
         FROM analytics_sessions \
         WHERE website_id = ?1 AND is_active = 1 AND last_seen_at >= datetime('now', ?2) \
         GROUP BY last_page_key ORDER BY visitors DESC, page_key ASC LIMIT ?3",
        &[
            DbValue::Integer(website_id),
            sql_seconds_ago(window),
            DbValue::Integer(REALTIME_BREAKDOWN_LIMIT),
        ],
    )
    .await?;
    Ok(Value::Array(
        rows.into_iter()
            .map(|row| {
                json!({
                    "page_key": row.page_key,
                    "url": row.page_url,
                    "title": row.title,
                    "visitors": row.visitors,
                })
            })
            .collect(),
    ))
}

async fn daily_series(ctx: &AppContext<'_>, website_id: i64, range: &DayRange) -> Result<Value> {
    let [from, to] = range.day_params();
    let rows = db::query_all::<DailyRow>(
        ctx.db,
        "SELECT day, pageviews, visitors, sessions, bot_pageviews FROM analytics_site_daily \
         WHERE website_id = ?1 AND day >= ?2 AND day <= ?3 ORDER BY day ASC",
        &[DbValue::Integer(website_id), from, to],
    )
    .await?;

    let mut by_day: HashMap<String, DailyRow> =
        rows.into_iter().map(|row| (row.day.clone(), row)).collect();
    let days = fill_days(range, &by_day);

    Ok(Value::Array(
        days.into_iter()
            .map(|day| {
                let row = by_day.remove(&day);
                json!({
                    "day": day,
                    "pageviews": row.as_ref().map(|r| r.pageviews).unwrap_or(0),
                    "visitors": row.as_ref().map(|r| r.visitors).unwrap_or(0),
                    "sessions": row.as_ref().map(|r| r.sessions).unwrap_or(0),
                    "bot_pageviews": row.as_ref().map(|r| r.bot_pageviews).unwrap_or(0),
                })
            })
            .collect(),
    ))
}

/// Days to emit: every day in the range for bounded windows (so charts get a
/// continuous x-axis), or only days with data for open-ended ones.
fn fill_days(range: &DayRange, by_day: &HashMap<String, DailyRow>) -> Vec<String> {
    match bounded_span(range) {
        Some((from, to)) => {
            let mut days = Vec::new();
            let mut cursor = from;
            while cursor <= to {
                days.push(cursor.format("%Y-%m-%d").to_string());
                cursor += chrono::Duration::days(1);
            }
            days
        }
        None => {
            let mut days: Vec<String> = by_day.keys().cloned().collect();
            days.sort();
            days
        }
    }
}

fn bounded_span(range: &DayRange) -> Option<(chrono::NaiveDate, chrono::NaiveDate)> {
    if range.all_time {
        return None;
    }
    let from = chrono::NaiveDate::parse_from_str(&range.from, "%Y-%m-%d").ok()?;
    let to = chrono::NaiveDate::parse_from_str(&range.to, "%Y-%m-%d").ok()?;
    let span = (to - from).num_days();
    (0..MAX_FILLED_DAYS).contains(&span).then_some((from, to))
}

async fn monthly_series(ctx: &AppContext<'_>, website_id: i64, range: &DayRange) -> Result<Value> {
    let [from, to] = range.day_params();
    let buckets = db::query_all::<BucketRow>(
        ctx.db,
        "SELECT substr(day, 1, 7) AS bucket, COALESCE(SUM(pageviews), 0) AS pageviews, \
         COALESCE(SUM(sessions), 0) AS sessions, \
         COALESCE(SUM(bot_pageviews), 0) AS bot_pageviews \
         FROM analytics_site_daily WHERE website_id = ?1 AND day >= ?2 AND day <= ?3 \
         GROUP BY bucket ORDER BY bucket ASC",
        &[DbValue::Integer(website_id), from, to],
    )
    .await?;

    // Monthly visitors have to come from the dedup marks; summing daily visitor
    // counts would count a returning visitor once per day.
    let [period_from, period_to] = range.period_params();
    let visitors = db::query_all::<BucketVisitorsRow>(
        ctx.db,
        "SELECT substr(period, 3, 7) AS bucket, COUNT(DISTINCT visitor_key) AS visitors \
         FROM analytics_unique_marks \
         WHERE website_id = ?1 AND scope = ?2 AND scope_key = '' \
         AND period >= ?3 AND period <= ?4 GROUP BY bucket",
        &[
            DbValue::Integer(website_id),
            DbValue::Text(SCOPE_SITE.to_string()),
            period_from,
            period_to,
        ],
    )
    .await?
    .into_iter()
    .map(|row| (row.bucket, row.visitors))
    .collect::<HashMap<_, _>>();

    Ok(Value::Array(
        buckets
            .into_iter()
            .map(|row| {
                json!({
                    "month": row.bucket,
                    "pageviews": row.pageviews,
                    "visitors": visitors.get(&row.bucket).copied().unwrap_or(0),
                    "sessions": row.sessions,
                    "bot_pageviews": row.bot_pageviews,
                })
            })
            .collect(),
    ))
}

async fn dimension_breakdown(
    ctx: &AppContext<'_>,
    website_id: i64,
    range: &DayRange,
    dimension: &str,
    limit: i64,
) -> Result<Value> {
    let [from, to] = range.day_params();
    let rows = db::query_all::<DimensionRow>(
        ctx.db,
        "SELECT value, COALESCE(SUM(pageviews), 0) AS pageviews, \
         COALESCE(SUM(sessions), 0) AS sessions \
         FROM analytics_dimension_daily \
         WHERE website_id = ?1 AND dimension = ?2 AND day >= ?3 AND day <= ?4 \
         GROUP BY value ORDER BY pageviews DESC, value ASC LIMIT ?5",
        &[
            DbValue::Integer(website_id),
            DbValue::Text(dimension.to_string()),
            from,
            to,
            DbValue::Integer(limit),
        ],
    )
    .await?;

    Ok(Value::Array(
        rows.into_iter()
            .map(|row| {
                let mut item = json!({
                    "value": row.value,
                    "pageviews": row.pageviews,
                    "sessions": row.sessions,
                });
                if dimension == "country" {
                    item["label"] = Value::String(country_label(&row.value));
                }
                item
            })
            .collect(),
    ))
}

async fn page_breakdown(
    ctx: &AppContext<'_>,
    website_id: i64,
    range: &DayRange,
    limit: i64,
) -> Result<Value> {
    let [from, to] = range.day_params();
    let rows = db::query_all::<PageRankRow>(
        ctx.db,
        "SELECT pd.page_key AS page_key, COALESCE(SUM(pd.pageviews), 0) AS pageviews, \
         COALESCE(MAX(pt.page_url), '') AS page_url, COALESCE(MAX(pt.title), '') AS title \
         FROM analytics_page_daily pd \
         LEFT JOIN analytics_page_totals pt \
         ON pt.website_id = pd.website_id AND pt.page_key = pd.page_key \
         WHERE pd.website_id = ?1 AND pd.day >= ?2 AND pd.day <= ?3 \
         GROUP BY pd.page_key ORDER BY pageviews DESC, pd.page_key ASC LIMIT ?4",
        &[
            DbValue::Integer(website_id),
            from,
            to,
            DbValue::Integer(limit),
        ],
    )
    .await?;

    let visitors = page_range_visitors(ctx, website_id, range).await?;
    Ok(Value::Array(
        rows.into_iter()
            .map(|row| {
                json!({
                    "page_key": row.page_key,
                    "url": row.page_url,
                    "title": row.title,
                    "pageviews": row.pageviews,
                    "visitors": visitors.get(&row.page_key).copied().unwrap_or(0),
                })
            })
            .collect(),
    ))
}

/// Exact per-page unique visitors for the range, in one pass over the dedup
/// marks rather than one query per page.
async fn page_range_visitors(
    ctx: &AppContext<'_>,
    website_id: i64,
    range: &DayRange,
) -> Result<HashMap<String, i64>> {
    let params = if range.all_time {
        vec![
            DbValue::Integer(website_id),
            DbValue::Text(SCOPE_PAGE.to_string()),
            DbValue::Text(PERIOD_ALL.to_string()),
            DbValue::Text(PERIOD_ALL.to_string()),
        ]
    } else {
        let [from, to] = range.period_params();
        vec![
            DbValue::Integer(website_id),
            DbValue::Text(SCOPE_PAGE.to_string()),
            from,
            to,
        ]
    };

    Ok(db::query_all::<PageVisitorsRow>(
        ctx.db,
        "SELECT scope_key AS page_key, COUNT(DISTINCT visitor_key) AS visitors \
         FROM analytics_unique_marks \
         WHERE website_id = ?1 AND scope = ?2 AND period >= ?3 AND period <= ?4 \
         GROUP BY scope_key",
        &params,
    )
    .await?
    .into_iter()
    .map(|row| (row.page_key, row.visitors))
    .collect())
}

fn country_label(code: &str) -> String {
    if code.is_empty() || code == client::UNKNOWN_COUNTRY {
        "Unknown".to_string()
    } else {
        code.to_string()
    }
}

/// Rounds to one decimal place, guarding against a zero denominator.
fn ratio(numerator: i64, denominator: i64) -> f64 {
    if denominator <= 0 {
        return 0.0;
    }
    ((numerator as f64 / denominator as f64) * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn range_defaults_to_the_last_seven_days() {
        let range = DayRange::parse(&HashMap::new()).expect("default range");
        assert_eq!(range.to, today());
        assert_eq!(range.from, days_ago(6));
        assert!(!range.all_time);
    }

    #[test]
    fn range_supports_today_day_counts_and_all_time() {
        let single = DayRange::parse(&query(&[("range", "today")])).expect("today");
        assert_eq!(single.from, single.to);

        let month = DayRange::parse(&query(&[("range", "30d")])).expect("30d");
        assert_eq!(month.from, days_ago(29));

        let all = DayRange::parse(&query(&[("range", "all")])).expect("all");
        assert!(all.all_time);
        assert_eq!(all.from, EARLIEST_DAY);
    }

    #[test]
    fn range_rejects_malformed_input() {
        assert_eq!(
            DayRange::parse(&query(&[("range", "7x")]))
                .unwrap_err()
                .status,
            422
        );
        assert_eq!(
            DayRange::parse(&query(&[("range", "0d")]))
                .unwrap_err()
                .status,
            422
        );
        assert_eq!(
            DayRange::parse(&query(&[("from", "2026-13-01")]))
                .unwrap_err()
                .status,
            422
        );
        assert_eq!(
            DayRange::parse(&query(&[("from", "2026-08-10"), ("to", "2026-08-01")]))
                .unwrap_err()
                .status,
            422
        );
    }

    #[test]
    fn explicit_bounds_win_over_range() {
        let range = DayRange::parse(&query(&[
            ("range", "90d"),
            ("from", "2026-08-01"),
            ("to", "2026-08-03"),
        ]))
        .expect("explicit range");
        assert_eq!(range.from, "2026-08-01");
        assert_eq!(range.to, "2026-08-03");
    }

    #[test]
    fn period_params_wrap_days_with_the_dedup_prefix() {
        let range = DayRange::parse(&query(&[("from", "2026-08-01"), ("to", "2026-08-03")]))
            .expect("range");
        let [from, to] = range.period_params();
        assert_eq!(
            format!("{:?} {:?}", from, to),
            format!(
                "{:?} {:?}",
                DbValue::Text("d:2026-08-01".to_string()),
                DbValue::Text("d:2026-08-03".to_string())
            )
        );

        let [_, ts_to] = range.timestamp_params();
        assert_eq!(
            format!("{:?}", ts_to),
            format!("{:?}", DbValue::Text("2026-08-03 23:59:59".to_string()))
        );
    }

    #[test]
    fn bounded_ranges_are_gap_filled_and_open_ranges_are_not() {
        let range = DayRange::parse(&query(&[("from", "2026-08-01"), ("to", "2026-08-04")]))
            .expect("range");
        assert_eq!(
            fill_days(&range, &HashMap::new()),
            vec!["2026-08-01", "2026-08-02", "2026-08-03", "2026-08-04"]
        );

        let all = DayRange::parse(&query(&[("range", "all")])).expect("all");
        let mut present = HashMap::new();
        present.insert(
            "2026-08-02".to_string(),
            DailyRow {
                day: "2026-08-02".to_string(),
                pageviews: 3,
                visitors: 2,
                sessions: 2,
                bot_pageviews: 0,
            },
        );
        assert_eq!(fill_days(&all, &present), vec!["2026-08-02"]);
    }

    #[test]
    fn ratio_rounds_and_survives_zero_denominators() {
        assert_eq!(ratio(10, 4), 2.5);
        assert_eq!(ratio(1, 3), 0.3);
        assert_eq!(ratio(5, 0), 0.0);
        assert_eq!(ratio(0, 10), 0.0);
    }

    #[test]
    fn country_labels_fall_back_for_unknown_codes() {
        assert_eq!(country_label("CN"), "CN");
        assert_eq!(country_label("XX"), "Unknown");
        assert_eq!(country_label(""), "Unknown");
    }
}
