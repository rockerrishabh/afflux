pub const MIGRATIONS: &[(u32, &str)] = &[
    (
        1,
        r"
    CREATE TABLE IF NOT EXISTS schema_migrations (
        version INTEGER PRIMARY KEY,
        applied_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS jobs (
        id INTEGER PRIMARY KEY,
        state TEXT NOT NULL,
        priority INTEGER NOT NULL DEFAULT 0,
        backend TEXT NOT NULL,
        generation INTEGER NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS http_transfers (
        download_id INTEGER PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
        url TEXT NOT NULL,
        etag TEXT,
        last_modified TEXT,
        total_len INTEGER
    );

    CREATE TABLE IF NOT EXISTS segments (
        download_id INTEGER NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
        segment_id INTEGER NOT NULL,
        generation INTEGER NOT NULL,
        start_offset INTEGER NOT NULL,
        end_exclusive INTEGER NOT NULL,
        committed_cursor INTEGER NOT NULL,
        PRIMARY KEY (download_id, segment_id)
    );

    CREATE TABLE IF NOT EXISTS destinations (
        download_id INTEGER PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
        staging_path TEXT NOT NULL,
        destination_path TEXT NOT NULL,
        collision_policy TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS finalization_intents (
        download_id INTEGER PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
        generation INTEGER NOT NULL,
        staging_path TEXT NOT NULL,
        destination_path TEXT NOT NULL,
        expected_len INTEGER NOT NULL,
        sha256_hex TEXT,
        collision_policy TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS credentials (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        download_id INTEGER REFERENCES jobs(id) ON DELETE CASCADE,
        origin TEXT NOT NULL,
        field_type TEXT NOT NULL,
        payload BLOB NOT NULL,
        created_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS settings (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
    ",
    ),
    (
        2,
        r"
    ALTER TABLE http_transfers ADD COLUMN expected_hash_kind TEXT;
    ALTER TABLE http_transfers ADD COLUMN expected_hash TEXT;
    ",
    ),
    (
        3,
        r"
    ALTER TABLE jobs ADD COLUMN auto_resume INTEGER NOT NULL DEFAULT 1;
    ",
    ),
];
