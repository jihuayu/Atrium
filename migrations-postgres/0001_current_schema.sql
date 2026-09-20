-- PostgreSQL baseline of the current D1 schema. Import data separately.
CREATE TABLE "users" (
    id         BIGSERIAL PRIMARY KEY,
    login      TEXT NOT NULL UNIQUE,
    email      TEXT NOT NULL DEFAULT '',
    avatar_url TEXT NOT NULL DEFAULT '',
    type       TEXT NOT NULL DEFAULT 'User',
    site_admin BIGINT NOT NULL DEFAULT 0,
    cached_at  TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS'))
, display_name TEXT NOT NULL DEFAULT '');

CREATE TABLE sessions (
    refresh_token_hash TEXT PRIMARY KEY,
    user_id            BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at         TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    expires_at         TEXT NOT NULL,
    revoked_at         TEXT
);

CREATE TABLE jwks_cache (
    provider   TEXT PRIMARY KEY,
    jwks_json  TEXT NOT NULL,
    expires_at TEXT NOT NULL
);

CREATE TABLE user_identities (
    id               BIGSERIAL PRIMARY KEY,
    user_id          BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    provider         TEXT NOT NULL CHECK(provider IN ('github','google','apple','account')),
    provider_user_id TEXT NOT NULL,
    email            TEXT NOT NULL DEFAULT '',
    avatar_url       TEXT NOT NULL DEFAULT '',
    cached_at        TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    UNIQUE(provider, provider_user_id)
);

CREATE TABLE token_cache (
    token_hash TEXT NOT NULL,
    provider   TEXT NOT NULL DEFAULT 'github'
               CHECK(provider IN ('github','google','apple','xtalk','account')),
    user_id    BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    cached_at  TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    expires_at TEXT NOT NULL,
    PRIMARY KEY (token_hash, provider)
);

CREATE TABLE websites (
    id         BIGSERIAL PRIMARY KEY,
    key        TEXT NOT NULL UNIQUE,
    name       TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    updated_at TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS'))
);

CREATE TABLE website_origins (
    id         BIGSERIAL PRIMARY KEY,
    website_id BIGINT NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    origin     TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    UNIQUE(website_id, origin),
    UNIQUE(origin)
);

CREATE TABLE website_admins (
    website_id BIGINT NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    user_id    BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    PRIMARY KEY (website_id, user_id)
);

CREATE TABLE pages (
    id             BIGSERIAL PRIMARY KEY,
    website_id     BIGINT NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    key            TEXT NOT NULL,
    title          TEXT NOT NULL,
    url            TEXT NOT NULL DEFAULT '',
    normalized_url TEXT NOT NULL DEFAULT '',
    metadata       TEXT,
    comment_count  BIGINT NOT NULL DEFAULT 0,
    created_at     TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    updated_at     TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    UNIQUE(website_id, key)
);

CREATE TABLE "comments" (
    id                BIGSERIAL PRIMARY KEY,
    website_id        BIGINT NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    page_id           BIGINT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
    parent_comment_id BIGINT REFERENCES "comments"(id),
    body              TEXT NOT NULL,
    user_id           BIGINT NOT NULL REFERENCES users(id),
    reactions         TEXT NOT NULL DEFAULT '{}',
    created_at        TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    updated_at        TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    deleted_at        TEXT
);

CREATE TABLE website_bans (
    website_id        BIGINT NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    user_id           BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    reason            TEXT,
    banned_by_user_id BIGINT REFERENCES users(id),
    banned_at         TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    unbanned_at       TEXT,
    PRIMARY KEY (website_id, user_id)
);

CREATE TABLE comment_reactions (
    id         BIGSERIAL PRIMARY KEY,
    comment_id BIGINT NOT NULL REFERENCES comments(id) ON DELETE CASCADE,
    user_id    BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    content    TEXT NOT NULL CHECK(content IN ('like','dislike','heart','laugh','hooray','confused','rocket','eyes')),
    created_at TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    UNIQUE(comment_id, user_id, content)
);

CREATE TABLE website_pending_admins (
    website_id      BIGINT NOT NULL REFERENCES websites(id) ON DELETE CASCADE,
    email           TEXT NOT NULL,
    source          TEXT NOT NULL DEFAULT 'discovery',
    created_at      TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    claimed_at      TEXT,
    claimed_user_id BIGINT REFERENCES users(id),
    PRIMARY KEY (website_id, email)
);

CREATE TABLE website_discovery_cache (
    origin      TEXT PRIMARY KEY,
    status      TEXT NOT NULL CHECK(status IN ('not_found','invalid','error','conflict','discovered')),
    website_id  BIGINT REFERENCES websites(id) ON DELETE SET NULL,
    error       TEXT,
    source      TEXT,
    checked_at  TEXT NOT NULL DEFAULT (to_char(CURRENT_TIMESTAMP AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    retry_after TEXT
);

CREATE INDEX idx_sessions_user    ON sessions(user_id);

CREATE INDEX idx_sessions_expires ON sessions(expires_at);

CREATE INDEX idx_user_identities_user  ON user_identities(user_id);

CREATE INDEX idx_user_identities_email ON user_identities(email);

CREATE INDEX idx_token_cache_expires ON token_cache(expires_at);

CREATE INDEX idx_website_admins_user ON website_admins(user_id);

CREATE INDEX idx_pages_website_key ON pages(website_id, key);

CREATE INDEX idx_pages_website_updated ON pages(website_id, updated_at);

CREATE INDEX idx_comments_page_parent ON comments(page_id, parent_comment_id, id);

CREATE INDEX idx_comments_website_user ON comments(website_id, user_id);

CREATE INDEX idx_comment_reactions_comment ON comment_reactions(comment_id);

CREATE INDEX idx_website_bans_user ON website_bans(user_id, unbanned_at);

CREATE INDEX idx_website_pending_admins_email ON website_pending_admins(email, claimed_at);

CREATE INDEX idx_website_discovery_cache_retry ON website_discovery_cache(retry_after);

CREATE INDEX idx_comments_website_page_parent_id ON comments(website_id, page_id, parent_comment_id, id);

CREATE INDEX idx_comments_website_id ON comments(website_id, id);
