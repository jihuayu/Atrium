-- Visitor analytics: pageviews, unique visitors, presence, geo and device breakdowns.
-- Aggregate-only by design: no raw request log, no IP is ever stored.

-- Half-detail layer: one row per browser tab session. Doubles as the presence
-- source (last_seen_at) and as the per-session snapshot of geo/device dimensions.
CREATE TABLE IF NOT EXISTS analytics_sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    website_id INTEGER NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    session_key TEXT NOT NULL,
    visitor_key TEXT NOT NULL,
    user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,
    country TEXT NOT NULL DEFAULT 'XX',
    region TEXT NOT NULL DEFAULT '',
    city TEXT NOT NULL DEFAULT '',
    geo_source TEXT NOT NULL DEFAULT 'unknown',
    device_type TEXT NOT NULL DEFAULT 'unknown',
    os TEXT NOT NULL DEFAULT 'unknown',
    browser TEXT NOT NULL DEFAULT 'unknown',
    language TEXT NOT NULL DEFAULT '',
    screen TEXT NOT NULL DEFAULT '',
    referrer_host TEXT NOT NULL DEFAULT '',
    entry_page_key TEXT NOT NULL DEFAULT '',
    last_page_key TEXT NOT NULL DEFAULT '',
    last_page_url TEXT NOT NULL DEFAULT '',
    last_page_title TEXT NOT NULL DEFAULT '',
    pageviews INTEGER NOT NULL DEFAULT 0,
    engaged_seconds INTEGER NOT NULL DEFAULT 0,
    is_active INTEGER NOT NULL DEFAULT 1,
    started_at TEXT NOT NULL DEFAULT (datetime('now')),
    last_seen_at TEXT NOT NULL DEFAULT (datetime('now')),
    last_pageview_at TEXT,
    UNIQUE (website_id, session_key)
);

CREATE INDEX IF NOT EXISTS idx_analytics_sessions_presence ON analytics_sessions(website_id, last_seen_at);
CREATE INDEX IF NOT EXISTS idx_analytics_sessions_started ON analytics_sessions(website_id, started_at);
CREATE INDEX IF NOT EXISTS idx_analytics_sessions_gc ON analytics_sessions(last_seen_at);

-- Rollup layer: every read path hits only these tables.
CREATE TABLE IF NOT EXISTS analytics_site_daily (
    website_id INTEGER NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    day TEXT NOT NULL,
    pageviews INTEGER NOT NULL DEFAULT 0,
    visitors INTEGER NOT NULL DEFAULT 0,
    sessions INTEGER NOT NULL DEFAULT 0,
    bot_pageviews INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (website_id, day)
);

CREATE TABLE IF NOT EXISTS analytics_page_daily (
    website_id INTEGER NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    page_key TEXT NOT NULL,
    day TEXT NOT NULL,
    pageviews INTEGER NOT NULL DEFAULT 0,
    visitors INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (website_id, page_key, day)
);

CREATE INDEX IF NOT EXISTS idx_analytics_page_daily_day ON analytics_page_daily(website_id, day);

CREATE TABLE IF NOT EXISTS analytics_page_totals (
    website_id INTEGER NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    page_key TEXT NOT NULL,
    page_url TEXT NOT NULL DEFAULT '',
    title TEXT NOT NULL DEFAULT '',
    pageviews INTEGER NOT NULL DEFAULT 0,
    visitors INTEGER NOT NULL DEFAULT 0,
    first_seen_at TEXT NOT NULL DEFAULT (datetime('now')),
    last_seen_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (website_id, page_key)
);

CREATE TABLE IF NOT EXISTS analytics_site_totals (
    website_id INTEGER NOT NULL PRIMARY KEY REFERENCES websites(id) ON DELETE CASCADE,
    pageviews INTEGER NOT NULL DEFAULT 0,
    visitors INTEGER NOT NULL DEFAULT 0,
    sessions INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

-- One wide table for every breakdown dimension (country/region/city/device/os/
-- browser/referrer/language) so new dimensions need no schema change.
CREATE TABLE IF NOT EXISTS analytics_dimension_daily (
    website_id INTEGER NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    day TEXT NOT NULL,
    dimension TEXT NOT NULL,
    value TEXT NOT NULL,
    pageviews INTEGER NOT NULL DEFAULT 0,
    sessions INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (website_id, day, dimension, value)
);

CREATE INDEX IF NOT EXISTS idx_analytics_dimension_daily_lookup ON analytics_dimension_daily(website_id, dimension, day);

-- Dedup layer. The composite primary key *is* the dedup key: an insert that
-- returns a row means "first time this visitor was seen in this scope+period",
-- which is what increments the `visitors` counters above.
-- period is 'd:YYYY-MM-DD' or 'all'; the 'd:' prefix keeps day ranges from
-- matching the all-time marks ('a' sorts before 'd').
CREATE TABLE IF NOT EXISTS analytics_unique_marks (
    website_id INTEGER NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    scope TEXT NOT NULL,
    scope_key TEXT NOT NULL,
    period TEXT NOT NULL,
    visitor_key TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (website_id, scope, scope_key, period, visitor_key)
);

CREATE INDEX IF NOT EXISTS idx_analytics_unique_marks_gc ON analytics_unique_marks(period);

CREATE TABLE IF NOT EXISTS analytics_meta (
    key TEXT NOT NULL PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);
