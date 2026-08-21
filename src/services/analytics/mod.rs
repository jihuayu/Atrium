mod client;
mod ingest;
mod report;

pub use client::country_from_timezone;
pub use ingest::collect;
pub use report::{breakdown, current_metrics, overview, realtime, timeseries};

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

use crate::{
    AppContext, Result,
    db::{self, DbValue},
    error::ApiError,
};

pub const SCOPE_SITE: &str = "site";
pub const SCOPE_PAGE: &str = "page";
pub const PERIOD_ALL: &str = "all";

pub const DIMENSIONS: &[&str] = &[
    "country", "region", "city", "device", "os", "browser", "referrer", "language",
];

/// Tunables for the analytics pipeline. Bundled into one struct so `AppContext`
/// grows a single field instead of eight.
#[derive(Debug, Clone)]
pub struct AnalyticsSettings {
    pub enabled: bool,
    pub salt: Option<String>,
    pub ingest_token: Option<String>,
    pub trust_client_id: bool,
    pub presence_window_seconds: i64,
    pub pageview_dedup_seconds: i64,
    pub session_retention_days: i64,
    pub mark_retention_days: i64,
    pub gc_interval_seconds: i64,
}

impl Default for AnalyticsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            salt: None,
            ingest_token: None,
            trust_client_id: true,
            presence_window_seconds: 300,
            pageview_dedup_seconds: 2,
            session_retention_days: 90,
            mark_retention_days: 400,
            gc_interval_seconds: 3600,
        }
    }
}

impl AnalyticsSettings {
    /// Shared default instance, for contexts that do not carry configuration of
    /// their own (tests, and runtimes that have not wired analytics up yet).
    pub fn shared_default() -> &'static Self {
        static DEFAULT: std::sync::OnceLock<AnalyticsSettings> = std::sync::OnceLock::new();
        DEFAULT.get_or_init(AnalyticsSettings::default)
    }

    #[cfg(feature = "server")]
    pub fn from_env() -> Self {
        fn env(key: &str) -> Option<String> {
            std::env::var(key)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        }
        fn flag(key: &str, default: bool) -> bool {
            match env(key) {
                None => default,
                Some(value) => matches!(
                    value.to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                ),
            }
        }
        fn number(key: &str, default: i64, min: i64, max: i64) -> i64 {
            env(key)
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(default)
                .clamp(min, max)
        }

        let defaults = Self::default();
        Self {
            enabled: flag("ATRIUM_ANALYTICS_ENABLED", defaults.enabled),
            salt: env("ATRIUM_ANALYTICS_SALT"),
            ingest_token: env("ATRIUM_ANALYTICS_INGEST_TOKEN"),
            trust_client_id: flag("ATRIUM_ANALYTICS_TRUST_CLIENT_ID", defaults.trust_client_id),
            presence_window_seconds: number(
                "ATRIUM_ANALYTICS_PRESENCE_WINDOW",
                defaults.presence_window_seconds,
                30,
                3600,
            ),
            pageview_dedup_seconds: number(
                "ATRIUM_ANALYTICS_PAGEVIEW_DEDUP",
                defaults.pageview_dedup_seconds,
                0,
                60,
            ),
            session_retention_days: number(
                "ATRIUM_ANALYTICS_SESSION_RETENTION_DAYS",
                defaults.session_retention_days,
                1,
                3650,
            ),
            mark_retention_days: number(
                "ATRIUM_ANALYTICS_MARK_RETENTION_DAYS",
                defaults.mark_retention_days,
                1,
                7300,
            ),
            gc_interval_seconds: number(
                "ATRIUM_ANALYTICS_GC_INTERVAL",
                defaults.gc_interval_seconds,
                0,
                86_400,
            ),
        }
    }
}

fn settings<'a>(ctx: &'a AppContext<'_>) -> &'a AnalyticsSettings {
    ctx.analytics
}

fn require_enabled<'a>(ctx: &'a AppContext<'_>) -> Result<&'a AnalyticsSettings> {
    let settings = settings(ctx);
    if !settings.enabled {
        return Err(ApiError::not_found("Analytics"));
    }
    Ok(settings)
}

/// HMAC salt for derived visitor keys, falling back to the JWT secret so the
/// feature works without extra configuration.
fn visitor_salt<'a>(ctx: &'a AppContext<'_>) -> &'a [u8] {
    match settings(ctx).salt.as_deref() {
        Some(salt) => salt.as_bytes(),
        None => ctx.jwt_secret,
    }
}

fn day_period(day: &str) -> String {
    format!("d:{}", day)
}

fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

fn days_ago(days: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::days(days))
        .format("%Y-%m-%d")
        .to_string()
}

fn sql_seconds_ago(seconds: i64) -> DbValue {
    DbValue::Text(format!("-{} seconds", seconds.max(0)))
}

fn sql_days_ago(days: i64) -> DbValue {
    DbValue::Text(format!("-{} days", days.max(0)))
}

#[derive(Debug, Deserialize)]
struct CountRow {
    #[serde(default)]
    total: i64,
}

#[derive(Debug, Deserialize)]
struct MarkerRow {}

async fn scalar(ctx: &AppContext<'_>, sql: &str, params: &[DbValue]) -> Result<i64> {
    Ok(db::query_opt::<CountRow>(ctx.db, sql, params)
        .await?
        .map(|row| row.total)
        .unwrap_or(0))
}

/// Number of distinct visitors currently within the presence window.
async fn online_visitors(ctx: &AppContext<'_>, website_id: i64) -> Result<i64> {
    scalar(
        ctx,
        "SELECT COUNT(DISTINCT visitor_key) AS total FROM analytics_sessions \
         WHERE website_id = ?1 AND is_active = 1 AND last_seen_at >= datetime('now', ?2)",
        &[
            DbValue::Integer(website_id),
            sql_seconds_ago(settings(ctx).presence_window_seconds),
        ],
    )
    .await
}

fn str_field(input: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = input.get(*key).and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn i64_field(input: &Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        match input.get(*key) {
            Some(Value::Number(number)) => {
                if let Some(value) = number.as_i64() {
                    return Some(value);
                }
                if let Some(value) = number.as_f64() {
                    return Some(value.round() as i64);
                }
            }
            Some(Value::String(raw)) => {
                if let Ok(value) = raw.trim().parse::<i64>() {
                    return Some(value);
                }
            }
            _ => {}
        }
    }
    None
}

fn limit_param(query: &HashMap<String, String>, default: i64) -> i64 {
    query
        .get("limit")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(default)
        .clamp(1, 200)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_periods_sort_after_the_all_time_marker() {
        // Range scans use `period BETWEEN 'd:from' AND 'd:to'`, which only stays
        // correct while every day period sorts strictly after `all`.
        assert!(day_period("0001-01-01").as_str() > PERIOD_ALL);
        assert_eq!(day_period("2026-08-21"), "d:2026-08-21");
    }

    #[test]
    fn sql_modifiers_never_emit_positive_offsets() {
        assert_eq!(
            format!("{:?}", sql_seconds_ago(-5)),
            format!("{:?}", DbValue::Text("-0 seconds".to_string()))
        );
        assert_eq!(
            format!("{:?}", sql_days_ago(90)),
            format!("{:?}", DbValue::Text("-90 days".to_string()))
        );
    }

    #[test]
    fn field_extraction_accepts_short_and_long_aliases() {
        let input = serde_json::json!({
            "e": "pageview",
            "url": "  https://blog.example.com/a  ",
            "d": "42",
            "sw": 1920.4,
            "blank": "   "
        });

        assert_eq!(
            str_field(&input, &["event", "e"]).as_deref(),
            Some("pageview")
        );
        assert_eq!(
            str_field(&input, &["url", "u"]).as_deref(),
            Some("https://blog.example.com/a")
        );
        assert_eq!(str_field(&input, &["blank"]), None);
        assert_eq!(str_field(&input, &["missing"]), None);
        assert_eq!(i64_field(&input, &["duration", "d"]), Some(42));
        assert_eq!(i64_field(&input, &["sw"]), Some(1920));
        assert_eq!(i64_field(&input, &["missing"]), None);
    }

    #[test]
    fn limit_param_clamps_into_range() {
        let mut query = HashMap::new();
        assert_eq!(limit_param(&query, 20), 20);

        query.insert("limit".to_string(), "5".to_string());
        assert_eq!(limit_param(&query, 20), 5);

        query.insert("limit".to_string(), "9999".to_string());
        assert_eq!(limit_param(&query, 20), 200);

        query.insert("limit".to_string(), "0".to_string());
        assert_eq!(limit_param(&query, 20), 1);

        query.insert("limit".to_string(), "abc".to_string());
        assert_eq!(limit_param(&query, 20), 20);
    }

    #[test]
    fn settings_default_to_privacy_friendly_values() {
        let settings = AnalyticsSettings::default();
        assert!(settings.enabled);
        assert!(settings.salt.is_none());
        assert!(settings.ingest_token.is_none());
        assert_eq!(settings.presence_window_seconds, 300);
        assert_eq!(settings.session_retention_days, 90);
    }

    #[cfg(feature = "server")]
    mod from_env {
        use std::sync::{Mutex, OnceLock};

        use super::AnalyticsSettings;

        fn lock() -> std::sync::MutexGuard<'static, ()> {
            static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
            LOCK.get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        }

        fn clear() {
            for key in [
                "ATRIUM_ANALYTICS_ENABLED",
                "ATRIUM_ANALYTICS_SALT",
                "ATRIUM_ANALYTICS_INGEST_TOKEN",
                "ATRIUM_ANALYTICS_TRUST_CLIENT_ID",
                "ATRIUM_ANALYTICS_PRESENCE_WINDOW",
                "ATRIUM_ANALYTICS_PAGEVIEW_DEDUP",
                "ATRIUM_ANALYTICS_SESSION_RETENTION_DAYS",
                "ATRIUM_ANALYTICS_MARK_RETENTION_DAYS",
                "ATRIUM_ANALYTICS_GC_INTERVAL",
            ] {
                unsafe { std::env::remove_var(key) };
            }
        }

        #[test]
        fn reads_overrides_and_clamps_out_of_range_numbers() {
            let _guard = lock();
            clear();
            unsafe {
                std::env::set_var("ATRIUM_ANALYTICS_ENABLED", "false");
                std::env::set_var("ATRIUM_ANALYTICS_SALT", "custom-salt");
                std::env::set_var("ATRIUM_ANALYTICS_INGEST_TOKEN", "tok");
                std::env::set_var("ATRIUM_ANALYTICS_TRUST_CLIENT_ID", "0");
                std::env::set_var("ATRIUM_ANALYTICS_PRESENCE_WINDOW", "5");
                std::env::set_var("ATRIUM_ANALYTICS_PAGEVIEW_DEDUP", "99");
                std::env::set_var("ATRIUM_ANALYTICS_SESSION_RETENTION_DAYS", "0");
                std::env::set_var("ATRIUM_ANALYTICS_MARK_RETENTION_DAYS", "99999");
                std::env::set_var("ATRIUM_ANALYTICS_GC_INTERVAL", "abc");
            }

            let settings = AnalyticsSettings::from_env();
            assert!(!settings.enabled);
            assert_eq!(settings.salt.as_deref(), Some("custom-salt"));
            assert_eq!(settings.ingest_token.as_deref(), Some("tok"));
            assert!(!settings.trust_client_id);
            assert_eq!(settings.presence_window_seconds, 30);
            assert_eq!(settings.pageview_dedup_seconds, 60);
            assert_eq!(settings.session_retention_days, 1);
            assert_eq!(settings.mark_retention_days, 7300);
            assert_eq!(settings.gc_interval_seconds, 3600);

            clear();
            let defaults = AnalyticsSettings::from_env();
            assert_eq!(defaults.enabled, AnalyticsSettings::default().enabled);
            assert!(defaults.salt.is_none());
        }
    }
}
