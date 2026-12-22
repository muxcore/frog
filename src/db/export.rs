use crate::db::connection::{ora_ident, DbType};
use crate::db::postgres::pg_quote_ident;
use crate::db::sql_scan::{self, TokenKind};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Number of sample rows fetched to estimate CSV file size.
pub const ESTIMATE_SAMPLE_ROWS: usize = 200;

/// Hard RAM cap on sample rows retained for estimation (2 MiB).
pub const MAX_SAMPLE_BYTES: usize = 2 * 1024 * 1024;

/// Streaming read/write buffer size (64 KiB).
pub const EXPORT_BUF_BYTES: usize = 64 * 1024;

/// Built-in delimiter presets (indices 0..=3; index 4 is Custom).
pub const DELIMITER_PRESETS: [(char, &str, &str); 4] = [
    (',', ",", "Comma"),
    (';', ";", "Semicolon"),
    ('\t', "\\t", "Tab"),
    ('|', "|", "Pipe"),
];

/// Returns whether `c` is a valid CSV delimiter character.
/// Allows `\t` and any non-control character except `"`, `\n`, and `\r`.
pub fn is_valid_csv_delimiter(c: char) -> bool {
    if c == '\t' {
        return true;
    }
    !c.is_control() && !matches!(c, '"' | '\n' | '\r')
}

/// SQL literal for PostgreSQL `COPY ... WITH (FORMAT csv, DELIMITER ...)`.
/// Returns `None` for non-ASCII characters (Postgres `COPY DELIMITER` requires
/// a single-byte delimiter) so the caller falls back to cursor streaming.
pub fn pg_copy_delimiter_sql(delimiter: char) -> Option<String> {
    if !is_valid_csv_delimiter(delimiter) || !delimiter.is_ascii() {
        return None;
    }
    let lit = match delimiter {
        '\t' => "E'\\t'".to_string(),
        '\'' => "''''".to_string(),
        '\\' => "E'\\\\'".to_string(),
        c => format!("'{}'", c),
    };
    Some(lit)
}

/// Wrapper around any `Write` that counts total bytes forwarded.
pub struct CountingWriter<W: Write> {
    inner: W,
    pub bytes_written: u64,
}

impl<W: Write> CountingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            bytes_written: 0,
        }
    }

    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes_written = self.bytes_written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[inline]
fn field_needs_quoting(field: &str, delimiter: char) -> bool {
    field
        .chars()
        .any(|c| c == delimiter || matches!(c, '"' | '\n' | '\r'))
}

/// Write a single RFC 4180 CSV field to `w` with zero heap allocations.
pub fn write_csv_field(w: &mut impl Write, field: &str, delimiter: char) -> io::Result<()> {
    if !field_needs_quoting(field, delimiter) {
        return w.write_all(field.as_bytes());
    }
    w.write_all(b"\"")?;
    let mut start = 0;
    for (idx, b) in field.bytes().enumerate() {
        if b == b'"' {
            if idx > start {
                w.write_all(&field.as_bytes()[start..idx])?;
            }
            w.write_all(b"\"\"")?;
            start = idx + 1;
        }
    }
    if start < field.len() {
        w.write_all(&field.as_bytes()[start..])?;
    }
    w.write_all(b"\"")
}

/// Write one RFC 4180 CSV record terminated by `\n`.
pub fn write_csv_record<S: AsRef<str>>(
    w: &mut impl Write,
    fields: &[S],
    delimiter: char,
) -> io::Result<()> {
    let mut delim_buf = [0u8; 4];
    let delim_bytes = delimiter.encode_utf8(&mut delim_buf).as_bytes();
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            w.write_all(delim_bytes)?;
        }
        write_csv_field(w, field.as_ref(), delimiter)?;
    }
    w.write_all(b"\n")
}

/// Exact encoded byte length of one CSV field (matches `write_csv_field`).
pub fn csv_field_bytes(field: &str, delimiter: char) -> usize {
    if !field_needs_quoting(field, delimiter) {
        return field.len();
    }
    let extra_quotes = field.bytes().filter(|&b| b == b'"').count();
    field.len() + 2 + extra_quotes
}

/// Exact encoded byte length of one CSV record including trailing `\n`
/// (matches `write_csv_record`).
pub fn csv_record_bytes<S: AsRef<str>>(fields: &[S], delimiter: char) -> usize {
    if fields.is_empty() {
        return 1;
    }
    let delim_len = delimiter.len_utf8();
    let fields_len: usize = fields
        .iter()
        .map(|f| csv_field_bytes(f.as_ref(), delimiter))
        .sum();
    fields_len + delim_len * (fields.len() - 1) + 1
}

/// Streaming RFC 4180 logical record counter (excludes the header line).
/// Handles arbitrary byte-chunk splits, quoted newlines, and escaped `""`.
#[derive(Debug, Default)]
pub struct CsvRowCounter {
    in_quotes: bool,
    saw_header: bool,
    rows: u64,
}

impl CsvRowCounter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        for &b in chunk {
            match b {
                b'"' => self.in_quotes = !self.in_quotes,
                b'\n' if !self.in_quotes => {
                    if self.saw_header {
                        self.rows = self.rows.saturating_add(1);
                    } else {
                        self.saw_header = true;
                    }
                }
                _ => {}
            }
        }
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }
}

/// Format a byte count into a human-readable string (e.g. `512 B`, `14.2 KB`, `1.24 GB`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else if b < TB {
        format!("{:.2} GB", b / GB)
    } else {
        format!("{:.2} TB", b / TB)
    }
}

/// Format an integer with comma thousands separators (e.g. `1,234,567`).
pub fn format_count(n: u64) -> String {
    let s = n.to_string();
    let len = s.len();
    if len <= 3 {
        return s;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Sanitize a raw name into a safe filename stem.
pub fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == '_' || c == '-');
    if trimmed.is_empty() {
        "export".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Infer the primary table name from a SQL query by locating the first
/// identifier after a top-level `FROM` keyword (returns the unqualified name
/// when written as `schema.table`).
pub fn infer_table_name_from_sql(sql: &str) -> Option<String> {
    let tokens = sql_scan::tokenize(sql);
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.kind == TokenKind::Comment {
            i += 1;
            continue;
        }
        if tok.kind == TokenKind::Punct {
            if tok.text == "(" {
                depth += 1;
            } else if tok.text == ")" {
                depth = depth.saturating_sub(1);
            }
            i += 1;
            continue;
        }
        if depth == 0
            && !tok.is_quoted()
            && matches!(tok.kind, TokenKind::Keyword | TokenKind::Ident { .. })
            && tok.text.eq_ignore_ascii_case("FROM")
        {
            let mut j = i + 1;
            while j < tokens.len() && tokens[j].kind == TokenKind::Comment {
                j += 1;
            }
            // Skip `ONLY` in Postgres `FROM ONLY tbl`.
            if j < tokens.len()
                && !tokens[j].is_quoted()
                && tokens[j].text.eq_ignore_ascii_case("ONLY")
            {
                j += 1;
                while j < tokens.len() && tokens[j].kind == TokenKind::Comment {
                    j += 1;
                }
            }
            let first = tokens.get(j)?;
            if !matches!(first.kind, TokenKind::Ident { .. } | TokenKind::Keyword) {
                return None;
            }
            let mut name = first.text.trim_matches('"').to_string();
            // Handle `schema.table` (and optional `catalog.schema.table`).
            let mut k = j + 1;
            while k < tokens.len() {
                while k < tokens.len() && tokens[k].kind == TokenKind::Comment {
                    k += 1;
                }
                if tokens.get(k).is_some_and(|t| t.kind == TokenKind::Punct && t.text == ".") {
                    k += 1;
                    while k < tokens.len() && tokens[k].kind == TokenKind::Comment {
                        k += 1;
                    }
                    if let Some(next) = tokens
                        .get(k)
                        .filter(|t| matches!(t.kind, TokenKind::Ident { .. } | TokenKind::Keyword))
                    {
                        name = next.text.trim_matches('"').to_string();
                        k += 1;
                        continue;
                    }
                }
                break;
            }
            if name.is_empty() {
                return None;
            }
            return Some(name);
        }
        i += 1;
    }
    None
}

/// Hidden sibling temp file path used during streaming export so failures or
/// cancellations never clobber an existing file or leave partial CSVs behind.
pub fn temp_export_path(final_path: &Path, req_seq: u64) -> PathBuf {
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    let fname = final_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("export.csv");
    let pid = std::process::id();
    parent.join(format!(".{}.frog.{}.{}.tmp", fname, pid, req_seq))
}

/// What the user is exporting to CSV.
#[derive(Debug, Clone)]
pub enum ExportSource {
    Table {
        schema: String,
        name: String,
        kind: String,
    },
    Query {
        sql: String,
        label: String,
    },
    InMemory {
        label: String,
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
        /// Optional notice shown in the Configure popup (e.g. if any cells hit
        /// the in-memory display cap or had read errors).
        warning: Option<String>,
    },
}

impl ExportSource {
    pub fn display_name(&self) -> String {
        match self {
            ExportSource::Table { schema, name, .. } => format!("{}.{}", schema, name),
            ExportSource::Query { label, .. } | ExportSource::InMemory { label, .. } => {
                label.clone()
            }
        }
    }

    pub fn select_sql(&self, db_type: DbType) -> Option<String> {
        match self {
            ExportSource::Table { schema, name, .. } => {
                let qualified = match db_type {
                    DbType::Oracle => format!("{}.{}", ora_ident(schema), ora_ident(name)),
                    DbType::Postgres => {
                        format!("{}.{}", pg_quote_ident(schema), pg_quote_ident(name))
                    }
                };
                Some(format!("SELECT * FROM {}", qualified))
            }
            ExportSource::Query { sql, .. } => {
                let inner = sql.trim().trim_end_matches(';').trim();
                if inner.is_empty() {
                    None
                } else {
                    Some(inner.to_string())
                }
            }
            ExportSource::InMemory { .. } => None,
        }
    }

    pub fn count_sql(&self, db_type: DbType) -> Option<String> {
        match self {
            ExportSource::Table { schema, name, .. } => {
                let qualified = match db_type {
                    DbType::Oracle => format!("{}.{}", ora_ident(schema), ora_ident(name)),
                    DbType::Postgres => {
                        format!("{}.{}", pg_quote_ident(schema), pg_quote_ident(name))
                    }
                };
                Some(format!("SELECT COUNT(*) FROM {}", qualified))
            }
            ExportSource::Query { sql, .. } => {
                let inner = sql.trim().trim_end_matches(';').trim();
                if inner.is_empty() {
                    return None;
                }
                // Trailing `\n)` ensures a final `-- comment` inside `inner`
                // cannot comment out the closing parenthesis.
                Some(match db_type {
                    DbType::Oracle => format!("SELECT COUNT(*) FROM ({}\n)", inner),
                    DbType::Postgres => {
                        format!("SELECT COUNT(*) FROM ({}\n) AS _frog_cnt", inner)
                    }
                })
            }
            ExportSource::InMemory { .. } => None,
        }
    }

    pub fn default_filename(&self) -> String {
        let stem = match self {
            ExportSource::Table { name, .. } => sanitize_filename(name),
            ExportSource::Query { sql, label } => infer_table_name_from_sql(sql)
                .map(|n| sanitize_filename(&n))
                .unwrap_or_else(|| sanitize_filename(label)),
            ExportSource::InMemory { label, .. } => sanitize_filename(label),
        };
        format!("{}.csv", stem)
    }
}

/// Result of pre-export row count and sample-based file size estimation.
#[derive(Debug, Clone)]
pub struct CsvEstimate {
    pub row_count: u64,
    pub columns: Vec<String>,
    pub sample_rows: Vec<Vec<String>>,
    pub exact_size: bool,
    pub elapsed_ms: u64,
}

impl CsvEstimate {
    /// Encoded CSV header line byte length (including trailing `\n`), or 0 when
    /// no columns are present.
    pub fn header_bytes(&self, delimiter: char) -> u64 {
        if self.columns.is_empty() {
            0
        } else {
            csv_record_bytes(&self.columns, delimiter) as u64
        }
    }

    /// Average encoded CSV row length in bytes across `sample_rows`, or `None`
    /// when there are no rows.
    pub fn avg_row_bytes(&self, delimiter: char) -> Option<f64> {
        if self.row_count == 0 || self.sample_rows.is_empty() {
            return None;
        }
        let sample_bytes: u64 = self
            .sample_rows
            .iter()
            .map(|r| csv_record_bytes(r, delimiter) as u64)
            .sum();
        Some(sample_bytes as f64 / self.sample_rows.len() as f64)
    }

    /// Compute estimated (or exact when all rows fit in the sample) output
    /// file size in bytes for the chosen delimiter.
    pub fn estimated_bytes(&self, delimiter: char) -> u64 {
        let header_bytes = self.header_bytes(delimiter);
        if self.row_count == 0 || self.sample_rows.is_empty() {
            return header_bytes;
        }
        let sample_bytes: u64 = self
            .sample_rows
            .iter()
            .map(|r| csv_record_bytes(r, delimiter) as u64)
            .sum();
        if self.exact_size && self.sample_rows.len() as u64 == self.row_count {
            header_bytes.saturating_add(sample_bytes)
        } else {
            let avg = sample_bytes as f64 / self.sample_rows.len() as f64;
            header_bytes.saturating_add((avg * self.row_count as f64).round() as u64)
        }
    }
}

/// Live sub-stage reported while pre-export size estimation runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EstimateStage {
    SamplingRows,
    CountingRows {
        sampled_rows: usize,
        avg_row_bytes: usize,
    },
}

/// Summary statistics returned when a streaming CSV export finishes.
#[derive(Debug, Clone)]
pub struct CsvExportStats {
    pub rows_written: u64,
    pub bytes_written: u64,
    pub elapsed_ms: u64,
}

/// Which control inside the Configure popup currently has focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsvExportFocus {
    Delimiter,
    OutputPath,
}

/// Lifecycle phase of the CSV export modal.
#[derive(Debug, Clone)]
pub enum CsvExportPhase {
    Estimating {
        stage: EstimateStage,
    },
    Configure {
        estimate: CsvEstimate,
    },
    Exporting {
        estimate: CsvEstimate,
        delimiter: char,
        target_path: String,
        rows_written: u64,
        bytes_written: u64,
    },
    Done {
        path: String,
        delimiter: char,
        stats: CsvExportStats,
    },
    Error {
        message: String,
    },
}

/// Per-job synchronization gate ensuring `conn.cancel_query()` is ONLY sent
/// while THIS export worker holds `exec_lock` inside its DB call, and that
/// `exec_lock` is never released until any in-flight `cancel_query()` returns.
#[derive(Debug, Default)]
pub struct ExportCancelGate {
    in_db: bool,
    finished: bool,
    cancel_dispatched: bool,
}

impl ExportCancelGate {
    pub fn new() -> Arc<std::sync::Mutex<Self>> {
        Arc::new(std::sync::Mutex::new(Self::default()))
    }

    /// Enter the DB call section if not already cancelled. Returns a guard
    /// that marks the call finished on drop (waiting for any in-flight cancel
    /// to complete before the caller releases `exec_lock`).
    pub fn enter_db(
        gate: &Arc<std::sync::Mutex<Self>>,
        cancel: &AtomicBool,
    ) -> Option<ExportDbGuard> {
        let mut g = gate.lock().unwrap_or_else(|e| e.into_inner());
        if cancel.load(Ordering::SeqCst) {
            g.finished = true;
            return None;
        }
        g.in_db = true;
        Some(ExportDbGuard { gate: gate.clone() })
    }

    /// Invoke `do_cancel` if and only if this job is currently inside its DB
    /// call and has not yet been cancelled. Holds the gate mutex across
    /// `do_cancel` so `ExportDbGuard::drop` cannot release `exec_lock` before
    /// the cancel request finishes.
    pub fn cancel_if_in_db(gate: &Arc<std::sync::Mutex<Self>>, do_cancel: impl FnOnce()) {
        let mut g = gate.lock().unwrap_or_else(|e| e.into_inner());
        if g.in_db && !g.finished && !g.cancel_dispatched {
            g.cancel_dispatched = true;
            do_cancel();
        }
    }
}

/// Drop guard paired with [`ExportCancelGate::enter_db`].
pub struct ExportDbGuard {
    gate: Arc<std::sync::Mutex<ExportCancelGate>>,
}

impl Drop for ExportDbGuard {
    fn drop(&mut self) {
        let mut g = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        g.in_db = false;
        g.finished = true;
    }
}

/// Full UI & cancellation state for an active CSV export popup.
#[derive(Debug, Clone)]
pub struct CsvExportState {
    pub req_seq: u64,
    pub source: ExportSource,
    pub phase: CsvExportPhase,
    pub cancel: Arc<AtomicBool>,
    pub cancel_gate: Arc<std::sync::Mutex<ExportCancelGate>>,
    /// 0..=3 = preset in `DELIMITER_PRESETS`, 4 = custom single char.
    pub delimiter_idx: usize,
    pub custom_delimiter: char,
    pub output_path: String,
    /// Byte offset inside `output_path`.
    pub output_cursor: usize,
    pub focus: CsvExportFocus,
    pub validation_error: Option<String>,
    pub started_at: Instant,
}

impl CsvExportState {
    pub fn new(req_seq: u64, source: ExportSource) -> Self {
        let output_path = source.default_filename();
        let output_cursor = output_path.len();
        Self {
            req_seq,
            source,
            phase: CsvExportPhase::Estimating {
                stage: EstimateStage::SamplingRows,
            },
            cancel: Arc::new(AtomicBool::new(false)),
            cancel_gate: ExportCancelGate::new(),
            delimiter_idx: 0,
            custom_delimiter: ':',
            output_path,
            output_cursor,
            focus: CsvExportFocus::Delimiter,
            validation_error: None,
            started_at: Instant::now(),
        }
    }

    pub fn active_delimiter(&self) -> char {
        if let Some((c, _, _)) = DELIMITER_PRESETS.get(self.delimiter_idx) {
            *c
        } else {
            self.custom_delimiter
        }
    }

    pub fn active_delimiter_label(&self) -> String {
        if let Some((_, sym, name)) = DELIMITER_PRESETS.get(self.delimiter_idx) {
            format!("{} ({})", name, sym)
        } else {
            format!("Custom ({})", self.custom_delimiter)
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self.phase,
            CsvExportPhase::Estimating { .. } | CsvExportPhase::Exporting { .. }
        )
    }

    pub fn is_path_input_focused(&self) -> bool {
        matches!(self.phase, CsvExportPhase::Configure { .. })
            && self.focus == CsvExportFocus::OutputPath
    }

    pub fn cursor_left(&mut self) {
        let pos = self.clamp_cursor();
        if let Some(prev) = self.output_path[..pos].char_indices().next_back() {
            self.output_cursor = prev.0;
        }
    }

    pub fn cursor_right(&mut self) {
        let pos = self.clamp_cursor();
        if let Some(ch) = self.output_path[pos..].chars().next() {
            self.output_cursor = pos + ch.len_utf8();
        }
    }

    pub fn cursor_home(&mut self) {
        self.output_cursor = 0;
    }

    pub fn cursor_end(&mut self) {
        self.output_cursor = self.output_path.len();
    }

    pub fn insert_path_char(&mut self, c: char) {
        let pos = self.clamp_cursor();
        self.output_path.insert(pos, c);
        self.output_cursor = pos + c.len_utf8();
        self.validation_error = None;
    }

    pub fn insert_path_str(&mut self, s: &str) {
        let cleaned: String = s
            .chars()
            .filter(|c| !c.is_control() && *c != '\n' && *c != '\r')
            .collect();
        if cleaned.is_empty() {
            return;
        }
        let pos = self.clamp_cursor();
        self.output_path.insert_str(pos, &cleaned);
        self.output_cursor = pos + cleaned.len();
        self.validation_error = None;
    }

    pub fn backspace_path(&mut self) {
        let pos = self.clamp_cursor();
        if let Some((prev, _)) = self.output_path[..pos].char_indices().next_back() {
            self.output_path.drain(prev..pos);
            self.output_cursor = prev;
            self.validation_error = None;
        }
    }

    pub fn delete_path_char(&mut self) {
        let pos = self.clamp_cursor();
        if let Some(ch) = self.output_path[pos..].chars().next() {
            self.output_path.drain(pos..pos + ch.len_utf8());
            self.validation_error = None;
        }
    }

    pub fn clear_path(&mut self) {
        self.output_path.clear();
        self.output_cursor = 0;
        self.validation_error = None;
    }

    pub fn clamp_cursor(&mut self) -> usize {
        let mut pos = self.output_cursor.min(self.output_path.len());
        while pos > 0 && !self.output_path.is_char_boundary(pos) {
            pos -= 1;
        }
        self.output_cursor = pos;
        pos
    }

    /// Expand leading `~/` and validate that the output path is writable.
    pub fn resolve_output_path(&self) -> Result<PathBuf, String> {
        let raw = self.output_path.trim();
        if raw.is_empty() {
            return Err("Output path cannot be empty".into());
        }
        let path = if raw == "~" {
            dirs::home_dir().ok_or_else(|| "Cannot resolve home directory".to_string())?
        } else if let Some(rest) = raw.strip_prefix("~/") {
            let home =
                dirs::home_dir().ok_or_else(|| "Cannot resolve home directory".to_string())?;
            home.join(rest)
        } else {
            PathBuf::from(raw)
        };
        if path.is_dir() {
            return Err(format!("'{}' is a directory", path.display()));
        }
        if path.file_name().is_none() {
            return Err(format!("'{}' is not a valid file path", path.display()));
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                return Err(format!(
                    "Directory '{}' does not exist",
                    parent.display()
                ));
            }
        }
        Ok(path)
    }

    /// Best-effort preview of the resolved path for overwrite warnings.
    pub fn preview_resolved_path(&self) -> Option<PathBuf> {
        self.resolve_output_path().ok()
    }
}

/// Messages sent from background CSV estimation/export worker threads.
#[derive(Debug)]
pub enum ExportMsg {
    EstimateProgress {
        sid: usize,
        req_seq: u64,
        stage: EstimateStage,
    },
    Estimated {
        sid: usize,
        req_seq: u64,
        result: Result<CsvEstimate, String>,
    },
    Progress {
        sid: usize,
        req_seq: u64,
        rows_written: u64,
        bytes_written: u64,
    },
    Finished {
        sid: usize,
        req_seq: u64,
        path: String,
        result: Result<CsvExportStats, String>,
    },
}

/// Format a numeric string for CSV export so the decimal separator is always `.`,
/// any unambiguous thousands grouping separators are stripped, and bare leading
/// decimals like `.5` / `-.5` become `0.5` / `-0.5`.
pub fn normalize_csv_number(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Preserve optional scientific exponent (e.g. `1,23E-05` -> `1.23E-05`).
    let (mantissa, exp) = match trimmed.find(['e', 'E']) {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed, ""),
    };
    let last_dot = mantissa.rfind('.');
    let last_comma = mantissa.rfind(',');
    let dot_count = mantissa.bytes().filter(|&b| b == b'.').count();
    let comma_count = mantissa.bytes().filter(|&b| b == b',').count();

    let replaced = match (last_dot, last_comma) {
        (Some(d), Some(c)) => {
            // Both `.` and `,` present: whichever appears last is the decimal
            // separator; the other is thousands grouping.
            if d > c {
                mantissa.replace(',', "")
            } else {
                mantissa.replace('.', "").replace(',', ".")
            }
        }
        (None, Some(_)) => {
            if comma_count > 1 {
                // Multiple commas with no dot -> thousands separators (`1,234,567`).
                mantissa.replace(',', "")
            } else {
                // Single comma -> decimal separator (safe for European 3-decimal
                // numbers like `1,234` = 1.234).
                mantissa.replace(',', ".")
            }
        }
        (Some(_), None) => {
            if dot_count > 1 {
                // Multiple dots with no comma -> European thousands separators (`1.234.567`).
                mantissa.replace('.', "")
            } else {
                mantissa.to_string()
            }
        }
        (None, None) => mantissa.to_string(),
    };

    let normalized_mantissa = if let Some(rest) = replaced.strip_prefix('.') {
        format!("0.{}", rest)
    } else if let Some(rest) = replaced.strip_prefix("-.") {
        format!("-0.{}", rest)
    } else if let Some(rest) = replaced.strip_prefix("+.") {
        format!("+0.{}", rest)
    } else {
        replaced
    };
    if exp.is_empty() {
        normalized_mantissa
    } else {
        format!("{}{}", normalized_mantissa, exp)
    }
}

/// Normalize a PostgreSQL locale-formatted `money` string (e.g. `$1,234.56`,
/// `-$1,234.56`, `($1,234.56)`, `1.234,56 €`, `1 234,56 €`, `CHF 1'234.56`,
/// `¥1,234,567`) into a plain `.`-decimal numeric string (`1234.56`, `-1234.56`,
/// `1234567`).
pub fn normalize_pg_money(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let is_neg = (s.starts_with('(') && s.ends_with(')')) || s.contains('-');
    let mut num = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' || ch == ',' {
            num.push(ch);
        }
    }
    if num.is_empty() || !num.bytes().any(|b| b.is_ascii_digit()) {
        return s.to_string();
    }

    let last_dot = num.rfind('.');
    let last_comma = num.rfind(',');
    let dot_count = num.bytes().filter(|&b| b == b'.').count();
    let comma_count = num.bytes().filter(|&b| b == b',').count();

    let normalized = match (last_dot, last_comma) {
        (Some(d), Some(c)) => {
            // Whichever separator appears last is the decimal separator;
            // the other is a thousands grouping separator.
            if d > c {
                num.replace(',', "")
            } else {
                num.replace('.', "").replace(',', ".")
            }
        }
        (None, Some(c)) => {
            if comma_count > 1 {
                // Multiple commas -> thousands separators (e.g. 1,234,567).
                num.replace(',', "")
            } else {
                let before = &num[..c];
                let after = &num[c + 1..];
                if after.len() == 3 && !before.is_empty() && before != "0" {
                    // Single thousands separator (e.g. ¥1,234).
                    num.replace(',', "")
                } else {
                    num.replace(',', ".")
                }
            }
        }
        (Some(_), None) => {
            if dot_count > 1 {
                // Multiple dots -> European thousands separators (e.g. 1.234.567).
                num.replace('.', "")
            } else {
                num
            }
        }
        (None, None) => num,
    };

    let normalized = if let Some(rest) = normalized.strip_prefix('.') {
        format!("0.{}", rest)
    } else {
        normalized
    };
    if is_neg && !normalized.starts_with('-') {
        format!("-{}", normalized)
    } else {
        normalized
    }
}

/// Format calendar date components as `YYYY-MM-DD` (or `-YYYY-MM-DD` for BCE).
pub fn format_ymd(year: i32, month: u32, day: u32) -> String {
    if year >= 0 {
        format!("{:04}-{:02}-{:02}", year, month, day)
    } else {
        format!("-{:04}-{:02}-{:02}", year.unsigned_abs(), month, day)
    }
}

/// If `raw` (trimmed) starts with an ISO `YYYY-MM-DD` date prefix (optionally
/// signed, with 4+ year digits) followed by end-of-string, `' '`, or `'T'`,
/// return just the `YYYY-MM-DD` prefix; otherwise return the trimmed string.
pub fn extract_iso_ymd(raw: &str) -> &str {
    let s = raw.trim();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    if bytes.first().is_some_and(|&b| b == b'+' || b == b'-') {
        i += 1;
    }
    let year_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i - year_start < 4 {
        return s;
    }
    // Expect `-DD-DD`.
    if i + 6 > bytes.len() {
        return s;
    }
    let ok = bytes[i] == b'-'
        && bytes[i + 1].is_ascii_digit()
        && bytes[i + 2].is_ascii_digit()
        && bytes[i + 3] == b'-'
        && bytes[i + 4].is_ascii_digit()
        && bytes[i + 5].is_ascii_digit();
    if !ok {
        return s;
    }
    let end = i + 6;
    if end == bytes.len() || matches!(bytes[end], b' ' | b'T') {
        &s[..end]
    } else {
        s
    }
}

/// Export an in-memory result set to CSV via `writer`.
pub fn export_in_memory_csv(
    columns: &[String],
    rows: &[Vec<String>],
    delimiter: char,
    writer: &mut dyn Write,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> anyhow::Result<CsvExportStats> {
    let start = Instant::now();
    let mut cw = CountingWriter::new(writer);
    if !columns.is_empty() {
        write_csv_record(&mut cw, columns, delimiter)?;
    }
    let mut rows_written = 0u64;
    let mut last_report = Instant::now();
    for row in rows {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("Export cancelled");
        }
        write_csv_record(&mut cw, row, delimiter)?;
        rows_written += 1;
        if rows_written.is_multiple_of(1000) || last_report.elapsed().as_millis() >= 100 {
            on_progress(rows_written, cw.bytes_written);
            last_report = Instant::now();
        }
    }
    if cancel.load(Ordering::Relaxed) {
        anyhow::bail!("Export cancelled");
    }
    cw.flush()?;
    on_progress(rows_written, cw.bytes_written);
    Ok(CsvExportStats {
        rows_written,
        bytes_written: cw.bytes_written,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_quoting_escaping_and_byte_count_match() {
        let cases = [
            ("plain", ','),
            ("a,b", ','),
            ("a;b", ';'),
            ("a;b", ','),
            ("say \"hi\"", ','),
            ("line1\nline2", ','),
            ("cr\rhere", ','),
            ("has\ttab", '\t'),
            ("unicode é 日本", '§'),
            ("a§b", '§'),
        ];
        for (field, delim) in cases {
            let mut buf = Vec::new();
            write_csv_field(&mut buf, field, delim).unwrap();
            assert_eq!(
                buf.len(),
                csv_field_bytes(field, delim),
                "mismatch for ({field:?}, {delim:?}) -> {:?}",
                String::from_utf8_lossy(&buf)
            );
        }

        let row = ["1", "hello, \"world\"", "a\nb", ""];
        let mut buf = Vec::new();
        write_csv_record(&mut buf, &row, ',').unwrap();
        assert_eq!(
            String::from_utf8(buf.clone()).unwrap(),
            "1,\"hello, \"\"world\"\"\",\"a\nb\",\n"
        );
        assert_eq!(buf.len(), csv_record_bytes(&row, ','));
    }

    #[test]
    fn csv_row_counter_handles_chunk_splits_and_quoted_newlines() {
        let data = b"id,text\n1,\"hello\nworld\"\n2,\"say \"\"hi\"\"\nagain\"\n3,simple\n";
        for chunk_size in [1, 2, 3, 5, 7, 13, 64] {
            let mut counter = CsvRowCounter::new();
            for chunk in data.chunks(chunk_size) {
                counter.feed(chunk);
            }
            assert_eq!(counter.rows(), 3, "failed for chunk_size={chunk_size}");
        }
    }

    #[test]
    fn estimate_bytes_handles_empty_exact_extrapolated_and_delimiter_change() {
        let empty = CsvEstimate {
            row_count: 0,
            columns: vec!["id".into(), "name".into()],
            sample_rows: vec![],
            exact_size: true,
            elapsed_ms: 1,
        };
        assert_eq!(empty.estimated_bytes(','), "id,name\n".len() as u64);

        let exact = CsvEstimate {
            row_count: 2,
            columns: vec!["a".into(), "b".into()],
            sample_rows: vec![
                vec!["1".into(), "x,y".into()],
                vec!["2".into(), "z".into()],
            ],
            exact_size: true,
            elapsed_ms: 2,
        };
        // Comma needs quotes around "x,y": "a,b\n1,\"x,y\"\n2,z\n" (16 bytes)
        assert_eq!(exact.estimated_bytes(','), 16);
        // Semicolon does not quote "x,y": "a;b\n1;x,y\n2;z\n" (14 bytes)
        assert_eq!(exact.estimated_bytes(';'), 14);

        let extrap = CsvEstimate {
            row_count: 1000,
            columns: vec!["a".into(), "b".into()],
            sample_rows: vec![
                vec!["1".into(), "x,y".into()],
                vec!["2".into(), "z".into()],
            ],
            exact_size: false,
            elapsed_ms: 10,
        };
        // Header 4 + avg((8 + 4)/2 = 6.0) * 1000 = 6004
        assert_eq!(extrap.header_bytes(','), 4);
        assert_eq!(extrap.avg_row_bytes(','), Some(6.0));
        assert_eq!(extrap.estimated_bytes(','), 6004);
        assert_eq!(empty.avg_row_bytes(','), None);
    }

    #[test]
    fn pg_copy_delimiter_sql_validates_and_escapes() {
        assert_eq!(pg_copy_delimiter_sql(',').as_deref(), Some("','"));
        assert_eq!(pg_copy_delimiter_sql(';').as_deref(), Some("';'"));
        assert_eq!(pg_copy_delimiter_sql('\t').as_deref(), Some("E'\\t'"));
        assert_eq!(pg_copy_delimiter_sql('|').as_deref(), Some("'|'"));
        assert_eq!(pg_copy_delimiter_sql('\'').as_deref(), Some("''''"));
        assert_eq!(pg_copy_delimiter_sql('\\').as_deref(), Some("E'\\\\'"));
        assert_eq!(pg_copy_delimiter_sql('"'), None);
        assert_eq!(pg_copy_delimiter_sql('\n'), None);
        assert_eq!(pg_copy_delimiter_sql('§'), None);
    }

    #[test]
    fn infer_table_name_and_sanitize() {
        assert_eq!(
            infer_table_name_from_sql("SELECT * FROM hr.employees WHERE id > 10").as_deref(),
            Some("employees")
        );
        assert_eq!(
            infer_table_name_from_sql("SELECT a, (SELECT 1 FROM dual) FROM orders o").as_deref(),
            Some("orders")
        );
        assert_eq!(
            infer_table_name_from_sql("SELECT * FROM ONLY \"public\".\"MyTable\"").as_deref(),
            Some("MyTable")
        );
        assert_eq!(infer_table_name_from_sql("SELECT 1 + 1"), None);
        assert_eq!(sanitize_filename("my table/1:2"), "my_table_1_2");
        assert_eq!(sanitize_filename("..."), "export");
    }

    #[test]
    fn format_bytes_and_count() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");

        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1000), "1,000");
        assert_eq!(format_count(1234567), "1,234,567");
    }

    #[test]
    fn temp_export_path_is_hidden_sibling() {
        let p = Path::new("/tmp/dir/users.csv");
        let tmp = temp_export_path(p, 7);
        assert_eq!(tmp.parent(), Some(Path::new("/tmp/dir")));
        let name = tmp.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".users.csv.frog."));
        assert!(name.ends_with(".7.tmp"));
    }

    #[test]
    fn export_in_memory_csv_writes_and_respects_cancel() {
        let cols = vec!["id".into(), "note".into()];
        let rows = vec![
            vec!["1".into(), "a,b".into()],
            vec!["2".into(), "c".into()],
        ];
        let mut out = Vec::new();
        let cancel = AtomicBool::new(false);
        let mut progress_calls = 0usize;
        let stats = export_in_memory_csv(&cols, &rows, ',', &mut out, &cancel, &mut |_, _| {
            progress_calls += 1;
        })
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "id,note\n1,\"a,b\"\n2,c\n");
        assert_eq!(stats.rows_written, 2);
        assert_eq!(stats.bytes_written, 20);
        assert!(progress_calls >= 1);

        let mut out2 = Vec::new();
        cancel.store(true, Ordering::Relaxed);
        let err = export_in_memory_csv(&cols, &rows, ',', &mut out2, &cancel, &mut |_, _| {})
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"));
    }

    #[test]
    fn normalize_csv_number_forces_dot_decimal_and_leading_zero() {
        assert_eq!(normalize_csv_number("123,45"), "123.45");
        assert_eq!(normalize_csv_number(",5"), "0.5");
        assert_eq!(normalize_csv_number("-,5"), "-0.5");
        assert_eq!(normalize_csv_number(".5"), "0.5");
        assert_eq!(normalize_csv_number("-.5"), "-0.5");
        assert_eq!(normalize_csv_number("+.5"), "+0.5");
        assert_eq!(normalize_csv_number("1,23E-05"), "1.23E-05");
        assert_eq!(normalize_csv_number("42"), "42");
        assert_eq!(normalize_csv_number("-0.25"), "-0.25");
        assert_eq!(normalize_csv_number("  12,34  "), "12.34");
        assert_eq!(normalize_csv_number("1,234.56"), "1234.56");
        assert_eq!(normalize_csv_number("-1,234,567.89"), "-1234567.89");
        assert_eq!(normalize_csv_number("1.234,56"), "1234.56");
        assert_eq!(normalize_csv_number("1.234.567,89"), "1234567.89");
        assert_eq!(normalize_csv_number("1,234,567"), "1234567");
        assert_eq!(normalize_csv_number("1.234.567"), "1234567");
        assert_eq!(normalize_csv_number("1,234"), "1.234");
        assert_eq!(normalize_csv_number("1,234.5E+2"), "1234.5E+2");
        assert_eq!(normalize_csv_number(""), "");
        assert_eq!(normalize_csv_number("NaN"), "NaN");
    }

    #[test]
    fn format_ymd_and_extract_iso_ymd() {
        assert_eq!(format_ymd(2026, 12, 22), "2026-12-22");
        assert_eq!(format_ymd(2026, 3, 5), "2026-03-05");
        assert_eq!(format_ymd(99, 1, 2), "0099-01-02");
        assert_eq!(format_ymd(-44, 3, 15), "-0044-03-15");

        assert_eq!(extract_iso_ymd("2026-12-22"), "2026-12-22");
        assert_eq!(extract_iso_ymd("2026-12-22 14:30:00"), "2026-12-22");
        assert_eq!(
            extract_iso_ymd("2026-12-22 14:30:00.123456+01"),
            "2026-12-22"
        );
        assert_eq!(extract_iso_ymd("2026-12-22T09:15:00Z"), "2026-12-22");
        assert_eq!(extract_iso_ymd("infinity"), "infinity");
        assert_eq!(extract_iso_ymd("-infinity"), "-infinity");
    }

    #[test]
    fn normalize_pg_money_handles_locales_and_negatives() {
        assert_eq!(normalize_pg_money("$1,234.56"), "1234.56");
        assert_eq!(normalize_pg_money("-$1,234.56"), "-1234.56");
        assert_eq!(normalize_pg_money("($1,234.56)"), "-1234.56");
        assert_eq!(normalize_pg_money("$1,234,567.89"), "1234567.89");
        assert_eq!(normalize_pg_money("1.234,56 €"), "1234.56");
        assert_eq!(normalize_pg_money("-1.234,56 €"), "-1234.56");
        assert_eq!(normalize_pg_money("1 234,56 €"), "1234.56");
        assert_eq!(normalize_pg_money("1.234.567,89 €"), "1234567.89");
        assert_eq!(normalize_pg_money("0,50 €"), "0.50");
        assert_eq!(normalize_pg_money("CHF 1'234.56"), "1234.56");
        assert_eq!(normalize_pg_money("¥1,234,567"), "1234567");
        assert_eq!(normalize_pg_money("¥1,234"), "1234");
        assert_eq!(normalize_pg_money("1.234.567 €"), "1234567");
        assert_eq!(normalize_pg_money("$0.50"), "0.50");
        assert_eq!(normalize_pg_money(""), "");
    }

    #[test]
    fn export_cancel_gate_only_fires_while_in_db() {
        let gate = ExportCancelGate::new();
        let cancel = AtomicBool::new(false);
        let mut fired = 0usize;

        // Before entering DB (e.g. waiting on exec_lock): must NOT fire cancel.
        ExportCancelGate::cancel_if_in_db(&gate, || fired += 1);
        assert_eq!(fired, 0);

        // While inside DB: fires exactly once.
        let guard = ExportCancelGate::enter_db(&gate, &cancel).expect("should enter");
        ExportCancelGate::cancel_if_in_db(&gate, || fired += 1);
        ExportCancelGate::cancel_if_in_db(&gate, || fired += 1);
        assert_eq!(fired, 1);

        // After leaving DB: must NOT fire cancel on a later query.
        drop(guard);
        let gate2 = ExportCancelGate::new();
        let guard2 = ExportCancelGate::enter_db(&gate2, &cancel).unwrap();
        drop(guard2);
        ExportCancelGate::cancel_if_in_db(&gate2, || fired += 1);
        assert_eq!(fired, 1);

        // Already cancelled before entering DB: enter_db returns None.
        let gate3 = ExportCancelGate::new();
        cancel.store(true, Ordering::SeqCst);
        assert!(ExportCancelGate::enter_db(&gate3, &cancel).is_none());
    }
}
