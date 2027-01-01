//! Performance & DBA querying catalog + telemetry snapshot helpers (`F6`).
//!
//! Provides curated DBA diagnostic queries for Oracle and Postgres (locking
//! sessions, top CPU sessions, top SQL, SGA/PGA & buffer cache memory, wait
//! events, long operations, storage/tablespaces, bloat/transactions) together
//! with lightweight terminal bar/sparkline formatting helpers.

use crate::db::connection::DbType;
use std::collections::VecDeque;

/// Maximum telemetry samples retained per session for `btop`-style sparklines.
pub const MAX_PERF_HISTORY: usize = 60;

/// Logical grouping for curated DBA diagnostic queries in `F6`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerfCategory {
    Core,
    Diagnostics,
    OsHost,
    Exadata,
}

impl PerfCategory {
    pub fn label(self) -> &'static str {
        match self {
            PerfCategory::Core => "CORE",
            PerfCategory::Diagnostics => "DIAG",
            PerfCategory::OsHost => "OS/HA",
            PerfCategory::Exadata => "EXADATA",
        }
    }
}

/// One curated DBA diagnostic query shown in the `F6` Performance tab.
#[derive(Debug, Clone, Copy)]
pub struct PerfQuerySpec {
    pub category: PerfCategory,
    pub badge: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub sql: &'static str,
    /// Optional fallback SQL when the primary view requires elevated dictionary
    /// privileges (`DBA_*`/`GV$*`/`V$CELL*` on Oracle), an optional extension
    /// (`pg_stat_statements`, `system_stats`), or a newer server version
    /// (`pg_stat_io` PG 16+, `pg_stat_checkpointer` PG 17+).
    pub fallback_sql: Option<&'static str>,
    /// Whether live `a` auto-refresh may re-run this query automatically.
    /// Heavy or cell-interconnect views (`V$CELL*`) set this to `false` so
    /// background polling never stalls the database or blocks the UI.
    pub allow_auto_refresh: bool,
}

/// Live health metrics displayed in the top graphical strip of `F6`.
#[derive(Debug, Clone, Default)]
pub struct PerfSnapshot {
    pub total_sessions: u64,
    pub active_sessions: u64,
    pub idle_in_tx_sessions: u64,
    pub blocked_sessions: u64,
    pub blocking_sessions: u64,
    pub max_active_secs: u64,
    pub cache_hit_pct: Option<f64>,
    pub mem_used_mb: Option<f64>,
    pub mem_total_mb: Option<f64>,
    pub mem_detail: String,
    /// Active sessions grouped by wait class (`CPU`, `User I/O`, `Lock`, ...).
    pub wait_breakdown: Vec<(String, u64)>,
    /// Cumulative physical read bytes counter (used for delta-based live speed).
    pub io_read_bytes_total: Option<u64>,
    /// Cumulative physical write bytes counter (used for delta-based live speed).
    pub io_write_bytes_total: Option<u64>,
    /// Live physical read speed in bytes/sec (from `V$SYSMETRIC` or counter delta).
    pub io_read_bytes_per_sec: Option<f64>,
    /// Live physical write speed in bytes/sec (from `V$SYSMETRIC` or counter delta).
    pub io_write_bytes_per_sec: Option<f64>,
    pub elapsed_ms: u64,
}

/// Rolling time-series history for `btop`-style sparklines in `F6`.
#[derive(Debug, Clone, Default)]
pub struct PerfHistory {
    pub active_series: VecDeque<u64>,
    pub blocked_series: VecDeque<u64>,
    pub cpu_wait_series: VecDeque<u64>,
    /// Combined read + write throughput in KB/s for the Disk I/O sparkline.
    pub io_total_kbps_series: VecDeque<u64>,
    /// Previous cumulative I/O counter sample `(timestamp, read_bytes, write_bytes)`.
    pub last_io_sample: Option<(std::time::Instant, Option<u64>, Option<u64>)>,
}

impl PerfHistory {
    pub fn record(&mut self, snap: &mut PerfSnapshot) {
        self.record_at(snap, std::time::Instant::now());
    }

    pub fn record_at(&mut self, snap: &mut PerfSnapshot, now: std::time::Instant) {
        Self::push_capped(&mut self.active_series, snap.active_sessions);
        Self::push_capped(&mut self.blocked_series, snap.blocked_sessions);
        let cpu_count = snap
            .wait_breakdown
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("CPU"))
            .map(|(_, v)| *v)
            .unwrap_or(snap.active_sessions);
        Self::push_capped(&mut self.cpu_wait_series, cpu_count);

        // Compute live read/write speeds from consecutive cumulative byte counters
        // when available (gives exact throughput over the refresh interval).
        if let Some((prev_t, prev_r, prev_w)) = self.last_io_sample {
            let dt = now.saturating_duration_since(prev_t).as_secs_f64();
            if dt >= 0.2 {
                if let (Some(curr), Some(prev)) = (snap.io_read_bytes_total, prev_r) {
                    if curr >= prev {
                        snap.io_read_bytes_per_sec = Some((curr - prev) as f64 / dt);
                    }
                }
                if let (Some(curr), Some(prev)) = (snap.io_write_bytes_total, prev_w) {
                    if curr >= prev {
                        snap.io_write_bytes_per_sec = Some((curr - prev) as f64 / dt);
                    }
                }
            }
        }
        if snap.io_read_bytes_total.is_some() || snap.io_write_bytes_total.is_some() {
            self.last_io_sample = Some((now, snap.io_read_bytes_total, snap.io_write_bytes_total));
        }

        if snap.io_read_bytes_per_sec.is_some() || snap.io_write_bytes_per_sec.is_some() {
            let total_bps = snap.io_read_bytes_per_sec.unwrap_or(0.0).max(0.0)
                + snap.io_write_bytes_per_sec.unwrap_or(0.0).max(0.0);
            let kbps = (total_bps / 1024.0).round() as u64;
            Self::push_capped(&mut self.io_total_kbps_series, kbps);
        }
    }

    fn push_capped(buf: &mut VecDeque<u64>, val: u64) {
        if buf.len() >= MAX_PERF_HISTORY {
            buf.pop_front();
        }
        buf.push_back(val);
    }

    pub fn active_slice(&self) -> Vec<u64> {
        self.active_series.iter().copied().collect()
    }

    pub fn blocked_slice(&self) -> Vec<u64> {
        self.blocked_series.iter().copied().collect()
    }

    pub fn io_slice(&self) -> Vec<u64> {
        self.io_total_kbps_series.iter().copied().collect()
    }
}

/// Format an I/O throughput rate in bytes/sec (e.g. `12.4 MB/s`, or `12.4M` in compact mode).
pub fn format_io_rate(bytes_per_sec: f64, compact: bool) -> String {
    let bps = if bytes_per_sec.is_finite() && bytes_per_sec > 0.0 {
        bytes_per_sec
    } else {
        0.0
    };
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    if compact {
        if bps >= GB {
            format!("{:.1}G/s", bps / GB)
        } else if bps >= MB {
            format!("{:.1}M/s", bps / MB)
        } else if bps >= KB {
            format!("{:.0}K/s", bps / KB)
        } else {
            format!("{:.0}B/s", bps)
        }
    } else if bps >= GB {
        format!("{:.1} GB/s", bps / GB)
    } else if bps >= MB {
        format!("{:.1} MB/s", bps / MB)
    } else if bps >= KB {
        format!("{:.1} KB/s", bps / KB)
    } else {
        format!("{:.0} B/s", bps)
    }
}

/// Render a high-resolution horizontal Unicode bar (`█████▋░░`) of `width` cells
/// for `ratio` in `0.0..=1.0` using 1/8th fractional block characters.
pub fn smooth_bar(ratio: f64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    const EIGHTHS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let clamped = if ratio.is_nan() {
        0.0
    } else {
        ratio.clamp(0.0, 1.0)
    };
    let total_eighths = (clamped * (width as f64) * 8.0).round() as usize;
    let full = (total_eighths / 8).min(width);
    let rem = total_eighths % 8;

    let mut out = String::with_capacity(width * 3);
    for _ in 0..full {
        out.push('█');
    }
    if full < width {
        if rem > 0 {
            out.push(EIGHTHS[rem]);
        } else {
            out.push('░');
        }
        for _ in (full + 1)..width {
            out.push('░');
        }
    }
    out
}

/// Classification of a numeric cell for inline bar rendering in the Performance table.
#[derive(Debug, Clone, PartialEq)]
pub enum CellBarKind {
    /// Percentage where higher means more saturated/hot (`USED_PCT`, `SHARE_PCT`, `DEAD_PCT`).
    HotPct(f64),
    /// Percentage where higher means healthier/further along (`CACHE_HIT_PCT`, `PCT_DONE`).
    GoodPct(f64),
    /// Magnitude scaled relative to the column maximum (`CPU_SEC`, `PGA_MB`, `WAIT_SECS`).
    Relative { ratio: f64 },
}

/// Inspect a column header + cell text and return an inline Unicode bar prefix
/// if the column is a performance percentage or primary resource metric.
pub fn classify_perf_cell(
    col_name: &str,
    raw_val: &str,
    col_max: Option<f64>,
) -> Option<(String, CellBarKind)> {
    let trimmed = raw_val.trim().trim_end_matches('%').trim();
    let val: f64 = trimmed.parse().ok()?;
    if !val.is_finite() {
        return None;
    }

    let upper = col_name.trim().to_ascii_uppercase();
    let is_pct = upper == "%"
        || upper.ends_with("_PCT")
        || upper.ends_with("PCT")
        || upper.contains("PERCENT")
        || upper.contains("HIT_RATIO");

    if is_pct {
        let pct = val.clamp(0.0, 100.0);
        let bar = smooth_bar(pct / 100.0, 8);
        let formatted = format!("{} {:>5.1}%", bar, pct);
        let good = upper.contains("HIT")
            || upper.contains("DONE")
            || upper.contains("IDX_USE")
            || upper.contains("OFFLOAD")
            || upper.contains("SAVED")
            || upper.contains("SCANNED")
            || upper.contains("FREE");
        let kind = if good {
            CellBarKind::GoodPct(pct)
        } else {
            CellBarKind::HotPct(pct)
        };
        return Some((formatted, kind));
    }

    let is_metric = matches!(
        upper.as_str(),
        "CPU_SEC"
            | "ELAPSED_SEC"
            | "TOTAL_SEC"
            | "WAIT_SECS"
            | "QUERY_SECS"
            | "XACT_SECS"
            | "TIME_WAITED_SEC"
            | "PGA_MB"
            | "PGA_MAX_MB"
            | "SIZE_MB"
            | "USED_MB"
            | "TOTAL_MB"
            | "DISK_READS"
            | "BUFFER_GETS"
            | "ELIGIBLE_MB"
            | "RETURNED_MB"
            | "INTERCONNECT_MB"
            | "SAVED_MB"
            | "TEMP_MB"
            | "WAL_MB"
            | "INDEX_MB"
            | "TABLE_MB"
            | "LAG_MB"
            | "READS"
            | "WRITES"
            | "EVICTIONS"
    );
    if is_metric {
        let max = col_max.unwrap_or(0.0);
        if max > 0.0 && val >= 0.0 {
            let ratio = (val / max).clamp(0.0, 1.0);
            let bar = smooth_bar(ratio, 6);
            return Some((
                format!("{} {}", bar, raw_val.trim()),
                CellBarKind::Relative { ratio },
            ));
        }
    }

    None
}

/// Compute per-column maximum numeric values (used to scale relative bars).
pub fn column_maxima(columns: &[String], rows: &[Vec<String>]) -> Vec<Option<f64>> {
    columns
        .iter()
        .enumerate()
        .map(|(col_idx, _)| {
            let mut max_val: Option<f64> = None;
            for row in rows {
                if let Some(cell) = row.get(col_idx) {
                    if let Ok(v) = cell.trim().trim_end_matches('%').trim().parse::<f64>() {
                        if v.is_finite() {
                            max_val = Some(match max_val {
                                Some(cur) => cur.max(v),
                                None => v,
                            });
                        }
                    }
                }
            }
            max_val
        })
        .collect()
}

/// Curated DBA diagnostic queries for the given database backend.
pub fn perf_queries_for(db_type: DbType) -> &'static [PerfQuerySpec] {
    match db_type {
        DbType::Oracle => &ORACLE_PERF_QUERIES,
        DbType::Postgres => &POSTGRES_PERF_QUERIES,
    }
}

pub static ORACLE_PERF_QUERIES: [PerfQuerySpec; 21] = [
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "LOCK",
        title: "Blocking & Waiting Sessions",
        description: "Sessions blocked on locks, their blocking SID, wait event, locked object and wait time",
        sql: "\
SELECT
  w.sid AS waiter_sid,
  w.serial# AS waiter_serial,
  w.username AS waiter_user,
  w.blocking_session AS blocker_sid,
  b.username AS blocker_user,
  b.status AS blocker_status,
  w.seconds_in_wait AS wait_secs,
  SUBSTR(w.event, 1, 64) AS wait_event,
  CASE
    WHEN o.object_name IS NOT NULL THEN o.owner || '.' || o.object_name
    ELSE NULL
  END AS locked_object,
  w.sql_id AS waiter_sql_id,
  b.sql_id AS blocker_sql_id,
  SUBSTR(w.machine, 1, 32) AS machine,
  SUBSTR(w.program, 1, 40) AS program
FROM v$session w
LEFT JOIN v$session b ON b.sid = w.blocking_session
LEFT JOIN all_objects o ON o.object_id = w.row_wait_obj#
WHERE w.blocking_session IS NOT NULL
   OR w.sid IN (SELECT blocking_session FROM v$session WHERE blocking_session IS NOT NULL)
ORDER BY w.blocking_session NULLS FIRST, w.seconds_in_wait DESC",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "CPU",
        title: "Top CPU Consuming Sessions",
        description: "Sessions ranked by cumulative CPU time used (v$sesstat + v$session)",
        sql: "\
SELECT
  s.sid,
  s.serial#,
  NVL(s.username, s.program) AS username,
  s.status,
  ROUND(st.value / 100, 2) AS cpu_sec,
  ROUND(RATIO_TO_REPORT(st.value) OVER () * 100, 1) AS share_pct,
  s.sql_id,
  CASE WHEN s.state != 'WAITING' THEN 'ON CPU' ELSE SUBSTR(s.event, 1, 64) END AS current_activity,
  s.last_call_et AS call_secs,
  SUBSTR(s.machine, 1, 32) AS machine,
  SUBSTR(s.program, 1, 40) AS program
FROM v$session s
JOIN v$sesstat st ON st.sid = s.sid
JOIN v$statname sn ON sn.statistic# = st.statistic#
WHERE sn.name = 'CPU used by this session'
  AND s.type != 'BACKGROUND'
  AND st.value > 0
ORDER BY st.value DESC",
        fallback_sql: Some(
            "\
SELECT
  s.sid,
  s.serial#,
  s.username,
  s.status,
  s.last_call_et AS query_secs,
  CASE WHEN s.state != 'WAITING' THEN 'ON CPU' ELSE s.wait_class END AS activity,
  SUBSTR(s.event, 1, 64) AS event,
  s.sql_id,
  SUBSTR(s.machine, 1, 32) AS machine,
  SUBSTR(s.program, 1, 40) AS program
FROM v$session s
WHERE s.type != 'BACKGROUND'
  AND s.status = 'ACTIVE'
ORDER BY s.last_call_et DESC",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "SQL",
        title: "Top SQL by CPU & Elapsed Time",
        description: "Heaviest cached statements in v$sql ranked by total CPU seconds",
        sql: "\
SELECT * FROM (
  SELECT
    sql_id,
    executions AS execs,
    ROUND(cpu_time / 1e6, 2) AS cpu_sec,
    ROUND(elapsed_time / 1e6, 2) AS elapsed_sec,
    ROUND(elapsed_time / NULLIF(executions, 0) / 1e3, 2) AS avg_ms,
    ROUND(RATIO_TO_REPORT(cpu_time) OVER () * 100, 1) AS share_pct,
    buffer_gets,
    disk_reads,
    rows_processed,
    parsing_schema_name AS schema_name,
    SUBSTR(REPLACE(sql_text, CHR(10), ' '), 1, 100) AS sql_preview
  FROM v$sql
  WHERE cpu_time > 0
  ORDER BY cpu_time DESC
) WHERE ROWNUM <= 30",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "MEM",
        title: "Memory Overview (SGA & PGA)",
        description: "Instance SGA pools and PGA allocation / in-use breakdown",
        sql: "\
SELECT
  'SGA: ' || name AS memory_area,
  ROUND(bytes / 1048576, 1) AS size_mb,
  ROUND(RATIO_TO_REPORT(bytes) OVER () * 100, 1) AS share_pct
FROM v$sgainfo
WHERE bytes > 0
UNION ALL
SELECT
  'PGA: ' || name AS memory_area,
  ROUND(value / 1048576, 1) AS size_mb,
  NULL AS share_pct
FROM v$pgastat
WHERE name IN (
  'aggregate PGA target parameter',
  'total PGA allocated',
  'total PGA inuse',
  'maximum PGA allocated',
  'over allocation count'
)",
        fallback_sql: Some(
            "\
SELECT
  name AS sga_component,
  ROUND(value / 1048576, 1) AS size_mb,
  ROUND(RATIO_TO_REPORT(value) OVER () * 100, 1) AS share_pct
FROM v$sga",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "PGA",
        title: "Top Memory Consuming Sessions (PGA)",
        description: "User sessions holding the largest PGA / UGA process memory",
        sql: "\
SELECT
  s.sid,
  s.serial#,
  NVL(s.username, s.program) AS username,
  s.status,
  ROUND(p.pga_used_mem / 1048576, 2) AS pga_mb,
  ROUND(p.pga_alloc_mem / 1048576, 2) AS pga_alloc_mb,
  ROUND(p.pga_max_mem / 1048576, 2) AS pga_max_mb,
  ROUND(RATIO_TO_REPORT(p.pga_used_mem) OVER () * 100, 1) AS share_pct,
  s.sql_id,
  SUBSTR(s.machine, 1, 32) AS machine,
  SUBSTR(s.program, 1, 40) AS program
FROM v$session s
JOIN v$process p ON p.addr = s.paddr
WHERE s.type != 'BACKGROUND'
ORDER BY p.pga_used_mem DESC",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "WAIT",
        title: "System Wait Events (Non-Idle)",
        description: "Cumulative non-idle wait classes & events ordered by time waited",
        sql: "\
SELECT * FROM (
  SELECT
    wait_class,
    event,
    total_waits,
    ROUND(time_waited_micro / 1e6, 2) AS time_waited_sec,
    ROUND(time_waited_micro / NULLIF(total_waits, 0) / 1e3, 2) AS avg_wait_ms,
    ROUND(RATIO_TO_REPORT(time_waited_micro) OVER () * 100, 1) AS wait_pct
  FROM v$system_event
  WHERE wait_class != 'Idle'
    AND time_waited_micro > 0
  ORDER BY time_waited_micro DESC
) WHERE ROWNUM <= 30",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "LONG",
        title: "Long Operations Progress (v$session_longops)",
        description: "Active and recent long-running table scans, sorts, backups and index builds",
        sql: "\
SELECT * FROM (
  SELECT
    sid,
    serial#,
    username,
    opname,
    target,
    ROUND(sofar * 100 / NULLIF(totalwork, 0), 1) AS pct_done,
    elapsed_seconds AS elapsed_sec,
    time_remaining AS rem_sec,
    sql_id,
    SUBSTR(message, 1, 100) AS message
  FROM v$session_longops
  WHERE totalwork > 0
  ORDER BY CASE WHEN time_remaining > 0 THEN 0 ELSE 1 END, start_time DESC
) WHERE ROWNUM <= 30",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "TBS",
        title: "Tablespace & Storage Usage",
        description: "Tablespace capacity, used MB and utilization percentage",
        sql: "\
SELECT
  m.tablespace_name,
  t.contents,
  ROUND(m.used_space * t.block_size / 1048576, 1) AS used_mb,
  ROUND(m.tablespace_size * t.block_size / 1048576, 1) AS total_mb,
  ROUND(m.used_percent, 1) AS used_pct
FROM dba_tablespace_usage_metrics m
JOIN dba_tablespaces t ON t.tablespace_name = m.tablespace_name
ORDER BY m.used_percent DESC",
        fallback_sql: Some(
            "\
SELECT
  t.tablespace_name,
  t.contents,
  t.status,
  ROUND(NVL(SUM(s.bytes), 0) / 1048576, 1) AS used_mb
FROM user_tablespaces t
LEFT JOIN user_segments s ON s.tablespace_name = t.tablespace_name
GROUP BY t.tablespace_name, t.contents, t.status
ORDER BY used_mb DESC",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "I/O",
        title: "Top Physical & Logical I/O SQL",
        description: "Statements driving the heaviest disk reads and buffer gets",
        sql: "\
SELECT * FROM (
  SELECT
    sql_id,
    disk_reads,
    buffer_gets,
    executions AS execs,
    ROUND(disk_reads / NULLIF(executions, 0), 1) AS disk_per_exec,
    ROUND((1 - disk_reads / NULLIF(buffer_gets, 0)) * 100, 1) AS cache_hit_pct,
    ROUND(elapsed_time / 1e6, 2) AS elapsed_sec,
    SUBSTR(REPLACE(sql_text, CHR(10), ' '), 1, 90) AS sql_preview
  FROM v$sql
  WHERE buffer_gets > 0
  ORDER BY disk_reads DESC, buffer_gets DESC
) WHERE ROWNUM <= 30",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "TXN",
        title: "Active Transactions & Undo Usage",
        description: "Open uncommitted transactions, undo blocks held and duration",
        sql: "\
SELECT
  s.sid,
  s.serial#,
  s.username,
  s.status,
  t.start_time,
  ROUND((SYSDATE - t.start_date) * 86400) AS xact_secs,
  t.used_ublk AS undo_blocks,
  t.used_urec AS undo_records,
  t.log_io,
  t.phy_io,
  s.sql_id,
  SUBSTR(s.program, 1, 40) AS program
FROM v$transaction t
JOIN v$session s ON s.taddr = t.addr
ORDER BY t.used_ublk DESC, t.start_date ASC",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    // --- Engine / System Diagnostics (no Diagnostics Pack required) ---
    PerfQuerySpec {
        category: PerfCategory::Diagnostics,
        badge: "RATE",
        title: "Live System Metrics (60s Rates)",
        description: "Real-time 60-second rates from v$sysmetric (IOPS, MB/s, CPU, parses, calls — no AWR pack)",
        sql: "\
SELECT
  metric_name,
  ROUND(value, 2) AS value,
  metric_unit AS unit,
  TO_CHAR(end_time, 'HH24:MI:SS') AS sampled_at
FROM v$sysmetric
WHERE group_id = 2
  AND metric_name IN (
    'Host CPU Utilization (%)',
    'Database CPU Time Ratio',
    'Database Wait Time Ratio',
    'Average Active Sessions',
    'Executions Per Sec',
    'User Calls Per Sec',
    'User Commits Per Sec',
    'Hard Parse Count Per Sec',
    'Physical Read Total Bytes Per Sec',
    'Physical Write Total Bytes Per Sec',
    'Physical Read Total IO Requests Per Sec',
    'Physical Write Total IO Requests Per Sec',
    'Redo Generated Per Sec',
    'Logical Reads Per Sec',
    'Network Traffic Volume Per Sec',
    'Logons Per Sec'
  )
ORDER BY metric_name",
        fallback_sql: Some(
            "\
SELECT name AS stat_name, value
FROM v$sysstat
WHERE name IN (
  'execute count',
  'user calls',
  'user commits',
  'parse count (hard)',
  'physical reads',
  'physical writes',
  'consistent gets',
  'db block gets',
  'redo size'
)
ORDER BY name",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Diagnostics,
        badge: "TIME",
        title: "DB Time Model (v$sys_time_model)",
        description: "Where instance DB Time is spent: CPU vs SQL execution vs hard parsing vs PL/SQL",
        sql: "\
WITH dbt AS (
  SELECT value AS db_time FROM v$sys_time_model WHERE stat_name = 'DB time'
)
SELECT
  m.stat_name,
  ROUND(m.value / 1e6, 2) AS total_sec,
  ROUND(m.value * 100 / NULLIF((SELECT db_time FROM dbt), 0), 1) AS share_pct
FROM v$sys_time_model m
WHERE m.value > 0
ORDER BY m.value DESC",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Diagnostics,
        badge: "TEMP",
        title: "Active TEMP Segment Usage",
        description: "Sessions consuming TEMP tablespace for sorts, hash joins, and temporary LOBs",
        sql: "\
SELECT
  s.sid,
  s.serial#,
  s.username,
  s.osuser,
  s.machine,
  u.tablespace,
  u.segtype,
  ROUND(SUM(u.blocks * p.block_size) / 1048576, 1) AS temp_mb,
  s.sql_id,
  SUBSTR(s.program, 1, 36) AS program
FROM v$tempseg_usage u
JOIN v$session s ON s.saddr = u.session_addr
CROSS JOIN (SELECT TO_NUMBER(value) AS block_size FROM v$parameter WHERE name = 'db_block_size') p
GROUP BY s.sid, s.serial#, s.username, s.osuser, s.machine, u.tablespace, u.segtype, s.sql_id, s.program
ORDER BY temp_mb DESC",
        fallback_sql: Some(
            "\
SELECT
  tablespace_name,
  total_blocks,
  used_blocks,
  free_blocks,
  ROUND(used_blocks * 100 / NULLIF(total_blocks, 0), 1) AS used_pct
FROM v$sort_segment
ORDER BY used_blocks DESC",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Diagnostics,
        badge: "LIM",
        title: "Resource Limits & High-Water Marks",
        description: "Current vs peak utilization against configured limits (processes, sessions, locks)",
        sql: "\
SELECT
  resource_name,
  current_utilization AS current_val,
  max_utilization AS peak_val,
  limit_value,
  CASE
    WHEN REGEXP_LIKE(TRIM(limit_value), '^[0-9]+$') AND TO_NUMBER(TRIM(limit_value)) > 0
      THEN ROUND(current_utilization * 100 / TO_NUMBER(TRIM(limit_value)), 1)
    ELSE NULL
  END AS util_pct,
  CASE
    WHEN REGEXP_LIKE(TRIM(limit_value), '^[0-9]+$') AND TO_NUMBER(TRIM(limit_value)) > 0
      THEN ROUND(max_utilization * 100 / TO_NUMBER(TRIM(limit_value)), 1)
    ELSE NULL
  END AS hwm_pct
FROM v$resource_limit
WHERE max_utilization > 0
ORDER BY util_pct DESC NULLS LAST, max_utilization DESC",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    // --- OS & RAC / HA ---
    PerfQuerySpec {
        category: PerfCategory::OsHost,
        badge: "OS",
        title: "Host OS CPU, Load & Memory (v$osstat)",
        description: "Operating system CPU load, busy/iowait/sys time, and physical RAM from v$osstat",
        sql: "\
SELECT
  stat_name AS os_metric,
  CASE
    WHEN stat_name LIKE '%BYTES%' THEN ROUND(value / 1073741824, 2)
    WHEN stat_name LIKE '%TIME%'  THEN ROUND(value / 100, 1)
    ELSE ROUND(value, 2)
  END AS value,
  CASE
    WHEN stat_name LIKE '%BYTES%' THEN 'GB'
    WHEN stat_name LIKE '%TIME%'  THEN 'sec'
    ELSE ''
  END AS unit,
  comments
FROM v$osstat
WHERE stat_name IN (
  'NUM_CPUS',
  'NUM_CPU_CORES',
  'NUM_CPU_SOCKETS',
  'LOAD',
  'BUSY_TIME',
  'IDLE_TIME',
  'USER_TIME',
  'SYS_TIME',
  'IOWAIT_TIME',
  'PHYSICAL_MEMORY_BYTES',
  'FREE_MEMORY_BYTES',
  'VM_IN_BYTES',
  'VM_OUT_BYTES'
)
UNION ALL
SELECT
  'HOST_CPU_BUSY_PCT' AS os_metric,
  ROUND(
    SUM(CASE WHEN stat_name = 'BUSY_TIME' THEN value ELSE 0 END) * 100 /
    NULLIF(SUM(CASE WHEN stat_name IN ('BUSY_TIME', 'IDLE_TIME') THEN value ELSE 0 END), 0),
    1
  ) AS value,
  '%' AS unit,
  'Cumulative host CPU busy percentage (BUSY / (BUSY + IDLE))' AS comments
FROM v$osstat
WHERE stat_name IN ('BUSY_TIME', 'IDLE_TIME')",
        fallback_sql: Some(
            "\
SELECT 'SERVER_HOST' AS os_metric, SYS_CONTEXT('USERENV', 'SERVER_HOST') AS value, 'grant SELECT on V$OSSTAT for CPU/RAM' AS note FROM dual
UNION ALL
SELECT 'INSTANCE_NAME', SYS_CONTEXT('USERENV', 'INSTANCE_NAME'), 'current instance' FROM dual
UNION ALL
SELECT 'INSTANCE_ID', SYS_CONTEXT('USERENV', 'INSTANCE'), 'RAC instance number' FROM dual
UNION ALL
SELECT 'SERVICE_NAME', SYS_CONTEXT('USERENV', 'SERVICE_NAME'), 'connected HA service' FROM dual
UNION ALL
SELECT 'OS_USER', SYS_CONTEXT('USERENV', 'OS_USER'), 'your sign-on OS user' FROM dual
UNION ALL
SELECT 'CLIENT_HOST', SYS_CONTEXT('USERENV', 'HOST'), 'your sign-on machine' FROM dual",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::OsHost,
        badge: "RAC",
        title: "RAC / HA Cluster Nodes & Session Load",
        description: "Per-node RAC instance status, host name, uptime, and active/total session distribution",
        sql: "\
SELECT
  i.inst_id,
  i.instance_name,
  i.host_name,
  i.status,
  i.database_status AS db_status,
  i.version,
  TO_CHAR(i.startup_time, 'YYYY-MM-DD HH24:MI') AS started_at,
  COUNT(s.sid) AS user_sessions,
  NVL(SUM(CASE WHEN s.status = 'ACTIVE' THEN 1 ELSE 0 END), 0) AS active_sessions
FROM gv$instance i
LEFT JOIN gv$session s ON s.inst_id = i.inst_id AND s.type != 'BACKGROUND'
GROUP BY i.inst_id, i.instance_name, i.host_name, i.status, i.database_status, i.version, i.startup_time
ORDER BY i.inst_id",
        fallback_sql: Some(
            "\
SELECT
  SYS_CONTEXT('USERENV', 'INSTANCE') AS inst_id,
  SYS_CONTEXT('USERENV', 'INSTANCE_NAME') AS instance_name,
  SYS_CONTEXT('USERENV', 'SERVER_HOST') AS host_name,
  SYS_CONTEXT('USERENV', 'SERVICE_NAME') AS service_name,
  'grant SELECT on GV$INSTANCE for full RAC view' AS note
FROM dual",
        ),
        allow_auto_refresh: true,
    },
    // --- Oracle Exadata ---
    PerfQuerySpec {
        category: PerfCategory::Exadata,
        badge: "EXA",
        title: "Exadata Smart Scan Offload by SQL",
        description: "Top SQL eligible for Exadata cell offload, interconnect bytes returned, and % data saved",
        sql: "\
SELECT * FROM (
  SELECT
    sql_id,
    executions AS execs,
    ROUND(io_cell_offload_eligible_bytes / 1048576, 1) AS eligible_mb,
    ROUND(io_cell_offload_returned_bytes / 1048576, 1) AS returned_mb,
    ROUND(io_interconnect_bytes / 1048576, 1) AS interconnect_mb,
    ROUND(
      (1 - (io_cell_offload_returned_bytes / NULLIF(io_cell_offload_eligible_bytes, 0))) * 100,
      1
    ) AS offload_saved_pct,
    ROUND(elapsed_time / 1e6, 2) AS elapsed_sec,
    SUBSTR(REPLACE(sql_text, CHR(10), ' '), 1, 80) AS sql_preview
  FROM v$sql
  WHERE io_cell_offload_eligible_bytes > 0
  ORDER BY io_cell_offload_eligible_bytes DESC
) WHERE ROWNUM <= 30",
        fallback_sql: Some(
            "\
SELECT
  'Exadata Smart Scan SQL stats unavailable' AS status,
  'Requires V$SQL with Exadata offload columns (non-Exadata or missing SELECT_CATALOG_ROLE)' AS detail
FROM dual",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Exadata,
        badge: "EXA",
        title: "Exadata Offload, Storage Index & Flash Totals",
        description: "Instance-wide Exadata Smart Scan offload, Storage Index I/O savings, and Flash Cache hits",
        sql: "\
SELECT
  name AS exadata_stat,
  CASE
    WHEN name LIKE '%bytes%' THEN ROUND(value / 1048576, 1)
    ELSE value
  END AS value,
  CASE
    WHEN name LIKE '%bytes%' THEN 'MB'
    ELSE 'count'
  END AS unit
FROM v$sysstat
WHERE name IN (
  'cell physical IO bytes eligible for predicate offload',
  'cell physical IO interconnect bytes returned by smart scan',
  'cell physical IO bytes saved by storage index',
  'cell physical IO bytes saved by columnar cache',
  'cell physical IO interconnect bytes',
  'cell flash cache read hits',
  'cell scans',
  'cell blocks processed by cache layer',
  'cell blocks processed by txn layer',
  'cell blocks processed by data layer'
)
UNION ALL
SELECT
  'Smart Scan Offload Efficiency (%)' AS exadata_stat,
  ROUND(
    (1 - (
      SUM(CASE WHEN name = 'cell physical IO interconnect bytes returned by smart scan' THEN value ELSE 0 END) /
      NULLIF(SUM(CASE WHEN name = 'cell physical IO bytes eligible for predicate offload' THEN value ELSE 0 END), 0)
    )) * 100,
    1
  ) AS value,
  '%' AS unit
FROM v$sysstat
WHERE name IN (
  'cell physical IO bytes eligible for predicate offload',
  'cell physical IO interconnect bytes returned by smart scan'
)",
        fallback_sql: Some(
            "\
SELECT
  'Exadata V$SYSSTAT metrics unavailable' AS status,
  'Ask DBA for GRANT SELECT_CATALOG_ROLE (or SELECT ON V_$SYSSTAT)' AS detail
FROM dual",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Exadata,
        badge: "CELL",
        title: "Exadata Cell Wait Events",
        description: "Cell-specific wait events (cell smart table scan, single/multiblock physical read, flash keep)",
        sql: "\
SELECT * FROM (
  SELECT
    wait_class,
    event,
    total_waits,
    ROUND(time_waited_micro / 1e6, 2) AS time_waited_sec,
    ROUND(time_waited_micro / NULLIF(total_waits, 0) / 1e3, 2) AS avg_wait_ms,
    ROUND(RATIO_TO_REPORT(time_waited_micro) OVER () * 100, 1) AS wait_pct
  FROM v$system_event
  WHERE LOWER(event) LIKE 'cell%'
    AND time_waited_micro > 0
  ORDER BY time_waited_micro DESC
) WHERE ROWNUM <= 30",
        fallback_sql: Some(
            "\
SELECT
  'Exadata cell wait events unavailable' AS status,
  'Requires SELECT on V$SYSTEM_EVENT (0 rows on non-Exadata systems)' AS detail
FROM dual",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Exadata,
        badge: "CELL",
        title: "Exadata Storage Cells (v$cell)",
        description: "Storage servers serving this instance (manual refresh — avoids polling cell interconnect)",
        sql: "\
SELECT * FROM (
  SELECT cell_path, cell_hashval, cell_type
  FROM v$cell
  ORDER BY cell_path
) WHERE ROWNUM <= 50",
        fallback_sql: Some(
            "\
SELECT
  'V$CELL unavailable' AS status,
  'Not an Exadata system or missing SELECT on V$CELL' AS detail
FROM dual",
        ),
        allow_auto_refresh: false,
    },
    PerfQuerySpec {
        category: PerfCategory::Exadata,
        badge: "CELL",
        title: "Exadata Cell I/O Reasons (v$cell_ioreason)",
        description: "Storage cell I/O breakdown by reason (manual refresh — falls back to v$sysstat cell stats)",
        sql: "\
SELECT * FROM (
  SELECT * FROM v$cell_ioreason
) WHERE ROWNUM <= 50",
        fallback_sql: Some(
            "\
SELECT
  name AS cell_stat,
  ROUND(value / 1048576, 1) AS size_mb
FROM v$sysstat
WHERE LOWER(name) LIKE 'cell%bytes%'
  AND value > 0
ORDER BY value DESC",
        ),
        allow_auto_refresh: false,
    },
];

pub static POSTGRES_PERF_QUERIES: [PerfQuerySpec; 18] = [
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "LOCK",
        title: "Blocking & Waiting Locks",
        description: "Blocked backends paired with their blocking PIDs, lock duration and queries",
        sql: "\
SELECT
  w.pid AS blocked_pid,
  w.usename AS blocked_user,
  EXTRACT(EPOCH FROM (clock_timestamp() - w.query_start))::bigint AS wait_secs,
  w.wait_event_type || ':' || COALESCE(w.wait_event, '?') AS waiting_on,
  b.pid AS blocker_pid,
  b.usename AS blocker_user,
  b.state AS blocker_state,
  LEFT(REPLACE(w.query, E'\\n', ' '), 80) AS blocked_query,
  LEFT(REPLACE(b.query, E'\\n', ' '), 80) AS blocker_query
FROM pg_stat_activity w
JOIN LATERAL unnest(pg_blocking_pids(w.pid)) AS bp(pid) ON TRUE
JOIN pg_stat_activity b ON b.pid = bp.pid
ORDER BY wait_secs DESC NULLS LAST",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "CPU",
        title: "Active & CPU Consuming Sessions",
        description: "Running backends ordered by active query runtime and wait state",
        sql: "\
SELECT
  pid,
  usename AS username,
  state,
  CASE
    WHEN wait_event_type IS NULL AND state = 'active' THEN 'ON CPU'
    ELSE COALESCE(wait_event_type || ':' || wait_event, state)
  END AS activity,
  GREATEST(EXTRACT(EPOCH FROM (clock_timestamp() - query_start))::numeric(12,1), 0) AS query_secs,
  GREATEST(EXTRACT(EPOCH FROM (clock_timestamp() - xact_start))::numeric(12,1), 0) AS xact_secs,
  LEFT(application_name, 32) AS app,
  LEFT(COALESCE(NULLIF(client_hostname, ''), host(client_addr), 'local'), 24) AS client,
  LEFT(REPLACE(query, E'\\n', ' '), 100) AS sql_preview
FROM pg_stat_activity
WHERE datname = current_database()
  AND pid <> pg_backend_pid()
  AND state IS NOT NULL
  AND state <> 'idle'
ORDER BY query_secs DESC NULLS LAST",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "SQL",
        title: "Top SQL by Execution Time (pg_stat_statements)",
        description: "Heaviest statements by total execution time, average latency and cache hit ratio",
        sql: "\
SELECT
  calls,
  ROUND((total_exec_time / 1000.0)::numeric, 2) AS total_sec,
  ROUND(mean_exec_time::numeric, 2) AS avg_ms,
  ROUND((total_exec_time * 100.0 / NULLIF(SUM(total_exec_time) OVER (), 0))::numeric, 1) AS share_pct,
  rows,
  ROUND((shared_blks_hit * 100.0 / NULLIF(shared_blks_hit + shared_blks_read, 0))::numeric, 1) AS cache_hit_pct,
  LEFT(REPLACE(query, E'\\n', ' '), 100) AS sql_preview
FROM pg_stat_statements
ORDER BY total_exec_time DESC
LIMIT 30",
        fallback_sql: Some(
            "\
SELECT
  pid,
  usename AS username,
  state,
  GREATEST(EXTRACT(EPOCH FROM (clock_timestamp() - query_start))::numeric(12,2), 0) AS elapsed_sec,
  'enable pg_stat_statements for historical top SQL' AS note,
  LEFT(REPLACE(query, E'\\n', ' '), 100) AS sql_preview
FROM pg_stat_activity
WHERE datname = current_database()
  AND pid <> pg_backend_pid()
ORDER BY query_start ASC NULLS LAST
LIMIT 30",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "MEM",
        title: "Memory Settings & Buffer Cache Health",
        description: "Configured Postgres memory parameters alongside live cache hit & temp spill stats",
        sql: "\
SELECT
  name AS metric,
  CASE
    WHEN unit = '8kB' THEN pg_size_pretty(setting::bigint * 8192)
    WHEN unit = 'kB'  THEN pg_size_pretty(setting::bigint * 1024)
    WHEN unit = 'MB'  THEN pg_size_pretty(setting::bigint * 1048576)
    WHEN unit = 'B'   THEN pg_size_pretty(setting::bigint)
    ELSE setting || COALESCE(' ' || unit, '')
  END AS current_value,
  short_desc AS description
FROM pg_settings
WHERE name IN (
  'shared_buffers',
  'effective_cache_size',
  'work_mem',
  'maintenance_work_mem',
  'temp_buffers',
  'wal_buffers',
  'max_connections'
)
UNION ALL
SELECT
  'buffer_cache_hit_pct',
  ROUND(COALESCE(blks_hit * 100.0 / NULLIF(blks_hit + blks_read, 0), 100.0), 2)::text || '%',
  'Current database shared buffer cache hit ratio'
FROM pg_stat_database WHERE datname = current_database()
UNION ALL
SELECT
  'temp_bytes_spilled',
  pg_size_pretty(temp_bytes) || ' (' || temp_files || ' files)',
  'Disk spill when sorts/hashes exceed work_mem'
FROM pg_stat_database WHERE datname = current_database()
UNION ALL
SELECT
  'deadlocks_total',
  deadlocks::text,
  'Cumulative deadlocks detected in current database'
FROM pg_stat_database WHERE datname = current_database()",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "TXN",
        title: "Long & Idle-in-Transaction Sessions",
        description: "Open transactions holding XIDs/snapshots that block VACUUM and retain locks",
        sql: "\
SELECT
  pid,
  usename AS username,
  state,
  GREATEST(EXTRACT(EPOCH FROM (clock_timestamp() - xact_start))::numeric(12,1), 0) AS xact_secs,
  GREATEST(EXTRACT(EPOCH FROM (clock_timestamp() - state_change))::numeric(12,1), 0) AS state_secs,
  backend_xid::text AS xid,
  backend_xmin::text AS xmin_horizon,
  LEFT(application_name, 32) AS app,
  LEFT(REPLACE(query, E'\\n', ' '), 90) AS last_query
FROM pg_stat_activity
WHERE datname = current_database()
  AND pid <> pg_backend_pid()
  AND xact_start IS NOT NULL
ORDER BY xact_secs DESC",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "WAIT",
        title: "Active Wait Events Breakdown",
        description: "Current sessions grouped by wait_event_type and wait_event",
        sql: "\
SELECT
  COALESCE(wait_event_type, 'CPU') AS wait_type,
  LEFT(COALESCE(wait_event, 'Running on CPU'), 64) AS wait_event,
  state,
  COUNT(*)::bigint AS sessions,
  ROUND((COUNT(*) * 100.0 / NULLIF(SUM(COUNT(*)) OVER (), 0))::numeric, 1) AS share_pct,
  COALESCE(MAX(EXTRACT(EPOCH FROM (clock_timestamp() - state_change)))::bigint, 0) AS max_state_secs
FROM pg_stat_activity
WHERE datname = current_database()
  AND pid <> pg_backend_pid()
  AND state IS NOT NULL
  AND state <> 'idle'
GROUP BY 1, 2, 3
ORDER BY sessions DESC, max_state_secs DESC",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "SIZE",
        title: "Largest Tables & Indexes (Storage)",
        description: "Top 30 relations by total disk footprint (heap + TOAST + indexes)",
        sql: "\
SELECT
  LEFT(n.nspname || '.' || c.relname, 80) AS relation,
  ROUND(pg_total_relation_size(c.oid) / 1048576.0, 1) AS total_mb,
  ROUND(pg_table_size(c.oid) / 1048576.0, 1) AS table_mb,
  ROUND(pg_indexes_size(c.oid) / 1048576.0, 1) AS index_mb,
  ROUND((pg_total_relation_size(c.oid) * 100.0 / NULLIF(pg_database_size(current_database()), 0))::numeric, 1) AS used_pct,
  GREATEST(c.reltuples::bigint, 0) AS est_rows
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p', 'm')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
ORDER BY pg_total_relation_size(c.oid) DESC
LIMIT 30",
        fallback_sql: None,
        allow_auto_refresh: false,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "VAC",
        title: "Dead Tuples & Autovacuum Health",
        description: "Tables with dead-tuple bloat needing VACUUM / ANALYZE attention",
        sql: "\
SELECT
  LEFT(schemaname || '.' || relname, 80) AS table_name,
  n_live_tup AS live_rows,
  n_dead_tup AS dead_rows,
  ROUND((n_dead_tup * 100.0 / NULLIF(n_live_tup + n_dead_tup, 0))::numeric, 1) AS dead_pct,
  COALESCE(TO_CHAR(GREATEST(last_vacuum, last_autovacuum), 'YYYY-MM-DD HH24:MI'), 'never') AS last_vacuum,
  COALESCE(TO_CHAR(GREATEST(last_analyze, last_autoanalyze), 'YYYY-MM-DD HH24:MI'), 'never') AS last_analyze,
  autovacuum_count AS autovacs
FROM pg_stat_user_tables
ORDER BY n_dead_tup DESC, dead_pct DESC NULLS LAST
LIMIT 30",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "I/O",
        title: "Table Sequential Scans & Buffer Cache I/O",
        description: "Tables with heavy sequential scans (missing indexes?) or disk block reads",
        sql: "\
SELECT
  LEFT(s.schemaname || '.' || s.relname, 80) AS table_name,
  s.seq_scan,
  COALESCE(s.idx_scan, 0) AS idx_scan,
  ROUND((COALESCE(s.idx_scan, 0) * 100.0 / NULLIF(s.seq_scan + COALESCE(s.idx_scan, 0), 0))::numeric, 1) AS idx_use_pct,
  io.heap_blks_read AS disk_blks,
  io.heap_blks_hit AS cache_blks,
  ROUND((io.heap_blks_hit * 100.0 / NULLIF(io.heap_blks_hit + io.heap_blks_read, 0))::numeric, 1) AS cache_hit_pct,
  s.n_live_tup AS live_rows
FROM pg_stat_user_tables s
JOIN pg_statio_user_tables io ON io.relid = s.relid
WHERE (s.seq_scan + COALESCE(s.idx_scan, 0) + io.heap_blks_read + io.heap_blks_hit) > 0
ORDER BY io.heap_blks_read DESC, s.seq_scan DESC
LIMIT 30",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Core,
        badge: "CONN",
        title: "Connection Pool Utilization by User & App",
        description: "Backend count grouped by user, application and state vs max_connections",
        sql: "\
WITH maxc AS (
  SELECT setting::numeric AS max_conn FROM pg_settings WHERE name = 'max_connections'
)
SELECT
  COALESCE(usename, '(bg)') AS username,
  LEFT(COALESCE(NULLIF(application_name, ''), '(none)'), 32) AS app,
  COALESCE(state, 'background') AS state,
  COUNT(*)::bigint AS connections,
  ROUND((COUNT(*) * 100.0 / NULLIF((SELECT max_conn FROM maxc), 0))::numeric, 1) AS conn_pct
FROM pg_stat_activity
WHERE datname = current_database()
GROUP BY 1, 2, 3
ORDER BY connections DESC",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    // --- Engine / Storage Diagnostics ---
    PerfQuerySpec {
        category: PerfCategory::Diagnostics,
        badge: "IO+",
        title: "Low-Level I/O Profile (pg_stat_io)",
        description: "PG 16+ I/O breakdown by backend_type, object & context (reads, writes, evictions, hits)",
        sql: "\
SELECT
  backend_type,
  object,
  context,
  COALESCE(reads, 0) AS reads,
  COALESCE(writes, 0) AS writes,
  COALESCE(writebacks, 0) AS writebacks,
  COALESCE(hits, 0) AS hits,
  COALESCE(evictions, 0) AS evictions,
  ROUND(
    (COALESCE(hits, 0) * 100.0 / NULLIF(COALESCE(hits, 0) + COALESCE(reads, 0), 0))::numeric,
    1
  ) AS cache_hit_pct
FROM pg_stat_io
WHERE COALESCE(reads, 0) + COALESCE(writes, 0) + COALESCE(hits, 0) + COALESCE(evictions, 0) > 0
ORDER BY reads DESC, writes DESC, evictions DESC",
        fallback_sql: Some(
            "\
SELECT
  datname AS database,
  blks_read AS reads,
  blks_hit AS hits,
  ROUND((blks_hit * 100.0 / NULLIF(blks_hit + blks_read, 0))::numeric, 1) AS cache_hit_pct,
  temp_files,
  ROUND(temp_bytes / 1048576.0, 1) AS temp_mb,
  'pg_stat_io requires PostgreSQL 16+' AS note
FROM pg_stat_database
WHERE datname IS NOT NULL
ORDER BY blks_read DESC",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Diagnostics,
        badge: "CKPT",
        title: "Checkpointer & Bgwriter Health",
        description: "Timed vs requested checkpoints, sync/write latency (PG 17 pg_stat_checkpointer, fallback bgwriter)",
        sql: "\
SELECT
  'checkpoints_timed' AS metric, num_timed::text AS value, 'Scheduled checkpoints' AS detail FROM pg_stat_checkpointer
UNION ALL
SELECT 'checkpoints_requested', num_requested::text, 'High value suggests max_wal_size is too low' FROM pg_stat_checkpointer
UNION ALL
SELECT 'avg_write_ms', ROUND((write_time / NULLIF(num_timed + num_requested, 0))::numeric, 2)::text, 'Average checkpoint write duration (ms)' FROM pg_stat_checkpointer
UNION ALL
SELECT 'avg_sync_ms', ROUND((sync_time / NULLIF(num_timed + num_requested, 0))::numeric, 2)::text, 'Average checkpoint fsync duration (ms)' FROM pg_stat_checkpointer
UNION ALL
SELECT 'buffers_written', buffers_written::text, 'Buffers flushed by checkpointer' FROM pg_stat_checkpointer
UNION ALL
SELECT 'bgwriter_buffers_clean', buffers_clean::text, 'Buffers written by background writer' FROM pg_stat_bgwriter
UNION ALL
SELECT 'bgwriter_maxwritten_clean', maxwritten_clean::text, 'Times bgwriter hit lru_maxpages cap' FROM pg_stat_bgwriter",
        fallback_sql: Some(
            "\
SELECT 'checkpoints_timed' AS metric, checkpoints_timed::text AS value, 'Scheduled checkpoints (pg_stat_bgwriter)' AS detail FROM pg_stat_bgwriter
UNION ALL
SELECT 'checkpoints_requested', checkpoints_req::text, 'High value suggests max_wal_size is too low' FROM pg_stat_bgwriter
UNION ALL
SELECT 'avg_write_ms', ROUND((checkpoint_write_time / NULLIF(checkpoints_timed + checkpoints_req, 0))::numeric, 2)::text, 'Average checkpoint write duration (ms)' FROM pg_stat_bgwriter
UNION ALL
SELECT 'avg_sync_ms', ROUND((checkpoint_sync_time / NULLIF(checkpoints_timed + checkpoints_req, 0))::numeric, 2)::text, 'Average checkpoint fsync duration (ms)' FROM pg_stat_bgwriter
UNION ALL
SELECT 'buffers_checkpoint', buffers_checkpoint::text, 'Buffers written during checkpoints' FROM pg_stat_bgwriter
UNION ALL
SELECT 'buffers_clean', buffers_clean::text, 'Buffers written by background writer' FROM pg_stat_bgwriter
UNION ALL
SELECT 'buffers_backend', buffers_backend::text, 'Buffers written directly by backends' FROM pg_stat_bgwriter",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Diagnostics,
        badge: "WAL",
        title: "WAL Generation & Buffer Pressure",
        description: "Cluster WAL volume, full-page images, and wal_buffers_full flushes (PG 14+)",
        sql: "\
SELECT
  wal_records,
  wal_fpi AS full_page_images,
  ROUND(wal_bytes / 1048576.0, 1) AS wal_mb,
  wal_buffers_full,
  wal_write,
  wal_sync,
  TO_CHAR(stats_reset, 'YYYY-MM-DD HH24:MI') AS stats_reset
FROM pg_stat_wal",
        fallback_sql: Some(
            "\
SELECT
  name AS wal_setting,
  setting || COALESCE(' ' || unit, '') AS value,
  short_desc AS description
FROM pg_settings
WHERE name IN ('wal_level', 'wal_buffers', 'max_wal_size', 'min_wal_size', 'checkpoint_timeout', 'synchronous_commit')
ORDER BY name",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Diagnostics,
        badge: "PROG",
        title: "Live Maintenance Progress (VACUUM / INDEX)",
        description: "Real-time progress of active VACUUM, CREATE INDEX, and ANALYZE jobs",
        sql: "\
SELECT
  'VACUUM' AS op,
  pid,
  COALESCE(relid::regclass::text, '') AS relation,
  phase,
  ROUND((heap_blks_scanned * 100.0 / NULLIF(heap_blks_total, 0))::numeric, 1) AS pct_done,
  heap_blks_scanned || '/' || heap_blks_total AS progress
FROM pg_stat_progress_vacuum
UNION ALL
SELECT
  'CREATE INDEX' AS op,
  pid,
  COALESCE(relid::regclass::text, '') AS relation,
  phase,
  ROUND((blocks_done * 100.0 / NULLIF(blocks_total, 0))::numeric, 1) AS pct_done,
  blocks_done || '/' || blocks_total AS progress
FROM pg_stat_progress_create_index
UNION ALL
SELECT
  'ANALYZE' AS op,
  pid,
  COALESCE(relid::regclass::text, '') AS relation,
  phase,
  ROUND((sample_blks_scanned * 100.0 / NULLIF(sample_blks_total, 0))::numeric, 1) AS pct_done,
  sample_blks_scanned || '/' || sample_blks_total AS progress
FROM pg_stat_progress_analyze",
        fallback_sql: Some(
            "\
SELECT
  'VACUUM' AS op,
  pid,
  COALESCE(relid::regclass::text, '') AS relation,
  phase,
  ROUND((heap_blks_scanned * 100.0 / NULLIF(heap_blks_total, 0))::numeric, 1) AS pct_done
FROM pg_stat_progress_vacuum",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::Diagnostics,
        badge: "UIDX",
        title: "Unused & Low-Usage Indexes",
        description: "Non-unique indexes with zero or very few scans consuming disk & write overhead",
        sql: "\
SELECT
  LEFT(s.schemaname || '.' || s.relname, 50) AS table_name,
  LEFT(s.indexrelname, 50) AS index_name,
  s.idx_scan AS scans,
  ROUND(pg_relation_size(s.indexrelid) / 1048576.0, 2) AS index_mb,
  ROUND(pg_table_size(s.relid) / 1048576.0, 2) AS table_mb
FROM pg_stat_user_indexes s
JOIN pg_index i ON i.indexrelid = s.indexrelid
WHERE NOT i.indisunique
  AND NOT i.indisprimary
  AND pg_relation_size(s.indexrelid) > 65536
ORDER BY s.idx_scan ASC, pg_relation_size(s.indexrelid) DESC
LIMIT 30",
        fallback_sql: None,
        allow_auto_refresh: false,
    },
    PerfQuerySpec {
        category: PerfCategory::Diagnostics,
        badge: "LCK+",
        title: "Lock Summary by Type & Mode (pg_locks)",
        description: "Aggregate view of all granted and waiting locks across the current database",
        sql: "\
SELECT
  l.locktype,
  l.mode,
  CASE WHEN l.granted THEN 'GRANTED' ELSE 'WAITING' END AS state,
  COUNT(*)::bigint AS lock_count,
  COUNT(DISTINCT l.pid)::bigint AS backends
FROM pg_locks l
LEFT JOIN pg_database d ON d.oid = l.database
WHERE l.database IS NULL OR d.datname = current_database()
GROUP BY 1, 2, 3
ORDER BY state DESC, lock_count DESC",
        fallback_sql: None,
        allow_auto_refresh: true,
    },
    // --- OS & HA / Replication ---
    PerfQuerySpec {
        category: PerfCategory::OsHost,
        badge: "REPL",
        title: "HA Role, Replication Lag & Slots",
        description: "Streaming standbys, WAL byte lag, sync state, and replication slot retention",
        sql: "\
WITH cur_lsn AS (
  SELECT CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn() ELSE pg_current_wal_lsn() END AS lsn
)
SELECT
  'STANDBY' AS kind,
  COALESCE(application_name, '') AS name,
  COALESCE(host(client_addr), 'local') AS peer,
  COALESCE(state, '') AS state,
  COALESCE(sync_state, '') AS sync_mode,
  ROUND(COALESCE(pg_wal_lsn_diff((SELECT lsn FROM cur_lsn), replay_lsn), 0) / 1048576.0, 2) AS lag_mb
FROM pg_stat_replication
UNION ALL
SELECT
  'SLOT' AS kind,
  slot_name AS name,
  COALESCE(slot_type, '') AS peer,
  CASE WHEN active THEN 'active' ELSE 'INACTIVE' END AS state,
  COALESCE(database, '') AS sync_mode,
  ROUND(COALESCE(pg_wal_lsn_diff((SELECT lsn FROM cur_lsn), restart_lsn), 0) / 1048576.0, 2) AS lag_mb
FROM pg_replication_slots
ORDER BY kind, lag_mb DESC NULLS LAST",
        fallback_sql: Some(
            "\
SELECT
  CASE WHEN pg_is_in_recovery() THEN 'STANDBY (in recovery)' ELSE 'PRIMARY' END AS ha_role,
  COALESCE(host(inet_server_addr()), 'local') AS server_addr,
  COALESCE(inet_server_port()::text, '') AS port,
  TO_CHAR(pg_postmaster_start_time(), 'YYYY-MM-DD HH24:MI:SS') AS started_at,
  'grant pg_monitor for pg_stat_replication / slot lag' AS note",
        ),
        allow_auto_refresh: true,
    },
    PerfQuerySpec {
        category: PerfCategory::OsHost,
        badge: "OS",
        title: "Host OS Metrics & Server Info",
        description: "Host CPU, RAM & load via system_stats extension (gracefully falls back to native PG server info)",
        sql: "\
WITH cpu AS (SELECT * FROM pg_sys_cpu_usage_info()),
     mem AS (SELECT * FROM pg_sys_memory_info()),
     ld  AS (SELECT * FROM pg_sys_load_avg_info())
SELECT 'CPU User %' AS os_metric,
       ROUND(usermode_normal_process_percent::numeric, 1)::text AS value,
       'system_stats' AS source
FROM cpu
UNION ALL
SELECT 'CPU Kernel %',
       ROUND(kernelmode_process_percent::numeric, 1)::text,
       'system_stats'
FROM cpu
UNION ALL
SELECT 'CPU I/O Wait %',
       ROUND(io_completion_percent::numeric, 1)::text,
       'system_stats'
FROM cpu
UNION ALL
SELECT 'CPU Idle %',
       ROUND(idle_mode_percent::numeric, 1)::text,
       'system_stats'
FROM cpu
UNION ALL
SELECT 'RAM Total', pg_size_pretty(total_memory), 'system_stats' FROM mem
UNION ALL
SELECT 'RAM Used', pg_size_pretty(used_memory), 'system_stats' FROM mem
UNION ALL
SELECT 'RAM Free', pg_size_pretty(free_memory), 'system_stats' FROM mem
UNION ALL
SELECT 'Swap Used / Total',
       pg_size_pretty(swap_used) || ' / ' || pg_size_pretty(swap_total),
       'system_stats'
FROM mem
UNION ALL
SELECT 'Load Avg (1/5/15m)',
       ROUND(load_avg_one_minute::numeric, 2) || ' / ' ||
       ROUND(load_avg_five_minutes::numeric, 2) || ' / ' ||
       ROUND(load_avg_fifteen_minutes::numeric, 2),
       'system_stats'
FROM ld",
        fallback_sql: Some(
            "\
SELECT 'HA Role' AS os_metric,
       CASE WHEN pg_is_in_recovery() THEN 'STANDBY (read-only)' ELSE 'PRIMARY (read-write)' END AS value,
       'Install EDB system_stats extension for host CPU/RAM/Load' AS note
UNION ALL
SELECT 'Server Address', COALESCE(host(inet_server_addr()), 'local') || ':' || COALESCE(inet_server_port()::text, ''), 'Connected node endpoint'
UNION ALL
SELECT 'Server Uptime', date_trunc('second', now() - pg_postmaster_start_time())::text, 'Since postmaster start'
UNION ALL
SELECT 'PostgreSQL Version', current_setting('server_version'), 'Database engine version'
UNION ALL
SELECT 'Temp Disk Spill', pg_size_pretty(temp_bytes) || ' (' || temp_files || ' files)', 'Current DB sort/hash disk spill'
FROM pg_stat_database WHERE datname = current_database()",
        ),
        allow_auto_refresh: true,
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn smooth_bar_renders_exact_display_width() {
        for pct in [0.0, 0.125, 0.33, 0.5, 0.78, 1.0, -0.5, 1.5, f64::NAN] {
            let b = smooth_bar(pct, 10);
            assert_eq!(UnicodeWidthStr::width(b.as_str()), 10);
        }
        assert_eq!(smooth_bar(0.0, 4), "░░░░");
        assert_eq!(smooth_bar(1.0, 4), "████");
    }

    #[test]
    fn classifies_percentage_and_relative_metric_cells() {
        let (txt, kind) = classify_perf_cell("USED_PCT", "87.5", None).unwrap();
        assert_eq!(kind, CellBarKind::HotPct(87.5));
        assert!(txt.contains("87.5%"));

        let (_, hit_kind) = classify_perf_cell("CACHE_HIT_PCT", "99.2", None).unwrap();
        assert_eq!(hit_kind, CellBarKind::GoodPct(99.2));

        let (rel_txt, rel_kind) = classify_perf_cell("CPU_SEC", "50.0", Some(100.0)).unwrap();
        assert!(matches!(rel_kind, CellBarKind::Relative { ratio } if (ratio - 0.5).abs() < 1e-6));
        assert!(rel_txt.contains("50.0"));

        // Non-metric text columns are left untouched.
        assert!(classify_perf_cell("USERNAME", "SCOTT", Some(100.0)).is_none());
    }

    #[test]
    fn perf_history_caps_at_max_samples() {
        let mut h = PerfHistory::default();
        for i in 0..80 {
            let mut snap = PerfSnapshot {
                active_sessions: i,
                blocked_sessions: i % 3,
                ..PerfSnapshot::default()
            };
            h.record(&mut snap);
        }
        assert_eq!(h.active_series.len(), MAX_PERF_HISTORY);
        assert_eq!(h.active_series.front().copied(), Some(20));
        assert_eq!(h.active_series.back().copied(), Some(79));
    }

    #[test]
    fn perf_history_computes_io_read_write_speeds_from_deltas() {
        let mut h = PerfHistory::default();
        let t0 = std::time::Instant::now();
        let mut s1 = PerfSnapshot {
            io_read_bytes_total: Some(1_000_000),
            io_write_bytes_total: Some(500_000),
            ..PerfSnapshot::default()
        };
        h.record_at(&mut s1, t0);
        assert!(s1.io_read_bytes_per_sec.is_none());
        assert!(s1.io_write_bytes_per_sec.is_none());

        let t1 = t0 + std::time::Duration::from_secs(5);
        let mut s2 = PerfSnapshot {
            io_read_bytes_total: Some(1_000_000 + 5 * 2 * 1024 * 1024), // +2 MB/s
            io_write_bytes_total: Some(500_000 + 5 * 512 * 1024),       // +512 KB/s
            ..PerfSnapshot::default()
        };
        h.record_at(&mut s2, t1);
        let r = s2.io_read_bytes_per_sec.unwrap();
        let w = s2.io_write_bytes_per_sec.unwrap();
        assert!((r - 2.0 * 1024.0 * 1024.0).abs() < 1.0);
        assert!((w - 512.0 * 1024.0).abs() < 1.0);
        assert_eq!(format_io_rate(r, false), "2.0 MB/s");
        assert_eq!(format_io_rate(w, false), "512.0 KB/s");
        assert_eq!(format_io_rate(r, true), "2.0M/s");
        assert_eq!(h.io_slice(), vec![2560]);
    }

    #[test]
    fn both_backends_expose_curated_queries_with_categories() {
        let ora = perf_queries_for(DbType::Oracle);
        let pg = perf_queries_for(DbType::Postgres);
        assert_eq!(ora.len(), 21);
        assert_eq!(pg.len(), 18);
        assert!(ora.iter().any(|q| q.category == PerfCategory::Exadata));
        assert!(ora.iter().any(|q| q.category == PerfCategory::OsHost));
        assert!(pg.iter().any(|q| q.category == PerfCategory::OsHost));
        assert!(pg.iter().any(|q| q.category == PerfCategory::Diagnostics));
        // Heavy cell/storage views opt out of auto-refresh.
        assert!(ora.iter().any(|q| !q.allow_auto_refresh));
        assert!(pg.iter().any(|q| !q.allow_auto_refresh));
        for q in ora.iter().chain(pg.iter()) {
            assert!(!q.badge.is_empty());
            assert!(!q.title.is_empty());
            assert!(q.sql.to_ascii_uppercase().contains("SELECT"));
            if let Some(fb) = q.fallback_sql {
                assert!(fb.to_ascii_uppercase().contains("SELECT"));
            }
        }
    }

    #[test]
    fn exadata_os_and_version_gated_queries_have_graceful_fallbacks() {
        for q in perf_queries_for(DbType::Oracle) {
            if matches!(q.category, PerfCategory::Exadata | PerfCategory::OsHost) {
                assert!(
                    q.fallback_sql.is_some(),
                    "Oracle {} query '{}' must define a graceful fallback",
                    q.badge,
                    q.title
                );
            }
        }
        for q in perf_queries_for(DbType::Postgres) {
            if matches!(
                q.badge,
                "IO+" | "CKPT" | "WAL" | "PROG" | "REPL" | "OS" | "SQL"
            ) {
                assert!(
                    q.fallback_sql.is_some(),
                    "Postgres {} query '{}' must define a graceful fallback",
                    q.badge,
                    q.title
                );
            }
        }
    }

    #[test]
    fn classifies_exadata_and_extended_perf_cells() {
        let (_, offload) = classify_perf_cell("OFFLOAD_SAVED_PCT", "94.2", None).unwrap();
        assert_eq!(offload, CellBarKind::GoodPct(94.2));

        let (_, util) = classify_perf_cell("UTIL_PCT", "81.0", None).unwrap();
        assert_eq!(util, CellBarKind::HotPct(81.0));

        let (_, elig) = classify_perf_cell("ELIGIBLE_MB", "500.0", Some(1000.0)).unwrap();
        assert!(matches!(elig, CellBarKind::Relative { ratio } if (ratio - 0.5).abs() < 1e-6));

        let (_, lag) = classify_perf_cell("LAG_MB", "25.0", Some(100.0)).unwrap();
        assert!(matches!(lag, CellBarKind::Relative { ratio } if (ratio - 0.25).abs() < 1e-6));
    }

    #[test]
    fn postgres_system_stats_lck_and_repl_sql_contracts() {
        let pg = perf_queries_for(DbType::Postgres);

        let os = pg.iter().find(|q| q.badge == "OS").expect("PG OS query");
        for col in [
            "usermode_normal_process_percent",
            "kernelmode_process_percent",
            "io_completion_percent",
            "idle_mode_percent",
            "swap_used",
            "swap_total",
            "load_avg_one_minute",
            "load_avg_five_minutes",
            "load_avg_fifteen_minutes",
        ] {
            assert!(
                os.sql.contains(col),
                "PG OS system_stats query must reference real OUT column {}",
                col
            );
        }
        assert!(!os.sql.contains("1_minute_load_average"));
        assert!(!os.sql.contains("used_swap_memory"));

        let lck = pg.iter().find(|q| q.badge == "LCK+").expect("PG LCK+ query");
        assert!(
            !lck.sql.contains("ORDER BY l.granted"),
            "PG LCK+ must not ORDER BY ungrouped column l.granted"
        );
        assert!(lck.sql.contains("ORDER BY state DESC"));

        let repl = pg.iter().find(|q| q.badge == "REPL").expect("PG REPL query");
        assert!(
            repl.sql.contains("pg_is_in_recovery()"),
            "PG REPL must guard pg_current_wal_lsn() on standbys"
        );
    }
}
