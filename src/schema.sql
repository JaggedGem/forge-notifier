CREATE TABLE IF NOT EXISTS observed_profiles (
    player_uuid TEXT NOT NULL,
    profile_id TEXT NOT NULL,
    PRIMARY KEY (player_uuid, profile_id)
);

CREATE TABLE IF NOT EXISTS forge_jobs (
    id INTEGER PRIMARY KEY,
    player_uuid TEXT NOT NULL,
    profile_id TEXT NOT NULL,
    profile_name TEXT NOT NULL,
    slot INTEGER NOT NULL,
    item_id TEXT NOT NULL,
    start_ms INTEGER NOT NULL,
    first_seen_ms INTEGER NOT NULL,
    baseline INTEGER NOT NULL,
    quick_forge_level INTEGER NOT NULL,
    recipe TEXT,
    api_finish_ms INTEGER,
    missing_ms INTEGER,
    state TEXT NOT NULL DEFAULT 'tracking' CHECK (state IN ('tracking', 'skipped', 'ready', 'delivered')),
    attempts INTEGER NOT NULL DEFAULT 0,
    retry_at_ms INTEGER NOT NULL DEFAULT 0,
    discord_message_id TEXT,
    delivered_at_ms INTEGER,
    previewed_at_ms INTEGER,
    UNIQUE (player_uuid, profile_id, slot, item_id, start_ms)
);

CREATE INDEX IF NOT EXISTS forge_jobs_tracking ON forge_jobs (player_uuid, profile_id)
    WHERE state = 'tracking';
CREATE INDEX IF NOT EXISTS forge_jobs_outbox ON forge_jobs (player_uuid, retry_at_ms)
    WHERE state = 'ready';

CREATE TABLE IF NOT EXISTS discord_throttle (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    resume_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS discord_mentions (
    user_id TEXT NOT NULL,
    dry_run INTEGER NOT NULL,
    resume_ms INTEGER NOT NULL,
    PRIMARY KEY (user_id, dry_run)
);
