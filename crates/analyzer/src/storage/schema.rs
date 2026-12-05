use rusqlite::{Connection, Result};

pub fn migrate(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA busy_timeout = 5000;
        "#,
    )?;
    // SQLite requires foreign keys off while replacing a referenced table.
    connection.pragma_update(None, "foreign_keys", false)?;
    let result = migrate_sources(connection);
    connection.pragma_update(None, "foreign_keys", true)?;
    result?;
    connection.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS attack_rules (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            owner TEXT NOT NULL,
            source_id INTEGER NOT NULL REFERENCES sources(id),
            definition TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_attack_rules_owner ON attack_rules(owner, id);
        CREATE TABLE IF NOT EXISTS catalog_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);

        CREATE TABLE IF NOT EXISTS segments (
            id          INTEGER PRIMARY KEY,
            filename    TEXT NOT NULL UNIQUE,
            created_at  INTEGER NOT NULL,
            closed_at   INTEGER,
            size_bytes  INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS sessions (
            id                  INTEGER PRIMARY KEY,
            segment_id          INTEGER NOT NULL REFERENCES segments(id),
            segment_offset      INTEGER NOT NULL,
            record_length       INTEGER NOT NULL,
            started_at          INTEGER NOT NULL,
            ended_at            INTEGER NOT NULL,
            source_id           INTEGER NOT NULL REFERENCES sources(id),
            client_ip           BLOB NOT NULL,
            client_port         INTEGER NOT NULL,
            server_ip           BLOB NOT NULL,
            server_port         INTEGER NOT NULL,
            protocol            INTEGER NOT NULL,
            bytes_c2s           INTEGER NOT NULL,
            bytes_s2c           INTEGER NOT NULL,
            contains_flag       INTEGER NOT NULL DEFAULT 0,
            flag_direction      INTEGER NOT NULL DEFAULT 0,
            flag_count          INTEGER NOT NULL DEFAULT 0,
            suricata_alerts     INTEGER NOT NULL DEFAULT 0,
            incomplete          INTEGER NOT NULL DEFAULT 0,
            http_method         TEXT,
            http_host           TEXT,
            http_path           TEXT,
            http_status         INTEGER,
            http_content_type   TEXT
        );

        CREATE INDEX IF NOT EXISTS idx_sessions_started_at
            ON sessions(started_at DESC);
        CREATE INDEX IF NOT EXISTS idx_sessions_source_time
            ON sessions(source_id, started_at DESC);
        CREATE INDEX IF NOT EXISTS idx_sessions_source_end
            ON sessions(source_id, ended_at);
        CREATE INDEX IF NOT EXISTS idx_sessions_flag_time
            ON sessions(contains_flag, started_at DESC);
        CREATE INDEX IF NOT EXISTS idx_sessions_segment
            ON sessions(segment_id);

        DELETE FROM sessions
        WHERE protocol = 0 AND bytes_c2s = 0 AND bytes_s2c = 0;
        "#,
    )?;
    // Existing rows deliberately retain NULL: their originating collector and
    // first directional payload times cannot be recovered from stored streams.
    let columns = {
        let mut statement = connection.prepare("PRAGMA table_info(sessions)")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<Result<Vec<_>>>()?
    };
    for (name, kind) in [
        ("collector_id", "TEXT"),
        ("first_payload_c2s_at", "INTEGER"),
        ("first_payload_s2c_at", "INTEGER"),
        ("connection_id", "TEXT"),
        ("chain_cookie", "BLOB"),
        ("chain_authorization", "BLOB"),
        ("chain_cookie_pairs", "BLOB"),
        ("chain_set_cookie", "TEXT"),
        ("chain_auth_version", "INTEGER"),
    ] {
        if !columns.iter().any(|column| column == name) {
            connection.execute_batch(&format!("ALTER TABLE sessions ADD COLUMN {name} {kind}"))?;
        }
    }
    connection.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_sessions_chain_key_time ON sessions(collector_id, client_ip, source_id, started_at, id);",
    )
}

fn migrate_sources(connection: &Connection) -> Result<()> {
    let tx =
        rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)?;
    let (exists, scoped): (bool, bool) = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sources')),
                EXISTS(SELECT 1 FROM pragma_table_info('sources') WHERE name = 'collector_id')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if !scoped {
        tx.execute_batch(
            "CREATE TABLE sources_scoped (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            collector_id TEXT NOT NULL DEFAULT '',
            port INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
            enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
            deleted INTEGER NOT NULL DEFAULT 0 CHECK (deleted IN (0, 1)),
            UNIQUE (collector_id, port)
        )",
        )?;
        if exists {
            tx.execute_batch(
                "INSERT INTO sources_scoped(id, name, port, enabled, deleted)
                SELECT id, name, port, enabled, deleted FROM sources;
                DROP TABLE sources;",
            )?;
        }
        tx.execute_batch("ALTER TABLE sources_scoped RENAME TO sources")?;
    }
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::migrate;

    #[test]
    fn legacy_migration_preserves_rows_without_inventing_identity_or_times() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&connection).unwrap();
        connection.execute_batch("DROP INDEX idx_sessions_chain_key_time;
            ALTER TABLE sessions DROP COLUMN collector_id;
            ALTER TABLE sessions DROP COLUMN first_payload_c2s_at;
            ALTER TABLE sessions DROP COLUMN first_payload_s2c_at;
            INSERT INTO sources(id,name,port) VALUES(1,'web',8080);
            INSERT INTO segments(id,filename,created_at) VALUES(1,'test.seg',0);
            INSERT INTO sessions(id,segment_id,segment_offset,record_length,started_at,ended_at,source_id,client_ip,client_port,server_ip,server_port,protocol,bytes_c2s,bytes_s2c) VALUES(7,1,52,100,10,20,1,X'7F000001',50000,X'7F000001',8080,1,20,28);").unwrap();
        migrate(&connection).unwrap();
        migrate(&connection).unwrap();
        let values: (i64, i64, Option<String>, Option<i64>, Option<i64>) = connection.query_row(
            "SELECT segment_offset, record_length, collector_id, first_payload_c2s_at, first_payload_s2c_at FROM sessions WHERE id=7", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        ).unwrap();
        assert_eq!(values, (52, 100, None, None, None));
    }

    #[test]
    fn port_only_sources_keep_ids_references_and_deleted_state() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch("PRAGMA foreign_keys = ON;
            CREATE TABLE sources(id INTEGER PRIMARY KEY, name TEXT, port INTEGER UNIQUE, enabled INTEGER, deleted INTEGER);
            INSERT INTO sources VALUES (7, 'web', 80, 1, 0), (12, 'old', 22, 0, 1);
            CREATE TABLE attack_rules(id INTEGER PRIMARY KEY, owner TEXT, source_id INTEGER REFERENCES sources(id), definition TEXT);
            INSERT INTO attack_rules VALUES (1, 'team', 7, '{}');").unwrap();
        migrate(&connection).unwrap();
        migrate(&connection).unwrap();
        let retained: i64 = connection
            .query_row(
                "SELECT count(*) FROM sources WHERE collector_id = '' AND
             ((id = 7 AND port = 80 AND enabled AND NOT deleted) OR
              (id = 12 AND port = 22 AND NOT enabled AND deleted))",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, 2);
        let orphaned: i64 = connection
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(orphaned, 0);
        connection
            .execute(
                "INSERT INTO sources(name, collector_id, port) VALUES ('new web', 'box', 80)",
                [],
            )
            .unwrap();
    }

    #[test]
    fn migration_removes_legacy_empty_raw_tcp_sessions() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&connection).unwrap();
        connection
            .execute(
                "INSERT INTO sources(id, name, port) VALUES (1, 'web', 8080)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO segments(id, filename, created_at) VALUES (1, 'test.seg', 1)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO sessions(
                id, segment_id, segment_offset, record_length, started_at, ended_at,
                source_id, client_ip, client_port, server_ip, server_port, protocol,
                bytes_c2s, bytes_s2c
             ) VALUES (1, 1, 0, 0, 1, 2, 1, X'0A000002', 50000, X'0A000001', 8080, 0, 0, 0)",
                [],
            )
            .unwrap();

        migrate(&connection).unwrap();
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}
