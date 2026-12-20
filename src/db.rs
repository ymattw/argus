use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags};

pub const DEFAULT_DB_PATH: &str = "/opt/argus/metrics.db";

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS samples (
    ts               INTEGER PRIMARY KEY,
    dt_sec           INTEGER NOT NULL,
    cpu_bp           INTEGER NOT NULL,
    steal_bp         INTEGER NOT NULL,
    mem_bp           INTEGER NOT NULL,
    swap_bp          INTEGER NOT NULL,
    load1_x100       INTEGER NOT NULL,
    tcp_conns        INTEGER NOT NULL,
    rx_bytes         INTEGER NOT NULL,
    tx_bytes         INTEGER NOT NULL,
    disk_read_bytes  INTEGER NOT NULL DEFAULT 0,
    disk_write_bytes INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub ts: i64,
    pub dt_sec: i64,
    pub cpu_bp: u16,
    pub steal_bp: u16,
    pub mem_bp: u16,
    pub swap_bp: u16,
    pub load1_x100: i64,
    pub tcp_conns: i64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub disk_read_bytes: u64,
    pub disk_write_bytes: u64,
}

pub struct Database {
    conn: Connection,
}

impl Database {
    pub fn open_rw<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn =
            Connection::open_with_flags(path.as_ref(), flags).map_err(|e| {
                format!("failed to open db '{}': {e}", path.as_ref().display())
            })?;
        Self::configure_rw(&conn)?;
        Ok(Self { conn })
    }

    pub fn open_ro<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let path = path.as_ref();
        check_ro_access(path)?;
        let flags =
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)
            .map_err(|e| format_ro_error(path, &e))?;
        Self::configure_ro(&conn)?;
        Ok(Self { conn })
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory()
            .map_err(|e| format!("failed to open in-memory db: {e}"))?;
        Self::configure_rw(&conn)?;
        Ok(Self { conn })
    }

    fn configure_rw(conn: &Connection) -> Result<(), String> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -64;",
        )
        .map_err(|e| format!("failed to configure SQLite PRAGMAs: {e}"))?;
        conn.execute_batch(SCHEMA_SQL)
            .map_err(|e| format!("failed to initialize schema: {e}"))?;
        Self::migrate_disk_columns(conn)?;
        Ok(())
    }

    fn has_column(conn: &Connection, col: &str) -> Result<bool, String> {
        let mut stmt = conn
            .prepare("PRAGMA table_info(samples)")
            .map_err(|e| format!("failed to inspect schema: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("failed to read table_info: {e}"))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("failed to iterate table_info: {e}"))?
        {
            let name: String = row
                .get(1)
                .map_err(|e| format!("failed to read column name: {e}"))?;
            if name == col {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn migrate_disk_columns(conn: &Connection) -> Result<(), String> {
        if !Self::has_column(conn, "disk_read_bytes")? {
            conn.execute(
                "ALTER TABLE samples
                 ADD COLUMN disk_read_bytes INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .map_err(|e| {
                format!("failed to add disk_read_bytes column: {e}")
            })?;
        }
        if !Self::has_column(conn, "disk_write_bytes")? {
            conn.execute(
                "ALTER TABLE samples
                 ADD COLUMN disk_write_bytes INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .map_err(|e| {
                format!("failed to add disk_write_bytes column: {e}")
            })?;
        }
        Ok(())
    }

    fn configure_ro(conn: &Connection) -> Result<(), String> {
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -2000;",
        )
        .map_err(|e| format!("failed to configure read-only PRAGMAs: {e}"))?;
        Ok(())
    }

    /// Insert samples in a single transaction so a batch costs one WAL
    /// commit instead of one per row.
    pub fn insert_samples(&self, samples: &[Sample]) -> Result<(), String> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin transaction: {e}"))?;
        for s in samples {
            self.insert_sample(s)?;
        }
        tx.commit()
            .map_err(|e| format!("failed to commit samples: {e}"))
    }

    /// Release unused page-cache memory back to the allocator.
    pub fn shrink_memory(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory");
    }

    pub fn insert_sample(&self, s: &Sample) -> Result<(), String> {
        let rx = i64::try_from(s.rx_bytes).unwrap_or(i64::MAX);
        let tx = i64::try_from(s.tx_bytes).unwrap_or(i64::MAX);
        let dr = i64::try_from(s.disk_read_bytes).unwrap_or(i64::MAX);
        let dw = i64::try_from(s.disk_write_bytes).unwrap_or(i64::MAX);
        let mut stmt = self
            .conn
            .prepare_cached(
                "INSERT OR REPLACE INTO samples (
                    ts, dt_sec, cpu_bp, steal_bp, mem_bp, swap_bp,
                    load1_x100, tcp_conns, rx_bytes, tx_bytes,
                    disk_read_bytes, disk_write_bytes
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )
            .map_err(|e| format!("failed to prepare insert: {e}"))?;
        stmt.execute(params![
            s.ts,
            s.dt_sec,
            i64::from(s.cpu_bp),
            i64::from(s.steal_bp),
            i64::from(s.mem_bp),
            i64::from(s.swap_bp),
            s.load1_x100,
            s.tcp_conns,
            rx,
            tx,
            dr,
            dw,
        ])
        .map_err(|e| format!("failed to insert sample: {e}"))?;
        Ok(())
    }

    pub fn cleanup_older_than(&self, cutoff_ts: i64) -> Result<usize, String> {
        self.conn
            .execute("DELETE FROM samples WHERE ts < ?1", params![cutoff_ts])
            .map_err(|e| format!("failed to cleanup old samples: {e}"))
    }

    pub fn cleanup_retention(
        &self,
        now_ts: i64,
        retention_days: u64,
    ) -> Result<usize, String> {
        let window_secs = retention_days.saturating_mul(86_400);
        let cutoff = now_ts
            .saturating_sub(i64::try_from(window_secs).unwrap_or(i64::MAX));
        self.cleanup_older_than(cutoff)
    }

    pub fn last_sample_ts(&self) -> Result<Option<i64>, String> {
        self.conn
            .query_row("SELECT MAX(ts) FROM samples", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map_err(|e| format!("failed to query last sample timestamp: {e}"))
    }

    pub fn query_since(&self, start_ts: i64) -> Result<Vec<Sample>, String> {
        let has_disk = Self::has_column(&self.conn, "disk_read_bytes")?
            && Self::has_column(&self.conn, "disk_write_bytes")?;
        let sql = if has_disk {
            "SELECT ts, dt_sec, cpu_bp, steal_bp, mem_bp, swap_bp,
                    load1_x100, tcp_conns, rx_bytes, tx_bytes,
                    disk_read_bytes, disk_write_bytes
             FROM samples
             WHERE ts >= ?1
             ORDER BY ts ASC"
        } else {
            "SELECT ts, dt_sec, cpu_bp, steal_bp, mem_bp, swap_bp,
                    load1_x100, tcp_conns, rx_bytes, tx_bytes, 0, 0
             FROM samples
             WHERE ts >= ?1
             ORDER BY ts ASC"
        };
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| format!("failed to prepare sample query: {e}"))?;

        let rows = stmt
            .query_map(params![start_ts], |row| {
                Ok(Sample {
                    ts: row.get(0)?,
                    dt_sec: row.get(1)?,
                    cpu_bp: row.get::<_, i64>(2)?.clamp(0, 10_000) as u16,
                    steal_bp: row.get::<_, i64>(3)?.clamp(0, 10_000) as u16,
                    mem_bp: row.get::<_, i64>(4)?.clamp(0, 10_000) as u16,
                    swap_bp: row.get::<_, i64>(5)?.clamp(0, 10_000) as u16,
                    load1_x100: row.get(6)?,
                    tcp_conns: row.get(7)?,
                    rx_bytes: row.get::<_, i64>(8)?.max(0) as u64,
                    tx_bytes: row.get::<_, i64>(9)?.max(0) as u64,
                    disk_read_bytes: row.get::<_, i64>(10)?.max(0) as u64,
                    disk_write_bytes: row.get::<_, i64>(11)?.max(0) as u64,
                })
            })
            .map_err(|e| format!("failed to query samples: {e}"))?;

        // Pre-size for one-minute samples to avoid repeated doubling
        // (skipped for unbounded queries such as `start_ts = 0`).
        let span = chrono::Utc::now().timestamp() - start_ts;
        let hint = if (0..=200 * 86_400).contains(&span) {
            (span / 60 + 16) as usize
        } else {
            0
        };
        let mut samples = Vec::with_capacity(hint);
        for row in rows {
            samples.push(
                row.map_err(|e| format!("failed to decode sample: {e}"))?,
            );
        }
        Ok(samples)
    }
}

fn check_ro_access(path: &Path) -> Result<(), String> {
    if let Err(e) = File::open(path) {
        return Err(match e.kind() {
            ErrorKind::NotFound => format!(
                "database '{}' not found\nFix: start the collector service or pass --db PATH:\n  sudo systemctl enable --now argus",
                path.display()
            ),
            ErrorKind::PermissionDenied => format!(
                "permission denied reading '{}'\nFix: add your user to group 'adm':\n  sudo usermod -aG adm \"$USER\"\n  newgrp adm",
                path.display()
            ),
            _ => format!("cannot open '{}': {e}", path.display()),
        });
    }

    let mut shm = PathBuf::from(path.as_os_str());
    shm.as_mut_os_string().push("-shm");
    if shm.exists() {
        if let Err(e) = OpenOptions::new().read(true).write(true).open(&shm) {
            if e.kind() == ErrorKind::PermissionDenied {
                return Err(format!(
                    "permission denied on WAL index '{}'\nFix: add your user to group 'adm':\n  sudo usermod -aG adm \"$USER\"\n  newgrp adm",
                    shm.display()
                ));
            }
        }
    }
    Ok(())
}

fn format_ro_error(path: &Path, err: &rusqlite::Error) -> String {
    format!("failed to open db '{}' read-only: {err}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_sample(ts: i64, cpu_bp: u16, rx: u64, tx: u64) -> Sample {
        Sample {
            ts,
            dt_sec: 60,
            cpu_bp,
            steal_bp: 120,
            mem_bp: 2410,
            swap_bp: 170,
            load1_x100: 12,
            tcp_conns: 48,
            rx_bytes: rx,
            tx_bytes: tx,
            disk_read_bytes: 4096,
            disk_write_bytes: 8192,
        }
    }

    #[test]
    fn test_legacy_db_read_and_migration() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "argus_legacy_{}_{}.db",
            std::process::id(),
            nanos
        ));

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE samples (
                    ts INTEGER PRIMARY KEY, dt_sec INTEGER NOT NULL,
                    cpu_bp INTEGER NOT NULL, steal_bp INTEGER NOT NULL,
                    mem_bp INTEGER NOT NULL, swap_bp INTEGER NOT NULL,
                    load1_x100 INTEGER NOT NULL, tcp_conns INTEGER NOT NULL,
                    rx_bytes INTEGER NOT NULL, tx_bytes INTEGER NOT NULL
                 ) WITHOUT ROWID;
                 INSERT INTO samples VALUES (1700000000,60,1000,0,2000,0,10,5,100,200);",
            )
            .unwrap();
        }

        // Read-only open on legacy DB returns 0 for disk columns
        let ro = Database::open_ro(&path).unwrap();
        let rows = ro.query_since(0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].disk_read_bytes, 0);
        assert_eq!(rows[0].disk_write_bytes, 0);
        drop(ro);

        // Read-write open migrates legacy DB and supports new inserts
        let rw = Database::open_rw(&path).unwrap();
        let s2 = make_sample(1_700_000_060, 2000, 300, 400);
        rw.insert_sample(&s2).unwrap();
        let rows = rw.query_since(0).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].disk_read_bytes, 4096);
        assert_eq!(rows[1].disk_write_bytes, 8192);

        drop(rw);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[test]
    fn test_insert_query_and_last_ts() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.last_sample_ts().unwrap(), None);

        let s1 = make_sample(1_700_000_000, 2500, 10_000, 5_000);
        let s2 = make_sample(1_700_000_060, 3200, 20_000, 8_000);
        db.insert_sample(&s2).unwrap();
        db.insert_sample(&s1).unwrap();

        assert_eq!(db.last_sample_ts().unwrap(), Some(1_700_000_060));

        let all = db.query_since(0).unwrap();
        assert_eq!(all, vec![s1, s2]);

        let recent = db.query_since(1_700_000_030).unwrap();
        assert_eq!(recent, vec![s2]);
    }

    #[test]
    fn test_insert_samples_batch() {
        let db = Database::open_in_memory().unwrap();
        let batch: Vec<Sample> = (0..15)
            .map(|i| make_sample(1_700_000_000 + i * 60, 1000, 10, 20))
            .collect();
        db.insert_samples(&batch).unwrap();
        db.insert_samples(&[]).unwrap();
        assert_eq!(db.query_since(0).unwrap(), batch);
        db.shrink_memory();
        let cache_size: i64 = db
            .conn
            .query_row("PRAGMA cache_size", [], |row| row.get(0))
            .unwrap();
        assert_eq!(cache_size, -64);
    }

    #[test]
    fn test_retention_183_days_cleanup() {
        let db = Database::open_in_memory().unwrap();
        let now = 1_750_000_000_i64;
        let day = 86_400_i64;

        let expired = make_sample(now - 184 * day, 1000, 100, 100);
        let boundary = make_sample(now - 183 * day, 2000, 200, 200);
        let recent = make_sample(now - 10 * day, 3000, 300, 300);

        db.insert_sample(&expired).unwrap();
        db.insert_sample(&boundary).unwrap();
        db.insert_sample(&recent).unwrap();

        let deleted = db.cleanup_retention(now, 183).unwrap();
        assert_eq!(deleted, 1);

        let remaining = db.query_since(0).unwrap();
        assert_eq!(remaining, vec![boundary, recent]);
    }

    #[test]
    fn test_wal_file_rw_and_ro() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "argus_test_{}_{}.db",
            std::process::id(),
            nanos
        ));

        let rw = Database::open_rw(&path).unwrap();
        let s = make_sample(1_700_001_000, 3500, 1_000_000, 500_000);
        rw.insert_sample(&s).unwrap();

        let ro = Database::open_ro(&path).unwrap();
        let rows = ro.query_since(0).unwrap();
        assert_eq!(rows, vec![s]);

        drop(ro);
        drop(rw);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[test]
    fn test_open_ro_missing_db_message() {
        let err = Database::open_ro("/nonexistent/argus_missing_12345.db")
            .err()
            .expect("expected error for missing db");
        assert!(err.contains("not found"));
    }
}
