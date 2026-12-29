-- The marketplace's data. Timestamps are RFC 3339 text in UTC.

-- One row per registry entry (`plugins/<id>.toml` in InteliCraft/plugins).
CREATE TABLE plugins (
    id             TEXT PRIMARY KEY NOT NULL,
    -- `owner/name`, as GitHub names it now; a rename is followed.
    repo           TEXT NOT NULL,
    -- GitHub's numeric repository id, pinned when the entry was first seen.
    repository_id  INTEGER NOT NULL,
    -- A JSON array of strings.
    tags           TEXT NOT NULL DEFAULT '[]',
    verified       INTEGER NOT NULL DEFAULT 0,
    stars          INTEGER NOT NULL DEFAULT 0,
    homepage       TEXT,
    -- The repository's description, used when a release has none.
    description    TEXT,
    -- Set by `admin hide`.
    hidden         INTEGER NOT NULL DEFAULT 0,
    -- 0 once the entry left the registry.
    listed         INTEGER NOT NULL DEFAULT 1,
    -- Why the last sync refused the entry (a re-created repository).
    sync_error     TEXT,
    -- Aggregates of `ratings`, recomputed whenever ratings change.
    rating_count   INTEGER NOT NULL DEFAULT 0,
    rating_sum     INTEGER NOT NULL DEFAULT 0,
    registered_at  TEXT NOT NULL
);

CREATE INDEX plugins_repository_id ON plugins (repository_id);

-- One row per published release. Rows are immutable but for `yanked`.
CREATE TABLE versions (
    plugin_id          TEXT NOT NULL REFERENCES plugins (id),
    version            TEXT NOT NULL,
    tag                TEXT NOT NULL,
    asset_name         TEXT NOT NULL,
    asset_url          TEXT NOT NULL,
    sha256             TEXT NOT NULL,
    size               INTEGER NOT NULL,
    api                TEXT NOT NULL,
    name               TEXT NOT NULL,
    description        TEXT NOT NULL DEFAULT '',
    capabilities_json  TEXT NOT NULL,
    grammars_json      TEXT NOT NULL DEFAULT '[]',
    -- The package's plugin.toml, as published.
    manifest_toml      TEXT NOT NULL,
    readme             TEXT,
    icon               TEXT,
    prerelease         INTEGER NOT NULL DEFAULT 0,
    -- `plugin_manifest::index::Provenance`; NULL for an imported release.
    provenance_json    TEXT,
    yanked             INTEGER NOT NULL DEFAULT 0,
    published_at       TEXT NOT NULL,
    PRIMARY KEY (plugin_id, version)
);

-- One rating per user per plugin. `github_user_id` is the website's `id`.
CREATE TABLE ratings (
    plugin_id       TEXT NOT NULL REFERENCES plugins (id),
    github_user_id  TEXT NOT NULL,
    stars           INTEGER NOT NULL CHECK (stars BETWEEN 1 AND 5),
    updated_at      TEXT NOT NULL,
    PRIMARY KEY (plugin_id, github_user_id)
);

CREATE INDEX ratings_user ON ratings (github_user_id);

-- Deduplicated installs per version and UTC day.
CREATE TABLE installs_daily (
    plugin_id  TEXT NOT NULL,
    version    TEXT NOT NULL,
    day        TEXT NOT NULL,
    count      INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (plugin_id, version, day)
);

-- Who was already counted today: SHA-256(salt, ip, plugin, version). The
-- salt lives in memory for one day, so the rows cannot be turned back into
-- IPs; the table is emptied when the salt changes.
CREATE TABLE install_seen (
    hash  BLOB PRIMARY KEY NOT NULL
) WITHOUT ROWID;

-- Verified publishers: `owners.toml` of the registry (`registry`) and the
-- ones added with `admin verify-owner` (`admin`). Logins are lowercase.
CREATE TABLE verified_owners (
    login   TEXT NOT NULL,
    source  TEXT NOT NULL CHECK (source IN ('registry', 'admin')),
    PRIMARY KEY (login, source)
);
