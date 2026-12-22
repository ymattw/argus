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
        let path = path.as_ref();
        // Pre-create with default 0666 mode so process UMask (e.g. 0007 in
        // systemd -> 0660) governs permissions instead of SQLite's 0644,
        // which strips group-write needed by WAL `-shm` readers.
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|e| {
                format!("failed to open db '{}': {e}", path.display())
            })?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).map_err(|e| {
            format!("failed to open db '{}': {e}", path.display())
        })?;
        Self::configure_rw(&conn)?;
        Ok(Self { conn })
    }

    pub fn open_ro<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let path = path.as_ref();
        check_ro_access(path)?;
        let flags =
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).map_err(|e| {
            format!("failed to open db '{}' read-only: {e}", path.display())
        })?;
        Self::configure_ro(&conn)?;
        Ok(Self { conn })
    }

    #[cfg(test)]
    fn open_in_memory() -> Result<Self, String> {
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
        if samples.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("failed to begin transaction: {e}"))?;
        {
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
            for s in samples {
                let rx = i64::try_from(s.rx_bytes).unwrap_or(i64::MAX);
                let tx_b = i64::try_from(s.tx_bytes).unwrap_or(i64::MAX);
                let dr = i64::try_from(s.disk_read_bytes).unwrap_or(i64::MAX);
                let dw = i64::try_from(s.disk_write_bytes).unwrap_or(i64::MAX);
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
                    tx_b,
                    dr,
                    dw,
                ])
                .map_err(|e| format!("failed to insert sample: {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("failed to commit samples: {e}"))
    }

    /// Release unused page-cache memory back to the allocator.
    pub fn shrink_memory(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory");
    }

    pub fn cleanup_retention(
        &self,
        now_ts: i64,
        retention_days: u64,
    ) -> Result<usize, String> {
        let window_secs = retention_days.saturating_mul(86_400);
        let cutoff = now_ts
            .saturating_sub(i64::try_from(window_secs).unwrap_or(i64::MAX));
        self.conn
            .execute("DELETE FROM samples WHERE ts < ?1", params![cutoff])
            .map_err(|e| format!("failed to cleanup old samples: {e}"))
    }

    pub fn first_sample_ts(&self) -> Result<Option<i64>, String> {
        self.conn
            .query_row("SELECT MIN(ts) FROM samples", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map_err(|e| format!("failed to query first sample timestamp: {e}"))
    }

    pub fn last_sample_ts(&self) -> Result<Option<i64>, String> {
        self.conn
            .query_row("SELECT MAX(ts) FROM samples", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map_err(|e| format!("failed to query last sample timestamp: {e}"))
    }

    pub fn query_since(&self, start_ts: i64) -> Result<Vec<Sample>, String> {
        self.query_range(start_ts, i64::MAX)
    }

    pub fn query_range(
        &self,
        start_ts: i64,
        end_ts: i64,
    ) -> Result<Vec<Sample>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT ts, dt_sec, cpu_bp, steal_bp, mem_bp, swap_bp,
                        load1_x100, tcp_conns, rx_bytes, tx_bytes,
                        disk_read_bytes, disk_write_bytes
                 FROM samples
                 WHERE ts >= ?1 AND ts <= ?2
                 ORDER BY ts ASC",
            )
            .map_err(|e| format!("failed to prepare sample query: {e}"))?;

        let rows = stmt
            .query_map(params![start_ts, end_ts], |row| {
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
        let effective_end = if end_ts == i64::MAX {
            chrono::Utc::now().timestamp()
        } else {
            end_ts
        };
        let span = effective_end.saturating_sub(start_ts);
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

const ADM_FIX: &str = "Fix: add your user to group 'adm', then re-login:\n  sudo usermod -aG adm \"$USER\"";

fn check_ro_access(path: &Path) -> Result<(), String> {
    if let Err(e) = File::open(path) {
        return Err(match e.kind() {
            ErrorKind::NotFound => format!(
                "database '{}' not found\nFix: start the collector service or pass --db PATH:\n  sudo systemctl enable --now argus",
                path.display()
            ),
            ErrorKind::PermissionDenied => format!(
                "permission denied reading '{}'\n{ADM_FIX}",
                path.display()
            ),
            _ => format!("cannot open '{}': {e}", path.display()),
        });
    }

    let mut shm = PathBuf::from(path.as_os_str());
    shm.as_mut_os_string().push("-shm");
    if let Err(e) = OpenOptions::new().read(true).write(true).open(&shm) {
        if e.kind() == ErrorKind::PermissionDenied {
            return Err(format!(
                "permission denied on WAL index '{}'\n{ADM_FIX}",
                shm.display()
            ));
        }
    }
    Ok(())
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
    fn test_insert_query_and_last_ts() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(db.first_sample_ts().unwrap(), None);
        assert_eq!(db.last_sample_ts().unwrap(), None);

        let s1 = make_sample(1_700_000_000, 2500, 10_000, 5_000);
        let s2 = make_sample(1_700_000_060, 3200, 20_000, 8_000);
        let s3 = make_sample(1_700_000_120, 4100, 30_000, 9_000);
        db.insert_samples(&[s3, s2, s1]).unwrap();

        assert_eq!(db.first_sample_ts().unwrap(), Some(1_700_000_000));
        assert_eq!(db.last_sample_ts().unwrap(), Some(1_700_000_120));

        let all = db.query_since(0).unwrap();
        assert_eq!(all, vec![s1, s2, s3]);

        let recent = db.query_since(1_700_000_030).unwrap();
        assert_eq!(recent, vec![s2, s3]);

        let mid = db.query_range(1_700_000_000, 1_700_000_060).unwrap();
        assert_eq!(mid, vec![s1, s2]);

        let empty = db.query_range(1_699_000_000, 1_699_999_999).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn test_retention_183_days_cleanup() {
        let db = Database::open_in_memory().unwrap();
        let now = 1_750_000_000_i64;
        let day = 86_400_i64;

        let expired = make_sample(now - 184 * day, 1000, 100, 100);
        let boundary = make_sample(now - 183 * day, 2000, 200, 200);
        let recent = make_sample(now - 10 * day, 3000, 300, 300);

        db.insert_samples(&[expired, boundary, recent]).unwrap();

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
        rw.insert_samples(&[s]).unwrap();

        let ro = Database::open_ro(&path).unwrap();
        let rows = ro.query_since(0).unwrap();
        assert_eq!(rows, vec![s]);

        drop(ro);
        drop(rw);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }
}
