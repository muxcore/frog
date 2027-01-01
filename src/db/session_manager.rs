use crate::cli::ConnectionParams;
use crate::db::completion::{self, Clause, CompletionContext, CompletionPopup};
use crate::db::connection::{
    ColumnInfo, DbConnection, DbSessionInfo, DbType, OracleConnection, QueryRow, TableRef,
};
use crate::db::ddl::{self, DdlTarget, DescribedObject};
use crate::db::export::{
    export_in_memory_csv, format_bytes, format_count, temp_export_path, CsvEstimate,
    CsvExportPhase, CsvExportState, ExportCancelGate, ExportMsg, ExportSource,
    ESTIMATE_SAMPLE_ROWS, EXPORT_BUF_BYTES,
};
use crate::db::metadata::{self, MetaKind, MetaMsg, MetaRequest, MetadataStore};
use crate::db::perf::{self, PerfHistory, PerfSnapshot};
use crate::db::postgres::{pg_quote_ident, PgConnection};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

/// Maximum on-disk history file size before compacting oldest entries (2 MB).
const MAX_HISTORY_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DISK_HISTORY_ENTRIES: usize = 1000;

/// Legacy history location next to the frog binary (used as read fallback so
/// upgrading users keep existing history, and as write fallback if `$HOME` is unavailable).
fn legacy_history_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("frog_history.txt")))
        .unwrap_or_else(|| PathBuf::from("frog_history.txt"))
}

/// Per-user history file path (`$XDG_STATE_HOME/frog/frog_history.txt` or
/// platform equivalent, overridable via `FROG_HISTORY_FILE`). Avoids silent
/// permission failures when `frog` is installed in `/usr/local/bin` or `/usr/bin`.
pub fn history_path() -> PathBuf {
    if let Some(custom) = std::env::var_os("FROG_HISTORY_FILE").filter(|s| !s.is_empty()) {
        return PathBuf::from(custom);
    }
    #[cfg(test)]
    {
        std::env::temp_dir().join(format!("frog_test_history_{}.txt", std::process::id()))
    }
    #[cfg(not(test))]
    {
        if let Some(base) = dirs::state_dir().or_else(dirs::data_local_dir) {
            return base.join("frog").join("frog_history.txt");
        }
        legacy_history_path()
    }
}

fn is_history_marker(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("-- frog@") else {
        return false;
    };
    let Some(ts) = rest.strip_suffix(';') else {
        return false;
    };
    ts.len() == 19
        && ts
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b' ' | b':'))
}

pub(crate) fn parse_history_contents(contents: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    for line in contents.lines() {
        // Lines escaped on write (marker-like SQL content prefixed with one
        // space) are restored verbatim instead of acting as separators.
        if let Some(unescaped) = line
            .strip_prefix(' ')
            .filter(|rest| is_history_marker(rest))
        {
            buf.push_str(unescaped);
            buf.push('\n');
            continue;
        }
        if is_history_marker(line) {
            let stmt = buf.trim().trim_end_matches(';').to_string();
            if !stmt.is_empty() {
                out.push(stmt);
            }
            buf.clear();
        } else {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    let stmt = buf.trim().trim_end_matches(';').to_string();
    if !stmt.is_empty() {
        out.push(stmt);
    }
    out
}

/// Escape SQL content lines that would otherwise parse as history markers.
fn escape_history_sql(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    for (i, line) in sql.lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        if is_history_marker(line) {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

pub fn load_history() -> Vec<String> {
    let primary = history_path();
    let contents = match std::fs::read_to_string(&primary) {
        Ok(c) => c,
        Err(_) => {
            let legacy = legacy_history_path();
            if legacy != primary {
                match std::fs::read_to_string(&legacy) {
                    Ok(c) => c,
                    Err(_) => return Vec::new(),
                }
            } else {
                return Vec::new();
            }
        }
    };
    parse_history_contents(&contents)
}

fn load_history_capped(max: usize) -> Vec<String> {
    let mut h = load_history();
    if h.len() > max {
        let excess = h.len() - max;
        h.drain(0..excess);
    }
    h
}

fn ensure_history_parent(path: &Path) {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        let _ = builder.create(parent);
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::create_dir_all(parent);
    }
}

fn open_history_append(path: &Path) -> std::io::Result<std::fs::File> {
    ensure_history_parent(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Only applied when the file is created: history is owner-only (0o600).
        opts.mode(0o600);
    }
    opts.open(path)
}

fn maybe_compact_history_file(path: &Path) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() <= MAX_HISTORY_FILE_BYTES {
        return;
    }
    let Ok(contents) = std::fs::read_to_string(path) else {
        return;
    };
    let entries = parse_history_contents(&contents);
    let keep_from = entries.len().saturating_sub(MAX_DISK_HISTORY_ENTRIES);
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut compacted = String::new();
    for stmt in &entries[keep_from..] {
        compacted.push_str(&format!("-- frog@{};\n{};\n", ts, escape_history_sql(stmt)));
    }
    // Atomic replace: unique temp in the same dir + O_EXCL + 0600 + fsync + rename,
    // so a crash never leaves a truncated history file, no symlink is clobbered,
    // and the file is never world-readable.
    static HIST_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = HIST_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = path.with_extension(format!(
        "frog-hist-tmp-{}-{}-{}",
        std::process::id(),
        nanos,
        seq
    ));
    let write_ok = (|| -> std::io::Result<()> {
        use std::io::Write;
        ensure_history_parent(&tmp);
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(compacted.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })()
    .is_ok();
    if write_ok {
        let _ = std::fs::rename(&tmp, path);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub fn append_history(sql: &str) {
    use std::io::Write;
    let primary = history_path();
    let entry = format!(
        "-- frog@{};\n{};\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        escape_history_sql(sql.trim().trim_end_matches(';'))
    );
    if let Ok(mut file) = open_history_append(&primary) {
        let _ = file.write_all(entry.as_bytes());
        drop(file);
        maybe_compact_history_file(&primary);
        return;
    }
    let legacy = legacy_history_path();
    if legacy != primary {
        if let Ok(mut file) = open_history_append(&legacy) {
            let _ = file.write_all(entry.as_bytes());
            drop(file);
            maybe_compact_history_file(&legacy);
        }
    }
}

/// Parse a statement for a sqlplus-style `@file.sql` (or `@ file.sql`) directive.
/// Returns the raw path portion (before `;`, whitespace trimmed). `@@` keeps the
/// `@@` prefix so callers know it resolves relative to the including file.
pub fn parse_file_directive(stmt: &str) -> Option<String> {
    let t = stmt.trim();
    if !t.starts_with('@') {
        return None;
    }
    let inner = t.trim_end_matches(';').trim();
    let inner = inner.trim_start_matches('@');
    let inner = inner.trim_start();
    if inner.is_empty() {
        return None;
    }
    // Distinguish `@@name` from `@name`.
    let double = t.starts_with("@@");
    let name = inner.trim().trim_end_matches(';').trim();
    if name.is_empty() {
        return None;
    }
    Some(if double {
        format!("@@{}", name)
    } else {
        name.to_string()
    })
}

/// Load a .sql file and return its split statements.
/// Returns an error string on read failure, with a hint for missing files.
pub fn load_script_file(path: &Path) -> Result<Vec<String>, String> {
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => {
            return Err(format!("Cannot include '{}': not a regular file", path.display()));
        }
        Ok(meta) if meta.len() > SessionManager::MAX_EDITOR_FILE_BYTES => {
            return Err(format!(
                "Cannot include '{}': file is too large ({} bytes, limit {} bytes)",
                path.display(),
                meta.len(),
                SessionManager::MAX_EDITOR_FILE_BYTES
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Helpful hint: @ resolves from CWD, @@ resolves relative to the
            // including file's directory.
            return Err(format!(
                "File not found: '{}'.\n  Tried '{}' (@ resolves from the current working \
                 directory). Use '@@relative/path.sql' to resolve relative to the \
                 including script.",
                path.display(),
                path.display(),
            ));
        }
        Err(e) => return Err(format!("Failed to read file '{}': {}", path.display(), e)),
        Ok(_) => {}
    }
    let content = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read file '{}': {}", path.display(), e))?;
    Ok(SqlEditor::statements_with_ranges(&content)
        .into_iter()
        .map(|(_, _, s)| s)
        .collect())
}

/// Hard cap on total expanded statements across `@`/`@@` includes so a
/// diamond include fan-out cannot trigger exponential OOM.
const MAX_EXPANDED_STATEMENTS: usize = 5000;

/// Recursively expand `@file` and `@@file` directives into their statements.
/// `@@` is resolved relative to the directory of the including file.
/// Returns an error string if any nested file cannot be read.
fn expand_statements(statements: Vec<String>, cwd: &Path) -> Result<Vec<String>, String> {
    fn expand_into(
        stmts: Vec<String>,
        base_dir: &Path,
        cwd: &Path,
        out: &mut Vec<String>,
        depth: usize,
    ) -> Result<(), String> {
        if depth > 32 {
            return Err(format!(
                "Max include depth exceeded while including files in '{}'",
                base_dir.display()
            ));
        }
        for stmt in stmts {
            if out.len() >= MAX_EXPANDED_STATEMENTS {
                return Err(format!(
                    "Max expanded statement limit ({}) exceeded",
                    MAX_EXPANDED_STATEMENTS
                ));
            }
            match parse_file_directive(&stmt) {
                Some(raw) => {
                    let is_sibling = raw.starts_with("@@");
                    let raw_path = raw.trim_start_matches("@@").trim();
                    let path = PathBuf::from(raw_path);
                    let base = if is_sibling { base_dir } else { cwd };
                    let resolved = if path.is_absolute() {
                        path
                    } else {
                        base.join(path)
                    };
                    let nested = load_script_file(&resolved)?;
                    let parent = resolved
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| base_dir.to_path_buf());
                    let base_for_nested = parent.as_path();
                    expand_into(nested, base_for_nested, cwd, out, depth + 1)?;
                }
                None => out.push(stmt),
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    expand_into(statements, cwd, cwd, &mut out, 0)?;
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct SqlEditor {
    pub lines: Vec<String>,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub scroll_offset: usize,
    /// Horizontal scroll in display cells (for lines wider than the pane).
    pub col_offset: usize,
    /// File this buffer was opened from / will save to (`:e`, `Ctrl+X Ctrl+F`).
    /// `None` = scratch buffer (never saved). Shown in the editor title,
    /// tab and status bar; `dirty` drives the `*` marker and quit guards.
    pub file_path: Option<PathBuf>,
    /// True after any user edit since the last open/save. Set in `push_undo`
    /// (every mutating method funnels through it) and in `undo`/`redo`;
    /// cleared by `load_file_text` / `mark_saved` / `new_file`.
    pub dirty: bool,
    undo_stack: std::collections::VecDeque<(Vec<String>, usize, usize)>,
    redo_stack: Vec<(Vec<String>, usize, usize)>,
    /// Monotonic counter bumped on every edit; keys cached statement bounds and
    /// max display width so idle/unchanged frames don't re-scan the whole file.
    edit_version: u64,
    cached_stmt_rows: std::cell::Cell<Option<(u64, usize, usize, usize, Option<(usize, usize)>)>>,
    cached_max_width: std::cell::Cell<Option<(u64, usize, usize, usize)>>,
}

/// Rectangular cell selection in the result table. Row endpoints are
/// `None` for the header row (column names), `Some(r)` for absolute
/// data-row indices; columns are absolute indices. Built by mouse drag in
/// Table view, copied as header + TSV (no box borders) on release.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TableSelection {
    pub anchor_row: Option<usize>,
    pub anchor_col: usize,
    pub cursor_row: Option<usize>,
    pub cursor_col: usize,
}

impl TableSelection {
    /// Endpoints ordered so `start <= end` (row-major; the header sorts
    /// before every data row).
    pub fn ordered(&self) -> ((Option<usize>, usize), (Option<usize>, usize)) {
        let a = (self.anchor_row, self.anchor_col);
        let b = (self.cursor_row, self.cursor_col);
        if a <= b {
            (a, b)
        } else {
            (b, a)
        }
    }

    pub fn is_empty(&self) -> bool {
        let (a, b) = self.ordered();
        a == b
    }

    /// Clamp to the data dimensions. Rows stay `Option` (`None` = header);
    /// returns `None` for an empty selection or when there is nothing to
    /// copy (no columns, or neither header-selectable columns... ).
    /// With zero data rows a header-only selection still clamps fine.
    pub fn clamp(&self, total_rows: usize, total_cols: usize) -> Option<TableRect> {
        if self.is_empty() || total_cols == 0 {
            return None;
        }
        let ((r0, raw_c0), (r1, raw_c1)) = self.ordered();
        // Reverse-diagonal drags (bottom-left to top-right) have raw_c0 > raw_c1;
        // normalize the column span independently of row order.
        let c0 = raw_c0.min(raw_c1).min(total_cols - 1);
        let c1 = raw_c0.max(raw_c1).min(total_cols - 1);
        if total_rows == 0 {
            return Some(((None, c0), (None, c1)));
        }
        let r1 = r1.map(|r| r.min(total_rows - 1));
        let max_r = r1.unwrap_or(total_rows - 1);
        let r0 = r0.map(|r| r.min(max_r));
        Some(((r0, c0), (r1, c1)))
    }
}

/// In-editor drag selection (row + byte-column endpoints, both kept on char
/// boundaries). Created by mouse-drag with capture ON, copied to the
/// clipboard on release — no terminal-native selection needed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EditorSelection {
    pub anchor_row: usize,
    pub anchor_col: usize,
    pub cursor_row: usize,
    pub cursor_col: usize,
}

impl EditorSelection {
    /// Endpoints ordered so `start <= end` (row-major).
    pub fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        let a = (self.anchor_row, self.anchor_col);
        let b = (self.cursor_row, self.cursor_col);
        if a <= b {
            (a, b)
        } else {
            (b, a)
        }
    }

    pub fn is_empty(&self) -> bool {
        let (a, b) = self.ordered();
        a == b
    }
}

/// Ordered, clamped table-selection endpoints: `((r0, c0), (r1, c1))`.
/// Rows are `None` for the header row.
pub type TableRect = ((Option<usize>, usize), (Option<usize>, usize));

impl Default for SqlEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl SqlEditor {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            cursor_row: 0,
            cursor_col: 0,
            scroll_offset: 0,
            col_offset: 0,
            file_path: None,
            dirty: false,
            undo_stack: std::collections::VecDeque::new(),
            redo_stack: Vec::new(),
            edit_version: 0,
            cached_stmt_rows: std::cell::Cell::new(None),
            cached_max_width: std::cell::Cell::new(None),
        }
    }

    fn push_undo(&mut self) {
        // Check for duplicate before cloning the entire buffer; cap at 100
        // snapshots using VecDeque::pop_front (O(1) instead of Vec::remove(0)).
        if self.undo_stack.back().is_some_and(|(l, r, c)| {
            *r == self.cursor_row && *c == self.cursor_col && l == &self.lines
        }) {
            return;
        }
        self.undo_stack
            .push_back((self.lines.clone(), self.cursor_row, self.cursor_col));
        if self.undo_stack.len() > 100 {
            self.undo_stack.pop_front();
        }
        self.redo_stack.clear();
        self.dirty = true;
        self.edit_version = self.edit_version.wrapping_add(1);
    }

    /// Whether there is at least one undone edit available to redo.
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// Undo the last edit (Alt+Z / Ctrl+/ / Ctrl+_ / Ctrl+X u). Returns true when something changed.
    pub fn undo(&mut self) -> bool {
        let Some((lines, row, col)) = self.undo_stack.pop_back() else {
            return false;
        };
        self.redo_stack
            .push((self.lines.clone(), self.cursor_row, self.cursor_col));
        self.lines = lines;
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_row = row.min(self.lines.len().saturating_sub(1));
        self.cursor_col = col;
        self.snap_cursor_to_char_boundary();
        self.dirty = true;
        self.edit_version = self.edit_version.wrapping_add(1);
        true
    }

    /// Redo an undone edit (Alt+Shift+Z). Returns true when something changed.
    pub fn redo(&mut self) -> bool {
        let Some((lines, row, col)) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack
            .push_back((self.lines.clone(), self.cursor_row, self.cursor_col));
        self.lines = lines;
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_row = row.min(self.lines.len().saturating_sub(1));
        self.cursor_col = col;
        self.snap_cursor_to_char_boundary();
        self.dirty = true;
        self.edit_version = self.edit_version.wrapping_add(1);
        true
    }

    /// Replace the whole buffer with file content: parks the cursor at the
    /// top, drops undo history (fresh baseline) and marks the buffer clean.
    /// Newlines are normalized (`\r\n`, lone `\r` -> `\n`).
    pub fn load_file_text(&mut self, path: PathBuf, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        self.lines = normalized.split('\n').map(|s| s.to_string()).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.scroll_offset = 0;
        self.col_offset = 0;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.file_path = Some(path);
        self.dirty = false;
        self.edit_version = self.edit_version.wrapping_add(1);
    }

    /// Fresh scratch buffer (used by `:new` / `Ctrl+X Ctrl+N`): clears the
    /// undo baseline, drops any file association and marks the buffer clean
    /// (an empty untitled buffer is not "unsaved work").
    pub fn new_file(&mut self) {
        self.lines = vec![String::new()];
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.scroll_offset = 0;
        self.col_offset = 0;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.file_path = None;
        self.dirty = false;
        self.edit_version = self.edit_version.wrapping_add(1);
    }

    /// Mark the buffer clean after a successful save (and optionally adopt
    /// a new path for save-as).
    pub fn mark_saved(&mut self, path: Option<PathBuf>) {
        if let Some(p) = path {
            self.file_path = Some(p);
        }
        self.dirty = false;
    }

    /// Short label for titles/status: basename if a file is attached,
    /// otherwise the fallback (usually "untitled").
    pub fn file_name(&self) -> Option<String> {
        self.file_path.as_ref().and_then(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
    }

    /// Full path for titles/status, lossy-decoded.
    pub fn file_display(&self) -> Option<String> {
        self.file_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn is_word_char(c: char) -> bool {
        c.is_alphanumeric() || matches!(c, '_' | '$' | '#')
    }

    /// Move one word left (Emacs Alt+B semantics, ASCII/Unicode aware).
    pub fn move_word_left(&mut self) {
        self.snap_cursor_to_char_boundary();
        // Step 1: skip separators (and newlines) backward.
        loop {
            if self.cursor_col > 0 {
                let line = &self.lines[self.cursor_row];
                let ch = line[..self.cursor_col].chars().next_back().unwrap_or(' ');
                if Self::is_word_char(ch) {
                    break;
                }
                let prev = line[..self.cursor_col]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                self.cursor_col = prev;
            } else if self.cursor_row > 0 {
                self.cursor_row -= 1;
                self.cursor_col = self.lines[self.cursor_row].len();
                // A newline is a separator: keep skipping (may land in words above).
                if self.cursor_col == 0 {
                    continue;
                }
            } else {
                return;
            }
        }
        // Step 2: skip the word itself backward to its start.
        loop {
            if self.cursor_col == 0 {
                return;
            }
            let line = &self.lines[self.cursor_row];
            let ch = line[..self.cursor_col].chars().next_back().unwrap_or(' ');
            if !Self::is_word_char(ch) {
                return;
            }
            let prev = line[..self.cursor_col]
                .char_indices()
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.cursor_col = prev;
        }
    }

    /// Move one word right (Emacs Alt+F semantics).
    pub fn move_word_right(&mut self) {
        self.snap_cursor_to_char_boundary();
        let mut jumped_line = false;
        loop {
            let len = self.lines[self.cursor_row].len();
            if self.cursor_col < len {
                let line = &self.lines[self.cursor_row];
                let ch = line[self.cursor_col..].chars().next().unwrap_or(' ');
                let next = self.cursor_col + ch.len_utf8();
                self.cursor_col = next;
                if Self::is_word_char(ch) {
                    // Stop at end of word: next char is non-word or EOL.
                    let after = line[self.cursor_col..].chars().next();
                    if after.is_none_or(|a| !Self::is_word_char(a)) {
                        break;
                    }
                }
            } else if self.cursor_row + 1 < self.lines.len() {
                self.cursor_row += 1;
                self.cursor_col = 0;
                jumped_line = true;
                break;
            } else {
                break;
            }
        }
        if jumped_line {
            return;
        }
        // Skip one run of separators so repeated presses advance word by word.
        while let Some(ch) = self.lines[self.cursor_row][self.cursor_col..]
            .chars()
            .next()
            .filter(|c| !Self::is_word_char(*c))
        {
            self.cursor_col += ch.len_utf8();
            if let Some(next) = self.lines[self.cursor_row][self.cursor_col..].chars().next() {
                if Self::is_word_char(next) {
                    break;
                }
            } else {
                break;
            }
        }
    }

    /// Display-cell width of `line[..col]` (byte col -> terminal cells).
    pub fn visual_col(&self, row: usize, col: usize) -> usize {
        use unicode_width::UnicodeWidthStr;
        let line = self.lines.get(row).map(String::as_str).unwrap_or("");
        let mut col = col.min(line.len());
        while col > 0 && !line.is_char_boundary(col) {
            col -= 1;
        }
        UnicodeWidthStr::width(&line[..col])
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn set_text(&mut self, text: &str) {
        self.push_undo();
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        self.lines = normalized.split('\n').map(|s| s.to_string()).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.scroll_offset = 0;
        self.col_offset = 0;
    }

    pub fn insert_char(&mut self, c: char) {
        if c.is_control() {
            return;
        }
        self.push_undo();
        self.snap_cursor_to_char_boundary();
        let line = &mut self.lines[self.cursor_row];
        line.insert(self.cursor_col, c);
        self.cursor_col += c.len_utf8();
    }

    /// Insert a (possibly multi-line) string as a single undoable edit.
    /// Tabs expand to 4 spaces; other control characters (except `\n`) are dropped.
    pub fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let has_effect = text
            .chars()
            .any(|c| c == '\n' || c == '\t' || !c.is_control());
        if !has_effect {
            return;
        }
        self.push_undo();
        self.snap_cursor_to_char_boundary();
        // O(N) insertion: split on '\n', sanitize each segment once, and
        // splice middle lines in one Vec::splice instead of shifting per char/line.
        let mut segments: Vec<String> = text
            .split('\n')
            .map(|seg| {
                let mut out = String::with_capacity(seg.len());
                for c in seg.chars() {
                    if c == '\t' {
                        out.push_str("    ");
                    } else if !c.is_control() {
                        out.push(c);
                    }
                }
                out
            })
            .collect();
        if segments.len() == 1 {
            let seg = &segments[0];
            self.lines[self.cursor_row].insert_str(self.cursor_col, seg);
            self.cursor_col += seg.len();
        } else {
            let tail = self.lines[self.cursor_row].split_off(self.cursor_col);
            let first = segments.remove(0);
            self.lines[self.cursor_row].push_str(&first);
            let last_added_len = segments.last().map_or(0, String::len);
            if let Some(last) = segments.last_mut() {
                last.push_str(&tail);
            }
            let added = segments.len();
            self.lines
                .splice(self.cursor_row + 1..self.cursor_row + 1, segments);
            self.cursor_row += added;
            self.cursor_col = last_added_len;
        }
    }

    /// Clear the entire current line as a single undoable edit (`Ctrl+U`).
    pub fn clear_line(&mut self) {
        if !self.lines[self.cursor_row].is_empty() {
            self.push_undo();
            self.lines[self.cursor_row].clear();
        }
        self.cursor_col = 0;
    }

    pub fn backspace(&mut self) {
        self.push_undo();
        self.snap_cursor_to_char_boundary();
        if self.cursor_col > 0 {
            let line = &mut self.lines[self.cursor_row];
            let before = &line[..self.cursor_col];
            let prev = before
                .char_indices()
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(0);
            line.replace_range(prev..self.cursor_col, "");
            self.cursor_col = prev;
        } else if self.cursor_row > 0 {
            let cur = self.lines.remove(self.cursor_row);
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].len();
            self.lines[self.cursor_row].push_str(&cur);
        }
        if self.lines.is_empty() {
            self.lines.push(String::new());
            self.cursor_row = 0;
            self.cursor_col = 0;
        }
    }

    pub fn delete(&mut self) {
        self.push_undo();
        self.snap_cursor_to_char_boundary();
        if self.cursor_col < self.lines[self.cursor_row].len() {
            let line = &mut self.lines[self.cursor_row];
            let rest = &line[self.cursor_col..];
            let next = self.cursor_col + rest.chars().next().map(|c| c.len_utf8()).unwrap_or(0);
            line.replace_range(self.cursor_col..next, "");
        } else if self.cursor_row + 1 < self.lines.len() {
            let next_line = self.lines.remove(self.cursor_row + 1);
            self.lines[self.cursor_row].push_str(&next_line);
        }
        if self.lines.is_empty() {
            self.lines.push(String::new());
            self.cursor_row = 0;
            self.cursor_col = 0;
        }
    }

    /// Kill from cursor to end of line, or join with the next line when at EOL
    /// (Emacs `kill-line` semantics). Returns the killed text (empty at EOF).
    pub fn kill_line(&mut self) -> String {
        self.snap_cursor_to_char_boundary();
        if self.cursor_col < self.lines[self.cursor_row].len() {
            self.push_undo();
            self.lines[self.cursor_row].split_off(self.cursor_col)
        } else if self.cursor_row + 1 < self.lines.len() {
            self.push_undo();
            let next_line = self.lines.remove(self.cursor_row + 1);
            self.lines[self.cursor_row].push_str(&next_line);
            "\n".to_string()
        } else {
            String::new()
        }
    }

    /// Kill from cursor forward to the end of the next word (Emacs `kill-word`
    /// semantics: skips non-word chars/newlines, then the word itself, stopping
    /// before trailing whitespace/punctuation). Returns the killed text.
    pub fn kill_word_forward(&mut self) -> String {
        self.snap_cursor_to_char_boundary();
        let start = (self.cursor_row, self.cursor_col);
        let (mut r, mut c) = start;
        // Step 1: skip separators (and newlines) forward.
        loop {
            let line = &self.lines[r];
            if c < line.len() {
                let ch = line[c..].chars().next().unwrap_or(' ');
                if Self::is_word_char(ch) {
                    break;
                }
                c += ch.len_utf8();
            } else if r + 1 < self.lines.len() {
                r += 1;
                c = 0;
            } else {
                break;
            }
        }
        // Step 2: skip the word itself forward.
        while c < self.lines[r].len() {
            let ch = self.lines[r][c..].chars().next().unwrap_or(' ');
            if !Self::is_word_char(ch) {
                break;
            }
            c += ch.len_utf8();
        }
        let end = (r, c);
        if start == end {
            return String::new();
        }
        let killed = self.text_range(start, end);
        self.delete_range(start, end);
        killed
    }

    /// Kill from cursor backward to the start of the previous word (Emacs
    /// `backward-kill-word` semantics). Returns the killed text.
    pub fn kill_word_backward(&mut self) -> String {
        self.snap_cursor_to_char_boundary();
        let end = (self.cursor_row, self.cursor_col);
        self.move_word_left();
        let start = (self.cursor_row, self.cursor_col);
        // Restore cursor so the undo snapshot records the pre-kill position.
        self.cursor_row = end.0;
        self.cursor_col = end.1;
        if start == end {
            return String::new();
        }
        let killed = self.text_range(start, end);
        self.delete_range(start, end);
        killed
    }

    /// Return the text covered by `start..end` ((row, byte-col),
    /// order-insensitive). Endpoints are clamped and floored to char boundaries.
    pub fn text_range(&self, start: (usize, usize), end: (usize, usize)) -> String {
        if self.lines.is_empty() || start == end {
            return String::new();
        }
        let ((sr, sc), (er, ec)) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let snap = |line: &str, mut col: usize| -> usize {
            col = col.min(line.len());
            while col > 0 && !line.is_char_boundary(col) {
                col -= 1;
            }
            col
        };
        let last = self.lines.len() - 1;
        let (sr, er) = (sr.min(last), er.min(last));
        if sr == er {
            let line = &self.lines[sr];
            let (mut a, mut b) = (snap(line, sc), snap(line, ec));
            if a > b {
                std::mem::swap(&mut a, &mut b);
            }
            return line[a..b].to_string();
        }
        let mut parts = Vec::with_capacity(er - sr + 1);
        for r in sr..=er {
            let line = &self.lines[r];
            let a = if r == sr { snap(line, sc) } else { 0 };
            let b = if r == er { snap(line, ec) } else { line.len() };
            parts.push(line[a.min(b)..b.max(a)].to_string());
        }
        parts.join("\n")
    }

    pub fn newline(&mut self) {
        self.push_undo();
        self.snap_cursor_to_char_boundary();
        let rest = self.lines[self.cursor_row].split_off(self.cursor_col);
        self.lines.insert(self.cursor_row + 1, rest);
        self.cursor_row += 1;
        self.cursor_col = 0;
    }

    /// Delete the text range from `start` to `end` ((row, byte-col),
    /// order-insensitive) and park the cursor at `start`. Joins the remaining
    /// head/tail lines. Endpoints are clamped and floored to char
    /// boundaries, so a stale drag-selection can never panic.
    pub fn delete_range(&mut self, start: (usize, usize), end: (usize, usize)) {
        // Order row-major so reversed drags delete instead of no-op.
        let (start, end) = if start <= end { (start, end) } else { (end, start) };
        // No-op for empty ranges: don't pollute the undo stack.
        if start == end {
            return;
        }
        self.push_undo();
        let snap = |line: &str, mut col: usize| -> usize {
            col = col.min(line.len());
            while col > 0 && !line.is_char_boundary(col) {
                col -= 1;
            }
            col
        };
        let last = self.lines.len().saturating_sub(1);
        let (sr, er) = (start.0.min(last), end.0.min(last));
        if sr > er {
            return;
        }
        let sc = snap(&self.lines[sr], start.1);
        let ec = snap(&self.lines[er], end.1);
        if sr == er {
            let (a, b) = (sc.min(ec), sc.max(ec));
            self.lines[sr].replace_range(a..b, "");
        } else {
            let tail = self.lines[er][ec..].to_string();
            self.lines[sr].truncate(sc);
            self.lines[sr].push_str(&tail);
            self.lines.drain(sr + 1..=er);
            if self.lines.is_empty() {
                self.lines.push(String::new());
            }
        }
        self.cursor_row = sr.min(self.lines.len().saturating_sub(1));
        self.cursor_col = sc.min(self.lines[self.cursor_row].len());
        self.snap_cursor_to_char_boundary();
    }

    pub fn move_left(&mut self) {
        self.snap_cursor_to_char_boundary();
        if self.cursor_col > 0 {
            let line = &self.lines[self.cursor_row];
            self.cursor_col = line[..self.cursor_col]
                .char_indices()
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(0);
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].len();
        }
    }

    pub fn move_right(&mut self) {
        self.snap_cursor_to_char_boundary();
        let len = self.lines[self.cursor_row].len();
        if self.cursor_col < len {
            let line = &self.lines[self.cursor_row];
            self.cursor_col += line[self.cursor_col..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(1);
        } else if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.cursor_col = 0;
        }
    }

    pub fn snap_cursor_to_char_boundary(&mut self) {
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_row = self.cursor_row.min(self.lines.len().saturating_sub(1));
        let len = self.lines[self.cursor_row].len();
        self.cursor_col = self.cursor_col.min(len);
        // Floor to the previous char boundary: the cursor may sit inside a
        // multi-byte char after a vertical move (kept byte column) onto a
        // line starting with e.g. a `│` border glyph pasted from a table.
        // (This was a hard crash: `delete`/`backspace` sliced at byte 1 of
        // a 3-byte char.)
        while self.cursor_col > 0
            && !self.lines[self.cursor_row].is_char_boundary(self.cursor_col)
        {
            self.cursor_col -= 1;
        }
    }

    pub fn move_to_start(&mut self) {
        self.cursor_row = 0;
        self.cursor_col = 0;
    }

    pub fn move_to_end(&mut self) {
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_row = self.lines.len() - 1;
        self.cursor_col = self.lines[self.cursor_row].len();
    }

    pub fn move_to_line_start(&mut self) {
        self.cursor_col = 0;
    }

    pub fn move_to_line_end(&mut self) {
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.cursor_row = self.cursor_row.min(self.lines.len() - 1);
        self.cursor_col = self.lines[self.cursor_row].len();
    }

    pub fn move_up(&mut self) {
        if self.cursor_row > 0 {
            self.cursor_row -= 1;
            let len = self.lines[self.cursor_row].len();
            if self.cursor_col > len {
                self.cursor_col = len;
            }
            self.snap_cursor_to_char_boundary();
        }
    }

    pub fn move_down(&mut self) {
        if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            let len = self.lines[self.cursor_row].len();
            if self.cursor_col > len {
                self.cursor_col = len;
            }
            self.snap_cursor_to_char_boundary();
        }
    }

    pub fn ensure_cursor_visible(&mut self, visible_height: usize) {
        self.ensure_cursor_visible_sized(visible_height, usize::MAX);
    }

    /// Keep the cursor inside a `visible_height` x `visible_width` viewport,
    /// adjusting both the vertical scroll and the horizontal display-cell
    /// offset (`col_offset`) so long lines scroll sideways instead of
    /// clipping.
    pub fn ensure_cursor_visible_sized(&mut self, visible_height: usize, visible_width: usize) {
        if visible_height > 0 {
            if self.cursor_row < self.scroll_offset {
                self.scroll_offset = self.cursor_row;
            } else if self.cursor_row >= self.scroll_offset + visible_height {
                self.scroll_offset = self.cursor_row + 1 - visible_height;
            }
        }
        if visible_width == usize::MAX || visible_width == 0 {
            return;
        }
        let vcol = self.visual_col(self.cursor_row, self.cursor_col);
        if vcol < self.col_offset {
            self.col_offset = vcol;
        } else if vcol >= self.col_offset + visible_width {
            self.col_offset = vcol + 1 - visible_width;
        }
    }

    pub fn cursor_char_offset(&self) -> usize {
        let mut off = 0;
        for (i, line) in self.lines.iter().enumerate() {
            if i == self.cursor_row {
                // Floor to a char boundary: the byte column may sit inside
                // a multi-byte char after a vertical move.
                let mut col = self.cursor_col.min(line.len());
                while col > 0 && !line.is_char_boundary(col) {
                    col -= 1;
                }
                off += col;
                break;
            }
            off += line.len() + 1;
        }
        off
    }

    /// Split the full editor text into SQL statements with char ranges.
    ///
    /// The scanner is SQL-aware: it tracks single/double-quoted literals and
    /// `--` / `/* */` comments so a `;` inside them is not treated as a
    /// terminator. PL/SQL blocks (`DECLARE`/`BEGIN`/`CREATE ... PROCEDURE|...`)
    /// are kept as a single statement; the block terminates only at `END;`.
    /// Lines containing only `/` still act as a sqlplus-style terminator.
    pub fn statements_with_ranges(text: &str) -> Vec<(usize, usize, String)> {
        crate::db::sql_scan::statement_ranges(text)
    }

    /// The statement the cursor currently points at.
    pub fn current_statement(&self) -> Option<String> {
        let text = self.text();
        let off = self.cursor_char_offset();
        let stmts = Self::statements_with_ranges(&text);
        if stmts.is_empty() {
            return None;
        }
        for (s, e, stmt) in &stmts {
            if off >= *s && off < *e {
                return Some(stmt.clone());
            }
        }
        // cursor in whitespace between statements: take next statement, else last
        for (s, _e, stmt) in &stmts {
            if off < *s {
                return Some(stmt.clone());
            }
        }
        stmts.last().map(|(_, _, t)| t.clone())
    }

    /// Cached maximum display width (in terminal cells) across all lines.
    pub fn max_line_width(&self) -> usize {
        let total_bytes: usize = self.lines.iter().map(String::len).sum();
        let key = (self.edit_version, self.lines.len(), total_bytes);
        if let Some((v, n, b, w)) = self.cached_max_width.get() {
            if (v, n, b) == key {
                return w;
            }
        }
        let w = self
            .lines
            .iter()
            .map(|l| unicode_width::UnicodeWidthStr::width(l.as_str()))
            .max()
            .unwrap_or(0);
        self.cached_max_width.set(Some((key.0, key.1, key.2, w)));
        w
    }

    /// Row range of the statement the cursor is in (for highlighting).
    /// Cached per `(edit_version, line_count, total_bytes, cursor_row)`.
    pub fn current_statement_rows(&self) -> Option<(usize, usize)> {
        let total_bytes: usize = self.lines.iter().map(String::len).sum();
        let key = (
            self.edit_version,
            self.lines.len(),
            total_bytes,
            self.cursor_row,
        );
        if let Some((v, n, b, r, cached)) = self.cached_stmt_rows.get() {
            if (v, n, b, r) == key {
                return cached;
            }
        }
        let res = self.compute_current_statement_rows();
        self.cached_stmt_rows
            .set(Some((key.0, key.1, key.2, key.3, res)));
        res
    }

    fn compute_current_statement_rows(&self) -> Option<(usize, usize)> {
        let text = self.text();
        let off = self.cursor_char_offset();
        let stmts = Self::statements_with_ranges(&text);
        if stmts.is_empty() {
            return None;
        }
        let (cs, ce) = {
            let mut found: Option<(usize, usize)> = None;
            for (s, e, _) in &stmts {
                if off >= *s && off < *e {
                    found = Some((*s, *e));
                    break;
                }
            }
            if found.is_none() {
                for (s, e, _) in &stmts {
                    if off < *s {
                        found = Some((*s, *e));
                        break;
                    }
                }
            }
            found.or_else(|| stmts.last().map(|(s, e, _)| (*s, *e)))
        }?;

        let mut row_start = 0usize;
        let mut row_end = 0usize;
        let mut cum = 0usize;
        for (i, line) in self.lines.iter().enumerate() {
            let line_start = cum;
            let line_end = cum + line.len();
            if line_start <= cs && cs <= line_end {
                row_start = i;
            }
            if line_start < ce && ce <= line_end + 1 {
                row_end = i;
            }
            cum = line_end + 1;
        }
        Some((row_start, row_end.max(row_start)))
    }

    pub fn all_statements(&self) -> Vec<String> {
        Self::statements_with_ranges(&self.text())
            .into_iter()
            .map(|(_, _, s)| s)
            .collect()
    }
}

pub struct Session {
    pub id: usize,
    pub name: String,
    /// Optional Toad-style environment border & accent color (`FROG_COLOR`,
    /// `--color`, `config.yml` connection/ui `color`, or `:color <name>`).
    pub env_color: Option<ratatui::style::Color>,
    pub is_connected: bool,
    pub connecting: bool,
    pub connect_error: Option<String>,
    pub query_history: Vec<String>,
    pub history_cursor: usize,
    pub history_scroll: usize,
    pub help_scroll: usize,
    pub results: Vec<QueryRow>,
    pub scroll_offset: usize,
    pub col_scroll_offset: usize,
    /// Rectangular cell selection in the result table (absolute data-row /
    /// column indices). Built by mouse drag in Table view; copied as
    /// header + TSV (no box borders) on release via `selected_table_text`.
    pub table_selection: Option<TableSelection>,
    pub editor: SqlEditor,
    /// Synced working directory for open (`Ctrl+X Ctrl+F`), save (`Ctrl+X Ctrl+S`/`Ctrl+W`),
    /// and dired (`Ctrl+X d`). Updated whenever a file is opened/saved or dired navigates.
    pub file_dir: PathBuf,
    /// Optional mg-style directory browser hosted inside the SQL editor pane (`Ctrl+X d` / `:dired`).
    pub dired: Option<crate::tui::dired::DiredState>,
    /// Current text selection in the editor (None = no selection). Created by
    /// mouse-drag, Shift+motion, or an active Emacs mark (`Ctrl+X Space` / `Ctrl+X m`).
    pub editor_selection: Option<EditorSelection>,
    /// Whether an Emacs-style persistent mark is active (`Ctrl+X Space` / `Ctrl+X m`).
    /// While true, plain cursor motions extend `editor_selection` instead of clearing it.
    pub editor_mark_active: bool,
    pub mode: SessionMode,
    pub pending_query: bool,
    /// True while a further page of the current result set is being fetched
    /// (keeps the existing rows on screen instead of showing the query
    /// placeholder, and prevents duplicate page requests).
    pub paging: bool,
    pub conn_dialog: ConnectionDialog,
    /// Snapshot of `conn_dialog` taken when `Ctrl+O` opens so `Esc` cancels cleanly.
    pub conn_dialog_backup: Option<ConnectionDialog>,
    /// Endpoint parameters of the currently established connection (password scrubbed).
    pub connected_params: Option<ConnectionParams>,
    /// The last SELECT SQL executed — used for fetching additional pages.
    pub last_sql: Option<String>,
    /// Page size for pagination (default 100).
    pub page_size: usize,
    /// Temporary status message for notifications (e.g., "No more rows").
    pub status_message: Option<String>,
    /// When `status_message` was last set, used to auto-expire stale notices.
    pub status_message_since: Option<std::time::Instant>,
    /// How long a status message is shown before auto-clearing.
    pub status_message_ttl: std::time::Duration,
    /// Monotonic job sequence — bumped for each new execution so results
    /// from an older (superseded) spawn can be ignored as stale.
    pub job_seq: u64,
    /// Monotonic connection sequence — bumped for each connect attempt so
    /// stale or post-close background connects are closed and ignored.
    pub conn_seq: u64,
    /// Serializes query execution on this session's connection so two spawned
    /// worker threads never call ODPI-C concurrently on the same connection
    /// (breaking is the only operation allowed from the UI thread).
    pub exec_lock: Arc<Mutex<()>>,
    /// F2 browser: index of the highlighted session row.
    pub session_view_cursor: usize,
    /// F2 browser: horizontal column scroll offset (`←`/`→` or `h`/`l`).
    pub session_view_col_scroll: usize,
    /// F2 browser: maximum useful horizontal column scroll offset for the last
    /// rendered viewport width (0 when all columns already fit on screen).
    pub session_view_max_col_scroll: usize,
    /// F2 browser: when true, only ACTIVE sessions are shown (`a` toggles).
    pub session_view_active_only: bool,
    /// F2 browser: sorted column index (0..SESSION_VIEW_COL_COUNT), None = DB order (`s` cycles).
    pub session_view_sort_col: Option<usize>,
    /// F2 browser: sort direction for `session_view_sort_col` (`S` toggles).
    pub session_view_sort_desc: bool,
    /// Full SQL text of the highlighted F2 row (loaded on demand).
    pub plan_sql_text: Option<String>,
    /// Persistent load failure for the highlighted F2 row (e.g. idle session
    /// with no SQL_ID). Kept so the SQL pane can show a stable message
    /// instead of flickering between "Loading…" and the placeholder, and so
    /// `poll_f2` does not retry the same row on every frame.
    pub plan_sql_error: Option<String>,
    /// Which session `plan_sql_text`/`plan_result` belong to (`"<sid> <user>"`).
    pub plan_for: Option<String>,
    /// Last explain plan output for the highlighted F2 row.
    pub plan_result: Option<QueryRow>,
    /// Vertical scroll offset of the F2 plan pane.
    pub plan_scroll: usize,
    /// Horizontal (char) scroll offset of the F2 plan pane.
    pub plan_hscroll: usize,
    /// Vertical scroll offset of the F2 current-SQL pane.
    pub sql_scroll: usize,
    /// Last F2 list failure (e.g. missing V$SESSION privileges), shown in
    /// the browser instead of an unexplained empty table.
    pub session_view_error: Option<String>,
    /// Cached F2 session list (v$session / pg_stat_activity). Refreshed on
    /// demand and automatically every `SessionManager::session_refresh_secs`.
    /// Caching avoids hitting the database on every UI frame / cursor move —
    /// previously `fresh_session_list()` queried on each render (~20fps).
    pub session_list_cache: Vec<DbSessionInfo>,
    /// When `session_list_cache` was last refreshed.
    pub session_list_since: Option<std::time::Instant>,
    /// True while a background F2 list refresh is in flight.
    pub session_list_loading: bool,
    /// Monotonic request id for F2 list loads (stale responses dropped).
    pub session_list_req: u64,
    /// True while a background F2 current-SQL load is in flight.
    pub sql_loading: bool,
    /// Monotonic request id for F2 SQL loads (stale responses dropped).
    pub sql_req: u64,
    /// Debounce deadline for the pending F2 SQL preload (`None` = no
    /// preload scheduled). Arrow-key preloads only fire when the cursor
    /// settles (`F2_SQL_DEBOUNCE_MS`), so fast scrolling issues one
    /// capped fetch instead of one full fetch per row.
    pub sql_debounce_until: Option<std::time::Instant>,
    /// Debounce deadline for F12 explorer detail (preview/DDL) loads on cursor
    /// move, so fast scrolling does not queue one WAN query per table.
    pub explorer_debounce_until: Option<std::time::Instant>,
    /// Latest F12 explorer detail request sequence; workers drop stale loads
    /// after acquiring `exec_lock`.
    pub explorer_latest_seq: Arc<std::sync::atomic::AtomicU64>,
    /// Cached transposed/filtered `QueryRow` so `displayed_results` borrows it
    /// with zero cloning across the multiple per-frame callers.
    transpose_cache: Option<((usize, usize, usize, usize, bool), QueryRow)>,
    /// True while a background F2 EXPLAIN is running.
    pub plan_loading: bool,
    /// Monotonic request id for F2 EXPLAIN loads (stale responses dropped).
    pub plan_req: u64,
    /// F12 DB explorer: cached schema tree (lazy-loaded per level).
    pub explorer_schemas: Vec<ExplorerSchema>,
    /// Whether the top-level schema list was loaded at least once.
    pub explorer_loaded: bool,
    /// Number of in-flight background explorer structure loads
    /// (schemas / groups / objects / columns). The tree renders a
    /// loading indicator while nonzero.
    pub explorer_struct_pending: usize,
    /// Cursor into the flattened visible explorer rows.
    pub explorer_cursor: usize,
    /// Vertical scroll offset of the explorer tree pane.
    pub explorer_scroll: usize,
    /// Scroll of the detail/columns pane.
    pub explorer_detail_scroll: usize,
    /// Horizontal scroll of the detail preview table (first visible column).
    pub explorer_detail_col_scroll: usize,
    /// Substring filter (case-insensitive); empty = no filter.
    pub explorer_filter: String,
    /// Whether the filter input line is capturing keystrokes.
    pub explorer_filtering: bool,
    /// Last explorer load failure (shown in the browser).
    pub explorer_error: Option<String>,
    /// Cached catalog metadata for SQL completion (never queried on the
    /// keystroke path; filled by background workers).
    pub metadata: MetadataStore,
    /// Open completion popup, if any.
    pub completion: Option<CompletionPopup>,
    /// F4 Toad-style Object Describe / DDL target currently requested.
    pub ddl_target: Option<DdlTarget>,
    /// F4 resolved object + generated DDL script.
    pub ddl_object: Option<DescribedObject>,
    /// True while a background worker is resolving/generating F4 DDL.
    pub ddl_loading: bool,
    /// Last F4 lookup/DDL error.
    pub ddl_error: Option<String>,
    /// Vertical line scroll in the F4 DDL viewer.
    pub ddl_scroll: usize,
    /// Horizontal column scroll in the F4 DDL viewer.
    pub ddl_hscroll: usize,
    /// Mode to return to when closing F4 (`Query` or `DbExplorer`).
    pub ddl_return_mode: SessionMode,
    /// Monotonic request id for F4 DDL loads (stale responses dropped).
    pub ddl_req_seq: u64,
    /// F6 Performance dashboard: selected DBA query index.
    pub perf_cursor: usize,
    /// Vertical scroll in the F6 result table.
    pub perf_scroll: usize,
    /// Horizontal column scroll in the F6 result table.
    pub perf_col_scroll: usize,
    /// Vertical scroll in the F6 SQL query preview box.
    pub perf_sql_scroll: usize,
    /// Whether the underlying DBA SQL text pane is visible in F6 (`v` toggles).
    pub perf_show_sql: bool,
    /// Live 5-second `btop`-style auto-refresh in F6 (`a` toggles).
    pub perf_auto_refresh: bool,
    /// When the F6 telemetry/query was last refreshed.
    pub perf_last_refresh: Option<std::time::Instant>,
    /// Latest F6 top-bar health snapshot.
    pub perf_snapshot: Option<PerfSnapshot>,
    /// Error from the latest F6 snapshot attempt, if any.
    pub perf_snapshot_error: Option<String>,
    /// Rolling time-series history for F6 sparklines.
    pub perf_history: PerfHistory,
    /// Cached F6 query results keyed by query index.
    pub perf_results: HashMap<usize, QueryRow>,
    /// F6 query indexes whose primary DBA SQL previously failed with a
    /// privilege/object error, so the cheaper fallback SQL runs directly
    /// instead of paying for the failing primary on every refresh.
    /// Cleared on (re)connect; a manual re-run (`Enter`/`R`) retries the
    /// primary once in case grants were fixed.
    pub perf_fallback_cache: HashSet<usize>,
    /// True while an F6 background refresh/query is running.
    pub perf_loading: bool,
    /// Shared latest request sequence so superseded rapid F6 cursor moves skip DB work.
    pub perf_latest_seq: Arc<AtomicU64>,
    /// Active CSV export popup state (estimation, delimiter picker, streaming progress).
    pub csv_export: Option<CsvExportState>,
    /// Monotonic request id for CSV export jobs (stale worker messages dropped).
    pub export_req_seq: u64,
}

/// One schema/user node in the F12 explorer tree.
#[derive(Debug, Clone, Default)]
pub struct ExplorerSchema {
    pub name: String,
    pub expanded: bool,
    pub groups: Option<Vec<ExplorerGroup>>,
    pub load_error: Option<String>,
}

/// One type-folder node (Tables, Views, …) inside a schema. Only folders for
/// types the schema actually has are shown (from a dictionary count query).
#[derive(Debug, Clone)]
pub struct ExplorerGroup {
    /// Stable folder key: TABLES, VIEWS, MVIEWS, FOREIGN, INDEXES,
    /// SEQUENCES, FUNCTIONS, PROCEDURES, PACKAGES, TRIGGERS, TYPES.
    pub key: String,
    /// Dictionary object count (may exceed the loaded list when capped).
    pub count: u64,
    pub expanded: bool,
    pub objects: Option<Vec<ExplorerTable>>,
    pub load_error: Option<String>,
}

impl ExplorerGroup {
    fn new(key: String, count: u64) -> Self {
        Self {
            key,
            count,
            expanded: false,
            objects: None,
            load_error: None,
        }
    }

    pub fn label(&self) -> &'static str {
        explorer_group_label(&self.key)
    }
}

/// Display label for a type-folder key.
pub fn explorer_group_label(key: &str) -> &'static str {
    match key {
        "TABLES" => "Tables",
        "VIEWS" => "Views",
        "MVIEWS" => "Materialized Views",
        "FOREIGN" => "Foreign Tables",
        "INDEXES" => "Indexes",
        "SEQUENCES" => "Sequences",
        "FUNCTIONS" => "Functions",
        "PROCEDURES" => "Procedures",
        "PACKAGES" => "Packages",
        "TRIGGERS" => "Triggers",
        "TYPES" => "Types",
        _ => "Objects",
    }
}

/// Fixed folder order inside a schema (DataGrip-style).
fn explorer_group_order(key: &str) -> usize {
    match key {
        "TABLES" => 0,
        "VIEWS" => 1,
        "MVIEWS" => 2,
        "FOREIGN" => 3,
        "INDEXES" => 4,
        "SEQUENCES" => 5,
        "FUNCTIONS" => 6,
        "PROCEDURES" => 7,
        "PACKAGES" => 8,
        "TRIGGERS" => 9,
        "TYPES" => 10,
        _ => 99,
    }
}

/// One table/view/code node in the F12 explorer tree.
#[derive(Debug, Clone)]
pub struct ExplorerTable {
    pub name: String,
    /// "TABLE", "VIEW", or a code kind ("PROCEDURE", "FUNCTION", ...).
    pub kind: String,
    pub expanded: bool,
    pub columns: Option<Vec<ColumnInfo>>,
    pub load_error: Option<String>,
    /// Async 20-row preview for TABLE/VIEW (loaded on selection).
    pub preview: Option<QueryRow>,
    pub preview_loading: bool,
    /// Monotonic id for the latest preview request (first page or page-N), so
    /// a response from an older request can be dropped after a reload.
    pub preview_req: u64,
    /// Failure from loading a further preview page (kept separate from the
    /// already loaded rows so the table stays visible).
    pub preview_error: Option<String>,
    /// Async DDL/source for code objects (TABLE/VIEW synthesize on `d`).
    pub ddl: Option<String>,
    pub ddl_loading: bool,
    pub ddl_error: Option<String>,
}

impl ExplorerTable {
    fn new(name: String, kind: String) -> Self {
        Self {
            name,
            kind,
            expanded: false,
            columns: None,
            load_error: None,
            preview: None,
            preview_loading: false,
            preview_req: 0,
            preview_error: None,
            ddl: None,
            ddl_loading: false,
            ddl_error: None,
        }
    }

    /// Row-bearing objects get a 20-row preview (tables, views,
    /// materialized/foreign tables, sequences).
    pub fn has_preview(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "TABLE" | "VIEW" | "MVIEW" | "FOREIGN TABLE" | "SEQUENCE"
        )
    }

    /// Definition-bearing objects show DDL/source (code, indexes, sequences).
    pub fn has_ddl(&self) -> bool {
        !matches!(
            self.kind.as_str(),
            "TABLE" | "VIEW" | "MVIEW" | "FOREIGN TABLE"
        )
    }

    /// Expandable in the tree (column list underneath).
    pub fn is_expandable(&self) -> bool {
        !matches!(
            self.kind.as_str(),
            "PROCEDURE" | "FUNCTION" | "PACKAGE" | "PACKAGE BODY" | "TRIGGER" | "TYPE"
        )
    }
}

/// Background explorer results (20-row previews + DDL), keyed by session id
/// and fully-qualified object name so stale selections are ignored safely.
#[derive(Debug)]
pub enum ExplorerMsg {
    Preview {
        sid: usize,
        schema: String,
        table: String,
        kind: String,
        /// Per-object request sequence; stale responses are dropped.
        req: u64,
        result: QueryRow,
    },
    Ddl {
        sid: usize,
        schema: String,
        name: String,
        kind: String,
        result: Result<String, String>,
    },
    /// Worker dropped a stale preview/DDL load after acquiring `exec_lock`.
    Skipped {
        sid: usize,
        schema: String,
        name: String,
        kind: String,
        req: Option<u64>,
    },
}

/// One flattened, visible row of the explorer tree (tree order).
#[derive(Debug, Clone)]
pub enum ExplorerRow {
    Schema {
        idx: usize,
    },
    Group {
        sidx: usize,
        gidx: usize,
    },
    Table {
        sidx: usize,
        gidx: usize,
        tidx: usize,
    },
    Column {
        sidx: usize,
        gidx: usize,
        tidx: usize,
        cidx: usize,
    },
}

#[derive(Clone)]
pub struct ConnectionDialog {
    pub db_type: DbType,
    pub host: String,
    pub port: String,
    pub service: String,
    pub database: String,
    pub user: String,
    pub password: String,
    pub active_field: usize,
    /// Byte offset of the insertion cursor within the active field.
    pub cursor: usize,
}

impl std::fmt::Debug for ConnectionDialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionDialog")
            .field("db_type", &self.db_type)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("service", &self.service)
            .field("database", &self.database)
            .field("user", &self.user)
            .field(
                "password",
                &if self.password.is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            )
            .field("active_field", &self.active_field)
            .field("cursor", &self.cursor)
            .finish()
    }
}

impl Default for ConnectionDialog {
    fn default() -> Self {
        Self {
            db_type: DbType::Oracle,
            host: String::from("localhost"),
            port: String::from("1521"),
            service: String::from("ORCL"),
            database: String::from("postgres"),
            user: String::new(),
            password: String::new(),
            active_field: 0,
            cursor: 0,
        }
    }
}

impl ConnectionDialog {
    /// Field order: 0 = Type, 1 = Host, 2 = Port, 3 = Service/Database,
    /// 4 = User, 5 = Password.
    pub const FIELD_COUNT: usize = 6;

    /// Whether the type selector row is active (not a text field).
    pub fn is_type_field(&self) -> bool {
        self.active_field == 0
    }

    /// Label for field 3, depending on the backend.
    pub fn db_name_label(&self) -> &'static str {
        match self.db_type {
            DbType::Oracle => "Service: ",
            DbType::Postgres => "Database:",
        }
    }

    /// Flip Oracle <-> Postgres. When the port still holds the old backend's
    /// default it is switched to the new backend's default as well.
    pub fn toggle_db_type(&mut self) {
        let new_type = match self.db_type {
            DbType::Oracle => DbType::Postgres,
            DbType::Postgres => DbType::Oracle,
        };
        self.set_db_type(new_type);
    }

    pub fn set_db_type(&mut self, db_type: DbType) {
        let old_default = self.db_type.default_port().to_string();
        self.db_type = db_type;
        if self.port == old_default {
            self.port = db_type.default_port().to_string();
        }
        if db_type == DbType::Postgres && self.database.is_empty() && !self.service.is_empty() {
            self.database = self.service.clone();
        }
        if db_type == DbType::Oracle && self.service.is_empty() && !self.database.is_empty() {
            self.service = self.database.clone();
        }
        self.cursor = 0;
    }

    fn field(&self) -> &String {
        match self.active_field {
            1 => &self.host,
            2 => &self.port,
            3 => match self.db_type {
                DbType::Oracle => &self.service,
                DbType::Postgres => &self.database,
            },
            4 => &self.user,
            5 => &self.password,
            _ => &self.host,
        }
    }

    fn field_mut(&mut self) -> &mut String {
        match self.active_field {
            1 => &mut self.host,
            2 => &mut self.port,
            3 => match self.db_type {
                DbType::Oracle => &mut self.service,
                DbType::Postgres => &mut self.database,
            },
            4 => &mut self.user,
            5 => &mut self.password,
            _ => &mut self.host,
        }
    }

    /// Snap the cursor to a valid char boundary inside the active field.
    pub fn clamp_cursor(&mut self) {
        if self.is_type_field() {
            self.cursor = 0;
            return;
        }
        let len = self.field().len();
        let mut pos = self.cursor.min(len);
        while pos > 0 && !self.field().is_char_boundary(pos) {
            pos -= 1;
        }
        self.cursor = pos;
    }

    /// Select a field by index (mod FIELD_COUNT) and park the cursor at its end.
    pub fn select_field(&mut self, idx: usize) {
        self.active_field = idx % Self::FIELD_COUNT;
        if self.is_type_field() {
            self.cursor = 0;
        } else {
            self.cursor = self.field().len();
        }
    }

    /// Insert a character at the cursor (digits only for the port field,
    /// no-op on the type selector row).
    pub fn insert_char(&mut self, c: char) {
        if self.is_type_field() {
            return;
        }
        if c.is_control() || (self.active_field == 2 && !c.is_ascii_digit()) {
            return;
        }
        self.clamp_cursor();
        let at = self.cursor;
        self.field_mut().insert(at, c);
        self.cursor = at + c.len_utf8();
    }

    /// Delete the character before the cursor.
    pub fn backspace(&mut self) {
        if self.is_type_field() {
            return;
        }
        self.clamp_cursor();
        let cur = self.cursor;
        if cur > 0 {
            let prev = self.field()[..cur]
                .char_indices()
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.field_mut().replace_range(prev..cur, "");
            self.cursor = prev;
        }
    }

    /// Delete the character at the cursor.
    pub fn delete(&mut self) {
        if self.is_type_field() {
            return;
        }
        self.clamp_cursor();
        let next = self.field()[self.cursor..]
            .chars()
            .next()
            .map(|c| c.len_utf8())
            .unwrap_or(0);
        if next > 0 {
            let start = self.cursor;
            let end = start + next;
            self.field_mut().replace_range(start..end, "");
        }
    }

    /// Remove everything from the active field.
    pub fn clear_field(&mut self) {
        if self.is_type_field() {
            return;
        }
        self.field_mut().clear();
        self.cursor = 0;
    }

    pub fn cursor_left(&mut self) {
        if self.is_type_field() {
            self.toggle_db_type();
            return;
        }
        self.clamp_cursor();
        if self.cursor > 0 {
            let prev = self.field()[..self.cursor]
                .char_indices()
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.cursor = prev;
        }
    }

    pub fn cursor_right(&mut self) {
        if self.is_type_field() {
            self.toggle_db_type();
            return;
        }
        self.clamp_cursor();
        let s = self.field();
        let next = s[self.cursor..].chars().next().map(|c| c.len_utf8());
        if let Some(n) = next {
            self.cursor += n;
        }
    }

    pub fn cursor_home(&mut self) {
        self.cursor = 0;
    }

    pub fn cursor_end(&mut self) {
        if self.is_type_field() {
            self.cursor = 0;
            return;
        }
        self.cursor = self.field().len();
    }

    /// Build connection parameters from the dialog contents.
    pub fn to_params(&self) -> ConnectionParams {
        let port = self
            .port
            .parse::<u16>()
            .unwrap_or_else(|_| self.db_type.default_port());
        let (service, database) = match self.db_type {
            DbType::Oracle => {
                let service = if self.service.is_empty() {
                    self.database.clone()
                } else {
                    self.service.clone()
                };
                let service = if service.is_empty() {
                    "ORCL".into()
                } else {
                    service
                };
                let database = service.clone();
                (service, database)
            }
            DbType::Postgres => {
                let database = if self.database.is_empty() {
                    if self.service.is_empty() {
                        if self.user.is_empty() {
                            "postgres".into()
                        } else {
                            self.user.clone()
                        }
                    } else {
                        self.service.clone()
                    }
                } else {
                    self.database.clone()
                };
                let service = database.clone();
                (service, database)
            }
        };
        ConnectionParams {
            db_type: self.db_type,
            host: self.host.clone(),
            port,
            service,
            database,
            user: self.user.clone(),
            password: Some(self.password.clone()).filter(|p| !p.is_empty()),
            sslmode: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionMode {
    Query,
    SessionView,
    Help,
    History,
    DbExplorer,
    ObjectDdl,
    Performance,
    ConnectionPickerDialog,
}

impl Session {
    /// Set a status message and start its auto-expiry timer.
    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status_message = Some(msg.into());
        self.status_message_since = Some(std::time::Instant::now());
    }

    /// Clear any status message whose TTL has elapsed.
    pub fn tick_status(&mut self) -> bool {
        if let Some(since) = self.status_message_since {
            if since.elapsed() >= self.status_message_ttl {
                self.status_message = None;
                self.status_message_since = None;
                return true;
            }
        }
        false
    }

    /// Keep `history_cursor` clamped and inside a `visible_height`-row viewport.
    pub fn ensure_history_cursor_visible(&mut self, visible_height: usize) {
        let total = self.query_history.len();
        if total == 0 {
            self.history_cursor = 0;
            self.history_scroll = 0;
            return;
        }
        self.history_cursor = self.history_cursor.min(total - 1);
        if visible_height == 0 {
            self.history_scroll = self.history_scroll.min(total - 1);
            return;
        }
        if self.history_cursor < self.history_scroll {
            self.history_scroll = self.history_cursor;
        } else if self.history_cursor >= self.history_scroll + visible_height {
            self.history_scroll = self.history_cursor + 1 - visible_height;
        }
        let max_scroll = total.saturating_sub(visible_height);
        self.history_scroll = self.history_scroll.min(max_scroll);
    }

    /// Clear any active editor selection and deactivate the Emacs mark.
    pub fn clear_selection(&mut self) {
        self.editor_selection = None;
        self.editor_mark_active = false;
    }

    /// Move the editor cursor via `f`, extending the selection when `extend`
    /// is true (Shift+motion) or `editor_mark_active` is set, and clearing
    /// any selection otherwise.
    pub fn move_editor_cursor(&mut self, extend: bool, f: impl FnOnce(&mut SqlEditor)) {
        let old = (self.editor.cursor_row, self.editor.cursor_col);
        f(&mut self.editor);
        let new = (self.editor.cursor_row, self.editor.cursor_col);
        if extend || self.editor_mark_active {
            match self.editor_selection.as_mut() {
                Some(sel) => {
                    sel.cursor_row = new.0;
                    sel.cursor_col = new.1;
                }
                None => {
                    self.editor_selection = Some(EditorSelection {
                        anchor_row: old.0,
                        anchor_col: old.1,
                        cursor_row: new.0,
                        cursor_col: new.1,
                    });
                }
            }
        } else {
            self.editor_selection = None;
        }
    }

    /// If an editor selection exists, delete its text and park the cursor at
    /// its start. Always deactivates the Emacs mark. Returns true when
    /// something was deleted. Used for type/paste-replaces-selection and
    /// Backspace/Delete.
    pub fn delete_selection(&mut self) -> bool {
        self.editor_mark_active = false;
        let sel = match self.editor_selection.take() {
            Some(s) if !s.is_empty() => s,
            _ => return false,
        };
        let ((sr, sc), (er, ec)) = sel.ordered();
        self.editor.delete_range((sr, sc), (er, ec));
        true
    }

    /// Displayed view of the last result set: borrowed as-is normally,
    /// or an owned Excel-style transposition when `transpose` is on (first
    /// column holds the original column names, following columns hold
    /// Row 1..N). `differences_only` additionally hides transposed rows
    /// (original columns) whose values are identical across every loaded
    /// row, so only the fields that distinguish the rows remain. Render,
    /// copy, search and mouse hit-testing all go through this so the
    /// transposed screen, clipboard and highlights agree. Error/empty
    /// results are always borrowed (nothing to transpose).
    /// Refresh `transpose_cache` once per frame so `displayed_results` returns
    /// a zero-copy `Cow::Borrowed` instead of cloning the full grid 2–3×/frame.
    pub fn refresh_transpose_cache(&mut self, transpose: bool, differences_only: bool) {
        if !transpose {
            self.transpose_cache = None;
            return;
        }
        let Some(qr) = self.results.last() else {
            self.transpose_cache = None;
            return;
        };
        if qr.is_error || qr.columns.is_empty() {
            self.transpose_cache = None;
            return;
        }
        let key = (
            self.results.len(),
            qr.total_fetched,
            qr.byte_count,
            qr.rows.len(),
            differences_only,
        );
        if self.transpose_cache.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        let built = transpose_query_row_filtered(qr, differences_only);
        self.transpose_cache = Some((key, built));
    }

    pub fn displayed_results(
        &self,
        transpose: bool,
        differences_only: bool,
    ) -> Option<std::borrow::Cow<'_, QueryRow>> {
        let qr = self.results.last()?;
        if !transpose || qr.is_error || qr.columns.is_empty() {
            return Some(std::borrow::Cow::Borrowed(qr));
        }
        let key = (
            self.results.len(),
            qr.total_fetched,
            qr.byte_count,
            qr.rows.len(),
            differences_only,
        );
        if let Some((k, cached)) = self.transpose_cache.as_ref() {
            if *k == key {
                return Some(std::borrow::Cow::Borrowed(cached));
            }
        }
        Some(std::borrow::Cow::Owned(transpose_query_row_filtered(
            qr,
            differences_only,
        )))
    }

    /// Header + data rows of the current table selection (owned, clamped
    /// to the data). The basis for every copy format: TSV keeps them raw,
    /// Markdown/ASCII go through their (escaping, padding) renderers.
    /// When `transpose` is on the selection coordinates are resolved
    /// against the transposed (Excel-style) view, so copy matches the
    /// screen.
    pub fn selected_table_cells(
        &self,
        transpose: bool,
        differences_only: bool,
    ) -> Option<(Vec<String>, Vec<Vec<String>>)> {
        let sel = self.table_selection?;
        let owned;
        let qr = match (transpose, self.results.last()) {
            (true, Some(qr)) if !qr.is_error && !qr.columns.is_empty() => {
                owned = transpose_query_row_filtered(qr, differences_only);
                &owned
            }
            (_, qr) => qr?,
        };
        if qr.is_error || qr.columns.is_empty() {
            return None;
        }
        let ((r0, c0), (r1, c1)) = sel.clamp(qr.rows.len(), qr.columns.len())?;
        let header = qr.columns[c0..=c1].to_vec();
        let mut rows = Vec::new();
        if let Some(e) = r1 {
            let s = r0.unwrap_or(0);
            for row in &qr.rows[s..=e] {
                // Ragged-safe: missing cells copy as empty.
                rows.push(
                    (c0..=c1)
                        .map(|c| row.get(c).cloned().unwrap_or_default())
                        .collect(),
                );
            }
        }
        Some((header, rows))
    }

    /// Header + TSV text for the current table cell selection (selected
    /// columns, selected rows), or None when there is no non-empty
    /// selection. Selecting the header row copies just the column names;
    /// otherwise the header of the selected columns plus the data rows.
    /// Raw cell values — just columns and content, no box
    /// borders — like the Table branch of Ctrl+Y. Follows the transposed
    /// view when `transpose` is on.
    pub fn selected_table_text(
        &self,
        transpose: bool,
        differences_only: bool,
    ) -> Option<String> {
        let (header, rows) = self.selected_table_cells(transpose, differences_only)?;
        let mut out = header.join("\t");
        for row in &rows {
            out.push('\n');
            out.push_str(&row.join("\t"));
        }
        Some(out)
    }

    /// Text covered by the current editor drag-selection, if any.
    /// Endpoints are clamped and floored to char boundaries, so a stale
    /// selection (lines edited mid-drag can't happen — edits clear it, but
    /// belt and braces) can never panic.
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.editor_selection?;
        if self.editor.lines.is_empty() {
            return None;
        }
        let ((sr, sc), (er, ec)) = sel.ordered();
        if sr == er && sc == ec {
            return None;
        }
        let snap = |line: &str, mut col: usize| -> usize {
            col = col.min(line.len());
            while col > 0 && !line.is_char_boundary(col) {
                col -= 1;
            }
            col
        };
        let last = self.editor.lines.len() - 1;
        let (sr, er) = (sr.min(last), er.min(last));
        let (sr, er) = (sr.min(er), sr.max(er));
        if sr == er {
            let line = &self.editor.lines[sr];
            let (mut a, mut b) = (snap(line, sc), snap(line, ec));
            if a > b {
                std::mem::swap(&mut a, &mut b);
            }
            return Some(line[a..b].to_string());
        }
        let mut parts = Vec::with_capacity(er - sr + 1);
        for r in sr..=er {
            let line = &self.editor.lines[r];
            let a = if r == sr { snap(line, sc) } else { 0 };
            let b = if r == er { snap(line, ec) } else { line.len() };
            parts.push(line[a.min(b)..b.max(a)].to_string());
        }
        Some(parts.join("\n"))
    }

    fn new(id: usize) -> Self {
        let query_history = load_history_capped(1000);
        Self::new_with_history(id, query_history)
    }

    fn new_with_history(id: usize, query_history: Vec<String>) -> Self {
        let history_cursor = query_history.len().saturating_sub(1);
        Self {
            id,
            name: format!("Session {}", id),
            env_color: None,
            is_connected: false,
            connecting: false,
            connect_error: None,
            query_history,
            history_cursor,
            history_scroll: 0,
            help_scroll: 0,
            results: Vec::new(),
            scroll_offset: 0,
            col_scroll_offset: 0,
            table_selection: None,
            editor: SqlEditor::new(),
            file_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            dired: None,
            editor_selection: None,
            editor_mark_active: false,
            mode: SessionMode::Query,
            pending_query: false,
            paging: false,
            conn_dialog: ConnectionDialog::default(),
            conn_dialog_backup: None,
            connected_params: None,
            last_sql: None,
            page_size: 100,
            status_message: None,
            status_message_since: None,
            status_message_ttl: std::time::Duration::from_secs(5),
            job_seq: 0,
            conn_seq: 0,
            exec_lock: Arc::new(Mutex::new(())),
            session_view_cursor: 0,
            session_view_col_scroll: 0,
            session_view_max_col_scroll: 0,
            session_view_active_only: false,
            session_view_sort_col: None,
            session_view_sort_desc: false,
            plan_sql_text: None,
            plan_sql_error: None,
            plan_for: None,
            plan_result: None,
            plan_scroll: 0,
            plan_hscroll: 0,
            sql_scroll: 0,
            session_view_error: None,
            session_list_cache: Vec::new(),
            session_list_since: None,
            session_list_loading: false,
            session_list_req: 0,
            sql_loading: false,
            sql_req: 0,
            sql_debounce_until: None,
            explorer_debounce_until: None,
            explorer_latest_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            transpose_cache: None,
            plan_loading: false,
            plan_req: 0,
            explorer_schemas: Vec::new(),
            explorer_loaded: false,
            explorer_struct_pending: 0,
            explorer_cursor: 0,
            explorer_scroll: 0,
            explorer_detail_scroll: 0,
            explorer_detail_col_scroll: 0,
            explorer_filter: String::new(),
            explorer_filtering: false,
            explorer_error: None,
            metadata: MetadataStore::default(),
            completion: None,
            ddl_target: None,
            ddl_object: None,
            ddl_loading: false,
            ddl_error: None,
            ddl_scroll: 0,
            ddl_hscroll: 0,
            ddl_return_mode: SessionMode::Query,
            ddl_req_seq: 0,
            perf_cursor: 0,
            perf_scroll: 0,
            perf_col_scroll: 0,
            perf_sql_scroll: 0,
            perf_show_sql: false,
            perf_auto_refresh: false,
            perf_last_refresh: None,
            perf_snapshot: None,
            perf_snapshot_error: None,
            perf_history: PerfHistory::default(),
            perf_results: HashMap::new(),
            perf_fallback_cache: HashSet::new(),
            perf_loading: false,
            perf_latest_seq: Arc::new(AtomicU64::new(0)),
            csv_export: None,
            export_req_seq: 0,
        }
    }
}

/// Excel-style transpose of a loaded result page: the first column holds
/// the original column names, each following column holds one original
/// row (`Row 1`..`Row N`). Only loaded rows are transposed (further pages
/// stay on the server until fetched); ragged cells become empty strings.
/// Pure and unit-tested — the viewer, clipboard, search and mouse mapping
/// share it via `Session::displayed_results`.
pub fn transpose_query_row(qr: &QueryRow) -> QueryRow {
    transpose_query_row_filtered(qr, false)
}

/// Transpose with the optional "differences only" filter. When
/// `differences_only` is set, transposed rows (i.e. original result
/// columns) whose value is the same in every loaded source row are
/// dropped, keeping the header row (`Column | Row 1 | …`) intact. With
/// fewer than two source rows nothing can differ, so every column is kept.
pub fn transpose_query_row_filtered(qr: &QueryRow, differences_only: bool) -> QueryRow {
    let n_rows = qr.rows.len();
    let mut columns = Vec::with_capacity(n_rows + 1);
    columns.push("Column".to_string());
    for i in 0..n_rows {
        columns.push(format!("Row {}", i + 1));
    }
    let filter = differences_only && n_rows > 1;
    let mut rows = Vec::with_capacity(qr.columns.len());
    let mut byte_count = 0usize;
    for (ci, name) in qr.columns.iter().enumerate() {
        if filter && !column_differs_across_rows(qr, ci) {
            continue;
        }
        byte_count += name.len();
        let mut out = Vec::with_capacity(n_rows + 1);
        out.push(name.clone());
        for row in &qr.rows {
            let cell = row.get(ci).cloned().unwrap_or_default();
            byte_count += cell.len();
            out.push(cell);
        }
        rows.push(out);
    }
    QueryRow {
        columns,
        rows,
        truncated: qr.truncated,
        elapsed_ms: qr.elapsed_ms,
        is_error: false,
        error_msg: None,
        rows_affected: None,
        // Keep the raw paging fields: Ctrl+F still pages the source rows
        // (which become displayed *columns* when transposed).
        page_offset: qr.page_offset,
        page_size: qr.page_size,
        byte_count,
        // Source row count, not transposed row count (transposed rows are
        // original columns). Viewers use this for "N rows loaded".
        total_fetched: qr.total_fetched,
        raw_meta: Default::default(),
    }
}

/// True when column `ci` has at least two distinct values across the
/// loaded source rows. Ragged/missing cells count as empty strings, the
/// same way `transpose_query_row_filtered` displays them.
fn column_differs_across_rows(qr: &QueryRow, ci: usize) -> bool {
    let mut first: Option<&str> = None;
    for row in &qr.rows {
        let value = row.get(ci).map(String::as_str).unwrap_or("");
        match first {
            None => first = Some(value),
            Some(v) if v != value => return true,
            _ => {}
        }
    }
    false
}

/// Background F2 session-list refresh result.
#[derive(Debug)]
pub struct F2ListMsg {
    pub sid: usize,
    pub req: u64,
    pub result: Result<Vec<DbSessionInfo>, String>,
}

/// Background F2 current-SQL load result.
#[derive(Debug)]
pub struct F2SqlMsg {
    pub sid: usize,
    pub req: u64,
    pub label: String,
    pub result: Result<String, String>,
}

/// Background F2 EXPLAIN result.
#[derive(Debug)]
pub struct F2PlanMsg {
    pub sid: usize,
    pub req: u64,
    pub result: QueryRow,
}

/// Background F12 explorer structure result (schemas / groups / objects /
/// columns). Applied by name so concurrent expansions can't clobber each other.
#[derive(Debug)]
pub enum CatMsg {
    Schemas {
        sid: usize,
        result: Result<Vec<String>, String>,
    },
    Groups {
        sid: usize,
        schema: String,
        result: Result<Vec<(String, u64)>, String>,
    },
    Objects {
        sid: usize,
        schema: String,
        group: String,
        result: Result<Vec<(String, String)>, String>,
    },
    Columns {
        sid: usize,
        schema: String,
        name: String,
        kind: String,
        result: Result<Vec<ColumnInfo>, String>,
    },
}

/// Background F4 Object Describe / DDL result.
#[derive(Debug)]
pub struct DdlMsg {
    pub sid: usize,
    pub req: u64,
    pub result: Result<DescribedObject, String>,
}

/// Background F6 Performance snapshot + DBA query result.
#[derive(Debug)]
pub struct PerfMsg {
    pub sid: usize,
    pub req: u64,
    pub query_idx: usize,
    pub snapshot: Option<Result<PerfSnapshot, String>>,
    pub query_result: Option<QueryRow>,
    /// True when the worker ran the fallback SQL directly (primary known bad).
    pub used_fallback: bool,
    /// True when the primary SQL failed with a privilege/object error.
    pub priv_failed: bool,
}

/// `(session_id, job_seq, result_row, is_final_for_job)`
type ResultMsg = (usize, u64, QueryRow, bool);
/// `(session_id, conn_seq, conn_or_error, display_name, sanitized_params)`
type ConnResultMsg = (
    usize,
    u64,
    Result<Arc<dyn DbConnection>, String>,
    String,
    ConnectionParams,
);

pub struct SessionManager {
    pub sessions: Vec<Session>,
    pub active_idx: usize,
    next_id: AtomicUsize,
    result_rx: Receiver<ResultMsg>,
    result_tx: Sender<ResultMsg>,
    conn_result_rx: Receiver<ConnResultMsg>,
    conn_result_tx: Sender<ConnResultMsg>,
    explorer_rx: Receiver<ExplorerMsg>,
    explorer_tx: Sender<ExplorerMsg>,
    meta_rx: Receiver<MetaMsg>,
    meta_tx: Sender<MetaMsg>,
    ddl_rx: Receiver<DdlMsg>,
    ddl_tx: Sender<DdlMsg>,
    perf_rx: Receiver<PerfMsg>,
    perf_tx: Sender<PerfMsg>,
    f2list_rx: Receiver<F2ListMsg>,
    f2list_tx: Sender<F2ListMsg>,
    f2sql_rx: Receiver<F2SqlMsg>,
    f2sql_tx: Sender<F2SqlMsg>,
    f2plan_rx: Receiver<F2PlanMsg>,
    f2plan_tx: Sender<F2PlanMsg>,
    cat_rx: Receiver<CatMsg>,
    cat_tx: Sender<CatMsg>,
    export_rx: Receiver<ExportMsg>,
    export_tx: Sender<ExportMsg>,
    /// Active `.frog.*.tmp` staging files keyed by `(sid, req_seq)` so clean
    /// shutdown can remove any in-flight temp files before process exit.
    active_export_tmps: Arc<Mutex<HashMap<(usize, u64), PathBuf>>>,
    conn_map: Arc<Mutex<HashMap<usize, Arc<dyn DbConnection>>>>,
    /// Maximum number of query-history entries kept per session.
    pub max_history: usize,
    /// Maximum number of result pages kept per session before trimming.
    pub max_results_per_session: usize,
    /// Whether new connections should run with autocommit enabled.
    pub autocommit: bool,
    /// Global soft cap on total rows fetched per query (from config/max_rows).
    pub max_rows: usize,
    /// Display string for NULL cells (from UiConfig.null_display).
    pub null_display: String,
    /// F2 session browser auto-refresh interval, seconds (default 180, 0 = manual only).
    pub session_refresh_secs: u64,
    /// Set whenever a background poll/tick updates visible session state.
    ui_dirty: bool,
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Map an explorer load failure to a displayable message. Missing dictionary
/// privileges (the usual cause) get a GRANT hint, like the F2 browser does.
fn explorer_error_hint(msg: &str) -> String {
    if msg.contains("ORA-00942") || msg.contains("ORA-01031") {
        format!(
            "{}\nHint: the explorer needs dictionary access. Ask your DBA for e.g.:\n  \
             GRANT SELECT_CATALOG_ROLE TO <your_user>;",
            msg
        )
    } else {
        msg.to_string()
    }
}

/// Display text of one flattened explorer row (used for filtering).
fn explorer_row_label(sess: &Session, row: &ExplorerRow) -> String {
    match row {
        ExplorerRow::Schema { idx } => sess
            .explorer_schemas
            .get(*idx)
            .map(|s| s.name.clone())
            .unwrap_or_default(),
        ExplorerRow::Group { sidx, gidx } => sess
            .explorer_schemas
            .get(*sidx)
            .and_then(|s| s.groups.as_ref())
            .and_then(|g| g.get(*gidx))
            .map(|g| g.label().to_string())
            .unwrap_or_default(),
        ExplorerRow::Table { sidx, gidx, tidx } => sess
            .explorer_schemas
            .get(*sidx)
            .and_then(|s| s.groups.as_ref())
            .and_then(|g| g.get(*gidx))
            .and_then(|g| g.objects.as_ref())
            .and_then(|o| o.get(*tidx))
            .map(|t| format!("{} {}", t.name, t.kind))
            .unwrap_or_default(),
        ExplorerRow::Column {
            sidx,
            gidx,
            tidx,
            cidx,
        } => sess
            .explorer_schemas
            .get(*sidx)
            .and_then(|s| s.groups.as_ref())
            .and_then(|g| g.get(*gidx))
            .and_then(|g| g.objects.as_ref())
            .and_then(|o| o.get(*tidx))
            .and_then(|t| t.columns.as_ref())
            .and_then(|c| c.get(*cidx))
            .map(|c| format!("{} {}", c.name, c.data_type))
            .unwrap_or_default(),
    }
}

impl SessionManager {
    pub fn new() -> Self {        let (tx, rx) = mpsc::channel();
        let (ctx, crx) = mpsc::channel();
        let (etx, erx) = mpsc::channel();
        let (mtx, mrx) = mpsc::channel();
        let (dtx, drx) = mpsc::channel();
        let (ptx, prx) = mpsc::channel();
        let (f2ltx, f2lrx) = mpsc::channel();
        let (f2stx, f2srx) = mpsc::channel();
        let (f2ptx, f2prx) = mpsc::channel();
        let (cattx, catrx) = mpsc::channel();
        let (exptx, exprx) = mpsc::channel();
        let sessions = vec![Session::new(1)];
        Self {
            sessions,
            active_idx: 0,
            next_id: AtomicUsize::new(2),
            result_rx: rx,
            result_tx: tx,
            conn_result_rx: crx,
            conn_result_tx: ctx,
            explorer_rx: erx,
            explorer_tx: etx,
            meta_rx: mrx,
            meta_tx: mtx,
            ddl_rx: drx,
            ddl_tx: dtx,
            perf_rx: prx,
            perf_tx: ptx,
            f2list_rx: f2lrx,
            f2list_tx: f2ltx,
            f2sql_rx: f2srx,
            f2sql_tx: f2stx,
            f2plan_rx: f2prx,
            f2plan_tx: f2ptx,
            cat_rx: catrx,
            cat_tx: cattx,
            export_rx: exprx,
            export_tx: exptx,
            active_export_tmps: Arc::new(Mutex::new(HashMap::new())),
            conn_map: Arc::new(Mutex::new(HashMap::new())),
            max_history: 1000,
            max_results_per_session: 200,
            autocommit: true,
            // Wire diet default: 1000 rows total per query (was 10000).
            // The CLI `--max-rows` / FROG_MAX_ROWS flag still raises it.
            max_rows: 1000,
            null_display: "(NULL)".into(),
            session_refresh_secs: 180,
            ui_dirty: true,
        }
    }

    fn clamp_active_idx(&mut self) {
        if self.sessions.is_empty() {
            // Invariant: at least one session always exists. Recreate it
            // defensively instead of panicking on future drains/clears.
            self.sessions.push(Session::new(0));
        }
        if self.active_idx >= self.sessions.len() {
            self.active_idx = self.sessions.len() - 1;
        }
    }

    pub fn active_session(&self) -> &Session {
        // Defensive clamp: 20+ call sites index directly; a stale idx from
        // a future drain/clear must degrade, not panic.
        let idx = self.active_idx.min(self.sessions.len().saturating_sub(1));
        &self.sessions[idx]
    }

    pub fn active_session_mut(&mut self) -> &mut Session {
        self.clamp_active_idx();
        &mut self.sessions[self.active_idx]
    }

    /// Expire any status messages whose TTL has elapsed (called each frame).
    /// Consume and clear the background-state dirty flag.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.ui_dirty)
    }

    /// Whether any session has an in-flight background job, pending debounce,
    /// or active status message that warrants a 50ms poll cadence instead of
    /// a relaxed idle poll.
    pub fn has_pending_work(&self) -> bool {
        self.sessions.iter().any(|s| {
            s.pending_query
                || s.paging
                || s.connecting
                || s.session_list_loading
                || s.sql_loading
                || s.plan_loading
                || s.ddl_loading
                || s.perf_loading
                || s.explorer_struct_pending > 0
                || s.sql_debounce_until.is_some()
                || s.explorer_debounce_until.is_some()
                || s.status_message_since.is_some()
                || s.csv_export.as_ref().is_some_and(|e| e.is_busy())
        })
    }

    pub fn tick_statuses(&mut self) {
        for sess in &mut self.sessions {
            if sess.tick_status() {
                self.ui_dirty = true;
            }
        }
    }

    /// Bump the session's job sequence and hand back the new token, so a result
    /// produced by this generation can be distinguished from older ones.
    fn next_job_seq(&mut self, idx: usize) -> u64 {
        self.sessions[idx].job_seq += 1;
        self.sessions[idx].job_seq
    }

    /// Synthesize and enqueue an error result for a session (used by
    /// pre-execution failures like a bad `@file` or expansion error).
    fn emit_error(&mut self, idx: usize, msg: String) {
        let seq = self.next_job_seq(idx);
        let id = self.sessions[idx].id;
        self.sessions[idx].pending_query = false;
        self.sessions[idx].set_status(msg.clone());
        let result_tx = self.result_tx.clone();
        let page_size = self.sessions[idx].page_size;
        let err_row = QueryRow::error(msg, 0, 0, page_size);
        let _ = result_tx.send((id, seq, err_row, true));
    }

    /// Open a backend connection in a background thread and report back
    /// through the conn_result channel. Ownership stays in the channel until
    /// `poll_conn_result` validates that the session still exists and that
    /// `conn_seq` has not been superseded, preventing leaked or raced handles.
    fn spawn_connect(
        conn_result_tx: Sender<ConnResultMsg>,
        id: usize,
        conn_seq: u64,
        params: ConnectionParams,
        autocommit: bool,
        null_display: String,
    ) {
        thread::spawn(move || {
            let name_str = params.display_name();
            let result: Result<Arc<dyn DbConnection>, anyhow::Error> = match params.db_type {
                DbType::Oracle => OracleConnection::connect_with_autocommit(
                    &params.oracle_connect_string(),
                    &params.user,
                    params.password.as_deref().unwrap_or(""),
                    autocommit,
                    &null_display,
                )
                .map(|c| c as Arc<dyn DbConnection>),
                DbType::Postgres => PgConnection::connect_with_options(
                    &params.host,
                    params.port,
                    &params.database,
                    &params.user,
                    params.password.as_deref().unwrap_or(""),
                    autocommit,
                    &null_display,
                    params.sslmode.as_deref(),
                )
                .map(|c| c as Arc<dyn DbConnection>),
            };
            let outcome = result.map_err(|e| {
                if params.db_type == DbType::Oracle {
                    OracleConnection::friendly_connect_error(&e)
                } else {
                    e.to_string()
                }
            });
            let mut sanitized = params;
            sanitized.password = None;
            if let Err(send_err) =
                conn_result_tx.send((id, conn_seq, outcome, name_str, sanitized))
            {
                //SessionManager dropped before connect finished: close cleanly.
                if let (_, _, Ok(conn), _, _) = send_err.0 {
                    let _ = conn.close();
                }
            }
        });
    }

    pub fn add_session(&mut self) -> usize {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut session = Session::new_with_history(
            id,
            self.sessions[self.active_idx].query_history.clone(),
        );
        session.conn_dialog = self.sessions[self.active_idx].conn_dialog.clone();
        session.env_color = self.sessions[self.active_idx].env_color;
        session.file_dir = self.sessions[self.active_idx].file_dir.clone();

        // If active session is connected, auto-connect the new session with same params
        let active = &self.sessions[self.active_idx];
        let should_connect = active.is_connected && !active.connecting;
        let params = active.conn_dialog.to_params();

        self.sessions.push(session);
        self.active_idx = self.sessions.len() - 1;
        let new_idx = self.active_idx;

        if should_connect && !params.user.is_empty() {
            let sess = &mut self.sessions[new_idx];
            sess.conn_seq = sess.conn_seq.wrapping_add(1);
            let (id, conn_seq) = (sess.id, sess.conn_seq);
            sess.connecting = true;
            sess.connect_error = None;
            Self::spawn_connect(
                self.conn_result_tx.clone(),
                id,
                conn_seq,
                params,
                self.autocommit,
                self.null_display.clone(),
            );
        }

        new_idx
    }

    pub fn remove_session(&mut self, idx: usize) {
        if self.sessions.len() <= 1 || idx >= self.sessions.len() {
            return;
        }
        let removed_id = self.sessions[idx].id;
        self.sessions.remove(idx);
        if self.active_idx >= self.sessions.len() {
            self.active_idx = self.sessions.len() - 1;
        } else if idx < self.active_idx {
            // A tab before the active one was removed; keep pointing at the
            // same session.
            self.active_idx -= 1;
        }

        // Release the DB connection for the removed session on a background
        // thread after dropping `conn_map`, so a stalled query never blocks
        // the UI thread or other tabs' worker threads.
        let removed_conn = self
            .conn_map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&removed_id);
        if let Some(conn) = removed_conn {
            std::thread::spawn(move || {
                let _ = conn.close();
            });
        }
    }

    /// Largest file the SQL editor will open (2 MB). Bigger files are
    /// rejected with a hint to use an external editor — `SqlEditor` keeps
    /// full undo snapshots per keystroke, so huge files would balloon memory.
    pub const MAX_EDITOR_FILE_BYTES: u64 = 2 * 1024 * 1024;

    /// Expand `~` and resolve a user-typed file path against the current
    /// working directory. Returns an absolute-ish `PathBuf` for storage.
    pub fn expand_editor_path(raw: &str) -> PathBuf {
        let t = raw.trim();
        let expanded = if let Some(rest) = t.strip_prefix("~/").or_else(|| t.strip_prefix("~\\")) {
            match dirs::home_dir() {
                Some(h) => h.join(rest),
                None => PathBuf::from(t),
            }
        } else if t == "~" {
            dirs::home_dir().unwrap_or_else(|| PathBuf::from(t))
        } else {
            PathBuf::from(t)
        };
        if expanded.is_absolute() {
            expanded
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&expanded))
                .unwrap_or(expanded)
        }
    }

    /// Resolve the real save target, following symlinks (including dangling
    /// ones) so dotfile-managed paths keep their link. Falls back to `target`
    /// when nothing can be resolved.
    fn resolve_save_target(target: &PathBuf) -> PathBuf {
        // Fast path: existing file or working symlink.
        if let Ok(canonical) = std::fs::canonicalize(target) {
            return canonical;
        }
        // Dangling symlink or new file: canonicalize the parent and re-attach
        // the file name (resolving the link target when possible).
        if let Ok(link_target) = std::fs::read_link(target) {
            let resolved = if link_target.is_absolute() {
                link_target
            } else if let Some(parent) = target.parent() {
                parent.join(&link_target)
            } else {
                link_target
            };
            if let Ok(canonical) = std::fs::canonicalize(&resolved) {
                return canonical;
            }
            // Dangling link target itself: write through to it via a
            // canonicalized parent so the symlink survives.
            if let (Some(parent), Some(name)) =
                (resolved.parent(), resolved.file_name())
            {
                if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                    return canon_parent.join(name);
                }
            }
            return resolved;
        }
        if let (Some(parent), Some(name)) = (target.parent(), target.file_name()) {
            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                return canon_parent.join(name);
            }
        }
        target.clone()
    }

    /// True when any tab holds unsaved editor work (quit/close guard).
    pub fn any_dirty(&self) -> bool {
        self.sessions.iter().any(|s| s.editor.dirty)
    }

    /// Expand `~` and resolve relative paths against the active session's synced
    /// `file_dir` so open, save, and dired always share the same directory.
    pub fn resolve_editor_path(&self, raw: &str) -> PathBuf {
        let expanded = Self::expand_editor_path(raw);
        if expanded.is_absolute() {
            expanded
        } else {
            self.sessions[self.active_idx].file_dir.join(expanded)
        }
    }

    /// Open `raw` into the active tab's editor: size cap, binary (NUL)
    /// rejection, strict UTF-8 decode, CRLF normalization. Marks the buffer
    /// clean with the resolved path on success.
    pub fn editor_open_file(&mut self, raw: &str) -> Result<String, String> {
        let path = self.resolve_editor_path(raw);
        let meta = std::fs::metadata(&path)
            .map_err(|e| format!("Cannot open '{}': {}", path.display(), e))?;
        if !meta.is_file() {
            return Err(format!("Cannot open '{}': not a file", path.display()));
        }
        if meta.len() > Self::MAX_EDITOR_FILE_BYTES {
            return Err(format!(
                "Cannot open '{}': {} bytes exceeds {} MB limit (use an external editor)",
                path.display(),
                meta.len(),
                Self::MAX_EDITOR_FILE_BYTES / (1024 * 1024)
            ));
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("Cannot open '{}': {}", path.display(), e))?;
        // Re-check after read: the file may have grown between metadata and read.
        if bytes.len() as u64 > Self::MAX_EDITOR_FILE_BYTES {
            return Err(format!(
                "Cannot open '{}': {} bytes exceeds {} MB limit (use an external editor)",
                path.display(),
                bytes.len(),
                Self::MAX_EDITOR_FILE_BYTES / (1024 * 1024)
            ));
        }
        if bytes.contains(&0) {
            return Err(format!(
                "Cannot open '{}': binary file (NUL byte found)",
                path.display()
            ));
        }
        // Strict UTF-8: lossy conversion would corrupt the file on save
        // (replacement chars written back over the original bytes).
        let text = String::from_utf8(bytes.clone()).map_err(|_| {
            format!(
                "Cannot open '{}': not valid UTF-8 (use an external editor)",
                path.display()
            )
        })?;
        let line_count = text.lines().count().max(1);
        let sess = &mut self.sessions[self.active_idx];
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            sess.file_dir = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        }
        sess.editor.load_file_text(path.clone(), &text);
        sess.clear_selection();
        sess.completion = None;
        Ok(format!(
            "Opened '{}' ({} lines, {} bytes)",
            path.display(),
            line_count,
            bytes.len()
        ))
    }

    /// Save the active editor: with `Some(raw)` this is save-as (adopts the
    /// new path); with `None` it reuses the buffer's path or errors when the
    /// buffer never had one (`:w <path>` needed). Creates missing parent
    /// directories and writes atomically (temp + rename) where possible.
    pub fn editor_save_file(&mut self, raw: Option<&str>) -> Result<String, String> {
        let target: PathBuf = match raw {
            Some(r) if !r.trim().is_empty() => self.resolve_editor_path(r),
            _ => self.sessions[self.active_idx]
                .editor
                .file_path
                .clone()
                .ok_or_else(|| "No file — use :w <path> or Ctrl+X Ctrl+W to pick one".to_string())?,
        };
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Cannot save '{}': {}", target.display(), e))?;
        }
        let text = self.sessions[self.active_idx].editor.text();
        // Atomic write: unique temp file in the same directory + O_EXCL +
        // fsync + rename, so a crash never leaves a half-written SQL file
        // behind and no symlink is clobbered. Write through symlinks (resolve
        // the link, including dangling ones, so dotfile-managed paths keep
        // their link) and carry the original mode over at creation time (a
        // 0600 SQL file must never be briefly 0644).
        // Falls back to a direct write when the temp path can't be created.
        let real_target = Self::resolve_save_target(&target);
        if let Some(parent) = real_target.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Cannot save '{}': {}", target.display(), e))?;
        }
        static SAVE_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = {
            let seq = SAVE_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            real_target.with_extension(format!(
                "frog-tmp-{}-{}-{}",
                std::process::id(),
                nanos,
                seq
            ))
        };
        let write_result = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.create_new(true).write(true);
            #[cfg(unix)]
            let existing_perms = std::fs::metadata(&real_target).ok().map(|m| m.permissions());
            #[cfg(unix)]
            if let Some(ref perms) = existing_perms {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                opts.mode(perms.mode() & 0o777);
            }
            let mut f = opts.open(&tmp)?;
            #[cfg(unix)]
            if let Some(perms) = existing_perms {
                let _ = f.set_permissions(perms);
            }
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &real_target)
        })();
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp);
            std::fs::write(&real_target, text.as_bytes()).map_err(|e2| {
                format!(
                    "Cannot save '{}': {} (atomic attempt: {})",
                    target.display(),
                    e2,
                    e
                )
            })?;
        }
        let bytes = text.len();
        let line_count = text.lines().count().max(1);
        let sess = &mut self.sessions[self.active_idx];
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            sess.file_dir = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        }
        sess.editor.mark_saved(Some(target.clone()));
        Ok(format!(
            "Saved '{}' ({} lines, {} bytes)",
            target.display(),
            line_count,
            bytes
        ))
    }

    /// Fresh scratch buffer for the active tab: clears the editor, drops any
    /// file association and marks it clean. Callers should guard `dirty`
    /// first (two-step `Ctrl+W` / quit prompt covers this).
    pub fn editor_new_file(&mut self) {
        let sess = &mut self.sessions[self.active_idx];
        sess.editor.new_file();
        sess.clear_selection();
        sess.completion = None;
    }

    pub fn switch_next(&mut self) {
        if self.sessions.len() > 1 {
            self.close_completion();
            self.active_idx = (self.active_idx + 1) % self.sessions.len();
        }
    }

    pub fn switch_prev(&mut self) {
        if self.sessions.len() > 1 {
            self.close_completion();
            self.active_idx = if self.active_idx == 0 {
                self.sessions.len() - 1
            } else {
                self.active_idx - 1
            };
        }
    }

    pub fn switch_to(&mut self, idx: usize) {
        if idx < self.sessions.len() {
            self.close_completion();
            self.active_idx = idx;
        }
    }

    pub fn connect_active(&mut self, params: &ConnectionParams) {
        let sess = &mut self.sessions[self.active_idx];
        sess.conn_seq = sess.conn_seq.wrapping_add(1);
        let (id, conn_seq) = (sess.id, sess.conn_seq);
        sess.connecting = true;
        sess.connect_error = None;
        Self::spawn_connect(
            self.conn_result_tx.clone(),
            id,
            conn_seq,
            params.clone(),
            self.autocommit,
            self.null_display.clone(),
        );
    }

    /// Backend of session `idx`'s live connection if connected, else the
    /// backend selected in its connection dialog.
    pub fn session_db_type(&self, idx: usize) -> DbType {
        let Some(sess) = self.sessions.get(idx) else {
            return DbType::Oracle;
        };
        let map = self.conn_map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(conn) = map.get(&sess.id) {
            return conn.db_type();
        }
        if let Some(ref p) = sess.connected_params {
            if sess.is_connected {
                return p.db_type;
            }
        }
        sess.conn_dialog.db_type
    }

    /// Backend of the active session's connection if connected, else the
    /// backend selected in its connection dialog.
    pub fn active_db_type(&self) -> DbType {
        self.session_db_type(self.active_idx)
    }

    pub fn execute_query(&mut self, sql: &str) {
        // Delegate `@file.sql` directives directly to `execute_script` so
        // `expand_statements` preserves the script's parent directory as the
        // base for nested `@@relative.sql` includes.
        let script_label = parse_file_directive(sql)
            .map(|raw| raw.trim_start_matches("@@").trim().to_string());
        self.execute_script_internal(vec![sql.to_string()], script_label.as_deref());
    }

    pub fn execute_script(&mut self, statements: Vec<String>) {
        self.execute_script_internal(statements, None);
    }

    fn execute_script_internal(&mut self, statements: Vec<String>, script_label: Option<&str>) {
        // Expand any `@file` / nested `@@file` directives before running.
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let statements = match expand_statements(statements, &cwd) {
            Ok(stmts) => stmts,
            Err(err) => {
                self.emit_error(self.active_idx, err);
                return;
            }
        };
        if let Some(label) = script_label {
            self.sessions[self.active_idx].set_status(format!(
                "Running script '{}' ({} statements)",
                label,
                statements.len()
            ));
        }
        if statements.is_empty() {
            return;
        }
        let idx = self.active_idx;
        // Schema-changing statements invalidate the completion cache. Bump the
        // generation now so in-flight metadata results cannot repopulate it.
        if statements.iter().any(|s| metadata::is_ddl(s)) {
            let sess = &mut self.sessions[idx];
            sess.metadata.invalidate();
            sess.completion = None;
        }
        let seq = self.next_job_seq(idx);
        let id = self.sessions[idx].id;
        let conn_map = self.conn_map.clone();
        let result_tx = self.result_tx.clone();
        // First page doubles as the initial display: no COUNT(*) or
        // re-execution to size the result — the +1 look-ahead row in the
        // driver sets `truncated`, and Ctrl+F / auto-paging fetches the rest.
        // The page itself is clamped so one round trip stays small on the wire.
        let page_size = crate::db::connection::clamp_page_size(self.sessions[idx].page_size);
        let initial_limit = if self.max_rows > 0 {
            page_size.min(self.max_rows)
        } else {
            page_size
        };
        let exec_lock = self.sessions[idx].exec_lock.clone();

        self.sessions[idx].pending_query = true;
        self.sessions[idx].paging = false;

        // Persist every executed statement to disk history + session history
        // Also track last paginatable SELECT/WITH for pagination
        {
            let active_db_type = self.active_db_type();
            let max_history = self.max_history;
            let sess = &mut self.sessions[self.active_idx];
            for sql in &statements {
                let trimmed = sql.trim().to_string();
                if !trimmed.is_empty() {
                    append_history(&trimmed);
                    sess.query_history.push(trimmed.clone());
                    if crate::db::connection::is_paginatable_query_for(active_db_type, &trimmed) {
                        sess.last_sql = Some(trimmed);
                    } else {
                        // Any non-paginatable statement (DML/DDL/COMMIT, SHOW,
                        // EXPLAIN, DESCRIBE, DML ... RETURNING, SELECT ... FOR
                        // UPDATE) invalidates the previous SELECT so neither
                        // Ctrl+F paging nor Results CSV export can silently
                        // run a stale earlier query.
                        sess.last_sql = None;
                    }
                }
            }
            // Enforce the in-memory history cap (drop oldest entries).
            if sess.query_history.len() > max_history {
                let excess = sess.query_history.len() - max_history;
                sess.query_history.drain(0..excess);
            }
            // Park the cursor on the most recent entry (guard empty when
            // max_history=0 so consumers never index [0] of []).
            sess.history_cursor = sess.query_history.len().saturating_sub(1);
            if sess.query_history.is_empty() {
                sess.history_cursor = 0;
            }
        }

        thread::spawn(move || {
            // Serialize on this session's connection so only one statement runs
            // at a time on it (avoids concurrent driver calls from duplicate spawns).
            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let conn_opt = conn_map
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id)
                .cloned();
            if let Some(conn) = conn_opt {
                for (n, sql) in statements.iter().enumerate() {
                    let result =
                        if crate::db::connection::is_paginatable_query_for(conn.db_type(), sql) {
                            conn.execute_query_paged(sql, 0, initial_limit)
                        } else {
                            conn.execute_query(sql, initial_limit)
                        };
                    let was_cancelled = result.is_error
                        && result
                            .error_msg
                            .as_deref()
                            .map(Self::is_cancelled_msg)
                            .unwrap_or(false);

                    // Log each error clearly, prefixing with the statement index.
                    let is_error = result.is_error;
                    let result = if is_error && !was_cancelled {
                        let src = sql.replace('\n', " ").trim().to_string();
                        let msg = result
                            .error_msg
                            .as_deref()
                            .map(String::from)
                            .unwrap_or_else(|| "Unknown error".into());
                        QueryRow {
                            error_msg: Some(format!(
                                "Statement {} of {} failed\n  SQL: {}\n  {}",
                                n + 1,
                                statements.len(),
                                src,
                                msg
                            )),
                            ..result
                        }
                    } else {
                        result
                    };

                    // Abort the script on cancellation or the first real error.
                    let abort = is_error || was_cancelled;
                    let done = abort || n + 1 == statements.len();
                    let _ = result_tx.send((id, seq, result, done));
                    if abort {
                        break;
                    }
                }
            } else {
                let err = QueryRow::error(
                    "Not connected. Use Ctrl+O to connect.".into(),
                    0,
                    0,
                    page_size,
                );
                let _ = result_tx.send((id, seq, err, true));
            }
        });
    }

    /// Fetch the next page of results for the last SELECT query.
    /// New rows are appended to the last QueryRow in session.results.
    /// The stored first page is reused (no re-execution from offset 0) and no
    /// COUNT(*) is issued: `truncated` on the last page says whether more
    /// rows may exist.
    pub fn fetch_next_page(&mut self) {
        let idx = self.active_idx;
        // Never overlap a page fetch with another page or a running query.
        if self.sessions[idx].pending_query || self.sessions[idx].paging {
            return;
        }
        // Extract the data we need while the immutable borrow is alive, then
        // release it before taking mutable deps (job_seq, status_message).
        let (sql, current_offset, page_size, id) = {
            let sess = &self.sessions[idx];
            let sql = match &sess.last_sql {
                Some(s) => s.clone(),
                None => return,
            };
            let (current_offset, page_size) = match sess.results.last() {
                Some(r) if r.truncated && !r.is_error => {
                    (r.page_offset + r.rows.len(), r.page_size)
                }
                _ => {
                    self.sessions[idx].set_status("No more rows to fetch");
                    return;
                }
            };
            (sql, current_offset, page_size, sess.id)
        };

        // Honor the max_rows soft cap: never fetch past the total limit across pages.
        if self.max_rows > 0 && current_offset >= self.max_rows {
            self.sessions[idx].set_status(format!("Reached max_rows limit ({})", self.max_rows));
            self.sessions[idx].pending_query = false;
            return;
        }
        let allowed = {
            let page = crate::db::connection::clamp_page_size(page_size);
            if self.max_rows > 0 {
                // current_offset < max_rows is guaranteed by the check above.
                (self.max_rows - current_offset).min(page)
            } else {
                page
            }
        };

        let seq = self.next_job_seq(idx);
        let conn_map = self.conn_map.clone();
        let result_tx = self.result_tx.clone();
        let exec_lock = self.sessions[idx].exec_lock.clone();

        self.sessions[idx].paging = true;

        thread::spawn(move || {
            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let conn_opt = conn_map
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id)
                .cloned();
            match conn_opt {
                Some(conn) => {
                    let result = conn.execute_query_paged(&sql, current_offset, allowed);
                    let _ = result_tx.send((id, seq, result, true));
                }
                None => {
                    let err = QueryRow::error(
                        "Not connected. Use Ctrl+O to connect.".into(),
                        0,
                        current_offset,
                        allowed,
                    );
                    let _ = result_tx.send((id, seq, err, true));
                }
            }
        });
    }

    /// Auto-paging hook: when the user scrolls to the end of the loaded rows,
    /// fetch the next page in the background. Keeps the current rows visible
    /// (unlike a fresh query, which shows the execution placeholder).
    pub fn maybe_fetch_next_page(&mut self) {
        let idx = self.active_idx;
        let sess = &self.sessions[idx];
        if sess.pending_query || sess.paging {
            return;
        }
        let Some(last) = sess.results.last() else {
            return;
        };
        if last.is_error || !last.truncated {
            return;
        }
        // Prefetch a few rows before the very end for a smooth scroll.
        let trigger = last.rows.len().saturating_sub(10);
        if sess.scroll_offset < trigger {
            return;
        }
        self.fetch_next_page();
    }

    // ---------------- CSV export (streaming, bounded RAM) ----------------

    /// Target for pressing `e` in the F12 DB explorer: row-bearing objects
    /// (tables, views, mviews, foreign tables), or a column's parent table.
    pub fn explorer_export_target(&self) -> Option<ExportSource> {
        let (sidx, gidx, tidx) = self.cursor_object_idx()?;
        let sess = &self.sessions[self.active_idx];
        let schema = sess.explorer_schemas.get(sidx)?.name.clone();
        let obj = self.object_ref(sidx, gidx, tidx)?;
        if matches!(
            obj.kind.as_str(),
            "TABLE" | "VIEW" | "MVIEW" | "FOREIGN TABLE"
        ) {
            Some(ExportSource::Table {
                schema,
                name: obj.name.clone(),
                kind: obj.kind.clone(),
            })
        } else {
            None
        }
    }

    /// Target for pressing `e` in the main Results pane. Prefers streaming
    /// the full query from the database when connected and paginatable; falls
    /// back to exporting the loaded in-memory result set (with SQL NULLs and
    /// bounded untruncated cell values restored).
    pub fn results_export_target(&self) -> Option<ExportSource> {
        let sess = &self.sessions[self.active_idx];
        let last = sess.results.last()?;
        if last.is_error || last.columns.is_empty() {
            return None;
        }
        let db_type = self.active_db_type();
        if sess.is_connected {
            if let Some(ref sql) = sess.last_sql {
                if crate::db::connection::is_paginatable_query_for(db_type, sql) {
                    let label = crate::db::export::infer_table_name_from_sql(sql)
                        .unwrap_or_else(|| "query_result".into());
                    return Some(ExportSource::Query {
                        sql: sql.clone(),
                        label,
                    });
                }
            }
        }
        let label = sess
            .last_sql
            .as_deref()
            .and_then(crate::db::export::infer_table_name_from_sql)
            .unwrap_or_else(|| "query_result".into());
        let (rows, cell_warning) = last.raw_meta.reconstruct_csv_rows(&last.rows);
        let partial_warning = if last.truncated {
            if !sess.is_connected {
                Some(format!(
                    "Partial export: only {} loaded rows — reconnect for full export",
                    rows.len()
                ))
            } else {
                Some(format!(
                    "Partial export: only {} loaded rows (query not re-runnable)",
                    rows.len()
                ))
            }
        } else {
            None
        };
        let warning = match (partial_warning, cell_warning) {
            (Some(p), Some(c)) => Some(format!("{}; {}", p, c)),
            (Some(p), None) => Some(p),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        };
        Some(ExportSource::InMemory {
            label,
            columns: last.columns.clone(),
            rows,
            warning,
        })
    }

    /// Open the centered CSV export popup and begin counting rows + sampling
    /// file size (or jump straight to Configure for in-memory results).
    pub fn start_csv_export_estimate(&mut self, source: ExportSource) {
        let idx = self.active_idx;
        if self.sessions[idx].pending_query || self.sessions[idx].paging {
            self.sessions[idx].set_status("Wait for running query to finish before exporting");
            return;
        }
        self.sessions[idx].export_req_seq = self.sessions[idx].export_req_seq.wrapping_add(1);
        let req_seq = self.sessions[idx].export_req_seq;
        let sid = self.sessions[idx].id;

        if let ExportSource::InMemory {
            ref columns,
            ref rows,
            ..
        } = source
        {
            let estimate = CsvEstimate {
                row_count: rows.len() as u64,
                columns: columns.clone(),
                sample_rows: rows.clone(),
                exact_size: true,
                elapsed_ms: 0,
            };
            let mut st = CsvExportState::new(req_seq, source);
            st.phase = CsvExportPhase::Configure { estimate };
            self.sessions[idx].csv_export = Some(st);
            self.ui_dirty = true;
            return;
        }

        let db_type = self.active_db_type();
        let (Some(select_sql), Some(count_sql)) =
            (source.select_sql(db_type), source.count_sql(db_type))
        else {
            self.sessions[idx].set_status("Nothing to export");
            return;
        };

        let conn_opt = self
            .conn_map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&sid)
            .cloned();
        let Some(conn) = conn_opt else {
            self.sessions[idx].set_status("Not connected. Use Ctrl+O to connect.");
            return;
        };

        let st = CsvExportState::new(req_seq, source);
        let cancel = st.cancel.clone();
        let cancel_gate = st.cancel_gate.clone();
        self.sessions[idx].csv_export = Some(st);
        self.ui_dirty = true;

        let exec_lock = self.sessions[idx].exec_lock.clone();
        let export_tx = self.export_tx.clone();
        thread::spawn(move || {
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let Some(_db_guard) = ExportCancelGate::enter_db(&cancel_gate, &cancel) else {
                return;
            };
            let stage_tx = export_tx.clone();
            let result = conn
                .estimate_csv_export(
                    &select_sql,
                    &count_sql,
                    ESTIMATE_SAMPLE_ROWS,
                    &cancel,
                    &mut |stage| {
                        let _ = stage_tx.send(ExportMsg::EstimateProgress {
                            sid,
                            req_seq,
                            stage,
                        });
                    },
                )
                .map_err(|e| e.to_string());
            drop(_db_guard);
            let _ = export_tx.send(ExportMsg::Estimated {
                sid,
                req_seq,
                result,
            });
        });
    }

    /// Validate output path and start streaming rows to disk via a temp sibling file.
    pub fn begin_csv_export_write(&mut self) {
        let idx = self.active_idx;
        let (req_seq, source, delimiter, final_path, estimate, cancel, cancel_gate) = {
            let Some(ref mut st) = self.sessions[idx].csv_export else {
                return;
            };
            let estimate = match &st.phase {
                CsvExportPhase::Configure { estimate } => estimate.clone(),
                _ => return,
            };
            let final_path = match st.resolve_output_path() {
                Ok(p) => p,
                Err(msg) => {
                    st.validation_error = Some(msg);
                    self.ui_dirty = true;
                    return;
                }
            };
            let delimiter = st.active_delimiter();
            st.validation_error = None;
            st.cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            st.cancel_gate = ExportCancelGate::new();
            st.started_at = std::time::Instant::now();
            (
                st.req_seq,
                st.source.clone(),
                delimiter,
                final_path,
                estimate,
                st.cancel.clone(),
                st.cancel_gate.clone(),
            )
        };

        let sid = self.sessions[idx].id;
        let target_path = final_path.display().to_string();

        if let Some(ref mut st) = self.sessions[idx].csv_export {
            st.phase = CsvExportPhase::Exporting {
                estimate,
                delimiter,
                target_path: target_path.clone(),
                rows_written: 0,
                bytes_written: 0,
            };
        }
        self.ui_dirty = true;

        let tmp_path = temp_export_path(&final_path, req_seq);
        let export_tx = self.export_tx.clone();
        let active_tmps = self.active_export_tmps.clone();

        match source {
            ExportSource::InMemory { columns, rows, .. } => {
                thread::spawn(move || {
                    if cancel.load(Ordering::SeqCst) {
                        return;
                    }
                    active_tmps
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((sid, req_seq), tmp_path.clone());
                    let run = (|| -> anyhow::Result<crate::db::export::CsvExportStats> {
                        let file = std::fs::File::create(&tmp_path).map_err(|e| {
                            anyhow::anyhow!("Cannot create '{}': {}", final_path.display(), e)
                        })?;
                        let mut writer = std::io::BufWriter::with_capacity(EXPORT_BUF_BYTES, file);
                        let mut last_send = std::time::Instant::now();
                        let stats = export_in_memory_csv(
                            &columns,
                            &rows,
                            delimiter,
                            &mut writer,
                            &cancel,
                            &mut |rows_written, bytes_written| {
                                if last_send.elapsed().as_millis() >= 100 {
                                    let _ = export_tx.send(ExportMsg::Progress {
                                        sid,
                                        req_seq,
                                        rows_written,
                                        bytes_written,
                                    });
                                    last_send = std::time::Instant::now();
                                }
                            },
                        )?;
                        use std::io::Write;
                        writer.flush()?;
                        drop(writer);
                        if cancel.load(Ordering::SeqCst) {
                            anyhow::bail!("Export cancelled");
                        }
                        std::fs::rename(&tmp_path, &final_path).map_err(|e| {
                            anyhow::anyhow!(
                                "Failed to finalize '{}': {}",
                                final_path.display(),
                                e
                            )
                        })?;
                        Ok(stats)
                    })();
                    if run.is_err() {
                        let _ = std::fs::remove_file(&tmp_path);
                    }
                    active_tmps
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&(sid, req_seq));
                    let _ = export_tx.send(ExportMsg::Finished {
                        sid,
                        req_seq,
                        path: target_path,
                        result: run.map_err(|e| e.to_string()),
                    });
                });
            }
            src => {
                let db_type = self.active_db_type();
                let Some(select_sql) = src.select_sql(db_type) else {
                    if let Some(ref mut st) = self.sessions[idx].csv_export {
                        st.phase = CsvExportPhase::Error {
                            message: "Could not build SELECT statement for export".into(),
                        };
                    }
                    return;
                };
                let conn_opt = self
                    .conn_map
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&sid)
                    .cloned();
                let Some(conn) = conn_opt else {
                    if let Some(ref mut st) = self.sessions[idx].csv_export {
                        st.phase = CsvExportPhase::Error {
                            message: "Not connected. Use Ctrl+O to connect.".into(),
                        };
                    }
                    return;
                };
                let exec_lock = self.sessions[idx].exec_lock.clone();
                thread::spawn(move || {
                    if cancel.load(Ordering::SeqCst) {
                        return;
                    }
                    let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(_db_guard) = ExportCancelGate::enter_db(&cancel_gate, &cancel) else {
                        return;
                    };
                    active_tmps
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((sid, req_seq), tmp_path.clone());
                    let run = (|| -> anyhow::Result<crate::db::export::CsvExportStats> {
                        let file = std::fs::File::create(&tmp_path).map_err(|e| {
                            anyhow::anyhow!("Cannot create '{}': {}", final_path.display(), e)
                        })?;
                        let mut writer = std::io::BufWriter::with_capacity(EXPORT_BUF_BYTES, file);
                        let mut last_send = std::time::Instant::now();
                        let stats = conn.export_csv_streaming(
                            &select_sql,
                            delimiter,
                            &mut writer,
                            &cancel,
                            &mut |rows_written, bytes_written| {
                                if last_send.elapsed().as_millis() >= 100 {
                                    let _ = export_tx.send(ExportMsg::Progress {
                                        sid,
                                        req_seq,
                                        rows_written,
                                        bytes_written,
                                    });
                                    last_send = std::time::Instant::now();
                                }
                            },
                        )?;
                        use std::io::Write;
                        writer.flush()?;
                        drop(writer);
                        if cancel.load(Ordering::SeqCst) {
                            anyhow::bail!("Export cancelled");
                        }
                        std::fs::rename(&tmp_path, &final_path).map_err(|e| {
                            anyhow::anyhow!(
                                "Failed to finalize '{}': {}",
                                final_path.display(),
                                e
                            )
                        })?;
                        Ok(stats)
                    })();
                    drop(_db_guard);
                    if run.is_err() {
                        let _ = std::fs::remove_file(&tmp_path);
                    }
                    active_tmps
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&(sid, req_seq));
                    let _ = export_tx.send(ExportMsg::Finished {
                        sid,
                        req_seq,
                        path: target_path,
                        result: run.map_err(|e| e.to_string()),
                    });
                });
            }
        }
    }

    /// Cancel an in-flight CSV estimation or streaming export and close the popup.
    /// Synchronizes through `cancel_gate` so `conn.cancel_query()` can never
    /// hit a prior operation ahead of `exec_lock` or a subsequent user query.
    pub fn cancel_csv_export(&mut self) {
        let idx = self.active_idx;
        let sid = self.sessions[idx].id;
        let cancel_info = if let Some(ref st) = self.sessions[idx].csv_export {
            st.cancel.store(true, Ordering::SeqCst);
            if st.is_busy() {
                Some(st.cancel_gate.clone())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(gate) = cancel_info {
            let conn_opt = self
                .conn_map
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&sid)
                .cloned();
            if let Some(conn) = conn_opt {
                thread::spawn(move || {
                    ExportCancelGate::cancel_if_in_db(&gate, || {
                        let _ = conn.cancel_query();
                    });
                });
            }
        }
        // Bump sequence so late messages from the cancelled worker are ignored.
        self.sessions[idx].export_req_seq = self.sessions[idx].export_req_seq.wrapping_add(1);
        self.sessions[idx].csv_export = None;
        self.sessions[idx].set_status("CSV export cancelled");
        self.ui_dirty = true;
    }

    /// Cancel every in-flight CSV export across all tabs and remove any
    /// lingering `.frog.*.tmp` staging files before the process exits.
    pub fn shutdown_exports(&mut self) {
        for sess in &mut self.sessions {
            if let Some(ref st) = sess.csv_export {
                st.cancel.store(true, Ordering::SeqCst);
            }
            sess.csv_export = None;
        }
        let leftover: Vec<PathBuf> = self
            .active_export_tmps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, p)| p)
            .collect();
        for p in leftover {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Close the CSV export popup (posting a completion summary if Done).
    pub fn close_csv_export(&mut self) {
        let idx = self.active_idx;
        let summary = match self.sessions[idx].csv_export.as_ref().map(|e| &e.phase) {
            Some(CsvExportPhase::Done { path, stats, .. }) => Some(format!(
                "Exported {} rows ({}) to {}",
                format_count(stats.rows_written),
                format_bytes(stats.bytes_written),
                path
            )),
            _ => None,
        };
        self.sessions[idx].export_req_seq = self.sessions[idx].export_req_seq.wrapping_add(1);
        self.sessions[idx].csv_export = None;
        if let Some(msg) = summary {
            self.sessions[idx].set_status(msg);
        }
        self.ui_dirty = true;
    }

    /// Poll background CSV export worker messages and apply matching updates.
    pub fn poll_export(&mut self) {
        while let Ok(msg) = self.export_rx.try_recv() {
            self.ui_dirty = true;
            match msg {
                ExportMsg::EstimateProgress {
                    sid,
                    req_seq,
                    stage,
                } => {
                    let Some(idx) = self.sessions.iter().position(|s| s.id == sid) else {
                        continue;
                    };
                    if self.sessions[idx].export_req_seq != req_seq {
                        continue;
                    }
                    let Some(ref mut st) = self.sessions[idx].csv_export else {
                        continue;
                    };
                    if st.req_seq != req_seq {
                        continue;
                    }
                    if let CsvExportPhase::Estimating { stage: cur } = &mut st.phase {
                        *cur = stage;
                    }
                }
                ExportMsg::Estimated {
                    sid,
                    req_seq,
                    result,
                } => {
                    let Some(idx) = self.sessions.iter().position(|s| s.id == sid) else {
                        continue;
                    };
                    if self.sessions[idx].export_req_seq != req_seq {
                        continue;
                    }
                    let Some(ref mut st) = self.sessions[idx].csv_export else {
                        continue;
                    };
                    if st.req_seq != req_seq {
                        continue;
                    }
                    match result {
                        Ok(estimate) => {
                            st.phase = CsvExportPhase::Configure { estimate };
                        }
                        Err(message) => {
                            st.phase = CsvExportPhase::Error { message };
                        }
                    }
                }
                ExportMsg::Progress {
                    sid,
                    req_seq,
                    rows_written,
                    bytes_written,
                } => {
                    let Some(idx) = self.sessions.iter().position(|s| s.id == sid) else {
                        continue;
                    };
                    if self.sessions[idx].export_req_seq != req_seq {
                        continue;
                    }
                    let Some(ref mut st) = self.sessions[idx].csv_export else {
                        continue;
                    };
                    if st.req_seq != req_seq {
                        continue;
                    }
                    if let CsvExportPhase::Exporting {
                        rows_written: r,
                        bytes_written: b,
                        ..
                    } = &mut st.phase
                    {
                        *r = rows_written;
                        *b = bytes_written;
                    }
                }
                ExportMsg::Finished {
                    sid,
                    req_seq,
                    path,
                    result,
                } => {
                    let Some(idx) = self.sessions.iter().position(|s| s.id == sid) else {
                        continue;
                    };
                    if self.sessions[idx].export_req_seq != req_seq {
                        continue;
                    }
                    let Some(ref mut st) = self.sessions[idx].csv_export else {
                        continue;
                    };
                    if st.req_seq != req_seq {
                        continue;
                    }
                    let delimiter = st.active_delimiter();
                    match result {
                        Ok(stats) => {
                            st.phase = CsvExportPhase::Done {
                                path,
                                delimiter,
                                stats,
                            };
                        }
                        Err(message) => {
                            st.phase = CsvExportPhase::Error { message };
                        }
                    }
                }
            }
        }
    }

    /// Whether a backend error message indicates a user-requested cancellation.
    pub fn is_cancelled_msg(msg: &str) -> bool {
        msg == "Query cancelled"
            || msg.contains("ORA-01013")
            || msg.contains("ORA-01014")
            || msg.contains("57014")
            || msg.to_lowercase().contains("cancel")
            || msg.to_lowercase().contains("interrupted")
    }

    pub fn cancel_query(&mut self) {
        if self.sessions[self.active_idx]
            .csv_export
            .as_ref()
            .is_some_and(|e| e.is_busy())
        {
            self.cancel_csv_export();
            return;
        }
        let id = self.sessions[self.active_idx].id;

        if !self.sessions[self.active_idx].pending_query
            && !self.sessions[self.active_idx].paging
            && !self.sessions[self.active_idx].ddl_loading
            && !self.sessions[self.active_idx].perf_loading
        {
            return;
        }

        // Take the connection out of the map before interrupting it so a
        // concurrent reconnect can't race with the break.
        self.sessions[self.active_idx].set_status("Cancelling query…");

        let conn = {
            let map = match self.conn_map.lock() {
                Ok(m) => m,
                Err(_) => {
                    self.sessions[self.active_idx].status_message =
                        Some("Cannot cancel: connection map locked".into());
                    return;
                }
            };
            map.get(&id).cloned()
        };

        match conn {
            Some(conn) => {
                // Run cancel off the UI thread so Postgres TCP+TLS CancelToken
                // or Oracle OCIBreak cannot stall the TUI on slow/dead links.
                thread::spawn(move || {
                    let _ = conn.cancel_query();
                });
                self.sessions[self.active_idx].set_status("Query cancellation requested");
            }
            None => {
                self.sessions[self.active_idx].set_status("Cannot cancel: not connected");
            }
        }
    }

    pub fn poll_conn_result(&mut self) {
        while let Ok((id, seq, outcome, name, connected_params)) = self.conn_result_rx.try_recv() {
            self.ui_dirty = true;
            let Some(idx) = self.sessions.iter().position(|s| s.id == id) else {
                // Session tab was closed while connecting: close the handle off
                // the UI thread so OCILogoff cannot stall rendering.
                if let Ok(conn) = outcome {
                    std::thread::spawn(move || {
                        let _ = conn.close();
                    });
                }
                continue;
            };
            if self.sessions[idx].conn_seq != seq {
                // Superseded by a newer connect attempt on this session.
                if let Ok(conn) = outcome {
                    std::thread::spawn(move || {
                        let _ = conn.close();
                    });
                }
                continue;
            };
            match outcome {
                Ok(conn) => {
                    let dialect = conn.db_type();
                    let old_conn = self
                        .conn_map
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(id, conn);
                    if let Some(old) = old_conn {
                        std::thread::spawn(move || {
                            let _ = old.close();
                        });
                    }
                    let sess = &mut self.sessions[idx];
                    sess.connecting = false;
                    sess.is_connected = true;
                    sess.connect_error = None;
                    sess.name = name;
                    sess.connected_params = Some(connected_params);
                    // Fresh connection: drop any metadata/explorer/perf/F2 state
                    // from a previous connection and bump sequence tokens so
                    // in-flight worker replies from the old DB are discarded.
                    let next_meta_gen = sess.metadata.generation.wrapping_add(1);
                    sess.metadata = MetadataStore::default();
                    sess.metadata.generation = next_meta_gen;
                    sess.metadata.set_dialect(dialect);
                    sess.job_seq = sess.job_seq.wrapping_add(1);
                    sess.ddl_req_seq = sess.ddl_req_seq.wrapping_add(1);
                    sess.perf_latest_seq
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    sess.session_list_req = sess.session_list_req.wrapping_add(1);
                    sess.sql_req = sess.sql_req.wrapping_add(1);
                    sess.plan_req = sess.plan_req.wrapping_add(1);
                    sess.last_sql = None;
                    sess.completion = None;
                    sess.explorer_loaded = false;
                    sess.explorer_schemas.clear();
                    sess.explorer_struct_pending = 0;
                    sess.session_list_cache.clear();
                    sess.plan_sql_text = None;
                    sess.plan_result = None;
                    sess.ddl_object = None;
                    sess.ddl_error = None;
                    sess.ddl_loading = false;
                    sess.perf_cursor = 0;
                    sess.perf_results.clear();
                    sess.perf_snapshot = None;
                    sess.perf_snapshot_error = None;
                    sess.perf_history = PerfHistory::default();
                    sess.perf_loading = false;
                    sess.perf_last_refresh = None;
                    sess.perf_fallback_cache.clear();
                    // No eager metadata bootstrap: schemas/objects load lazily
                    // on first completion use, so connecting never scans
                    // ALL_OBJECTS / pg_class for users who never complete.
                }
                Err(err) => {
                    let sess = &mut self.sessions[idx];
                    sess.connecting = false;
                    sess.connect_error = Some(err);
                }
            }
        }
    }

    pub fn poll_result(&mut self) {
        let cap = self.max_results_per_session;
        for _ in 0..32 {
            let Ok((session_id, seq, qr, done)) = self.result_rx.try_recv() else {
                break;
            };
            self.ui_dirty = true;
            if let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) {
                // Ignore results from an outdated job (superseded by a newer
                // execution on the same session) — prevents interleaving/stale data.
                if seq < sess.job_seq {
                    continue;
                }
                if done {
                    sess.pending_query = false;
                    sess.paging = false;
                }

                // A cancellation is not an error — surface it as a status message
                // and clear the stale "Cancelling…" notice, instead of pushing a
                // red error row into the results.
                let cancelled = qr.is_error
                    && qr
                        .error_msg
                        .as_deref()
                        .map(Self::is_cancelled_msg)
                        .unwrap_or(false);
                if cancelled {
                    sess.pending_query = false;
                    sess.paging = false;
                    sess.set_status("Query cancelled");
                    continue;
                }

                if qr.page_offset > 0 {
                    // Pagination continuation — append rows to the last result
                    if let Some(last) = sess.results.last_mut() {
                        if !qr.is_error {
                            // Guard against stale/dupe pages: only append when
                            // the offset lines up with the loaded rows.
                            let expected = last.page_offset + last.rows.len();
                            if qr.page_offset != expected {
                                sess.set_status(format!(
                                    "⚠ Ignored stale page (offset {} != loaded {})",
                                    qr.page_offset, expected
                                ));
                            } else {
                                let base_row = last.rows.len();
                                last.raw_meta.extend_offset(qr.raw_meta, base_row);
                                last.rows.extend(qr.rows);
                                last.truncated = qr.truncated;
                                last.elapsed_ms += qr.elapsed_ms;
                                last.byte_count += qr.byte_count;
                                last.total_fetched += qr.total_fetched;
                            }
                            // Keep the viewport where it is: the user is
                            // usually at the bottom when auto-paging fires,
                            // and jumping to the absolute last row would skip
                            // the freshly loaded rows.
                        } else {
                            // A paged fetch failed: surface it as a status-line
                            // message instead of polluting the result list with a
                            // duplicate/error row on top of the existing data.
                            let msg = qr
                                .error_msg
                                .as_deref()
                                .unwrap_or("Failed to fetch more rows");
                            sess.set_status(format!("⚠ {}", msg));
                        }
                    } else {
                        // No result to append to (trimmed/cleared while the
                        // page was in flight): keep it as a fresh result so
                        // rows are never silently lost.
                        if !qr.is_error {
                            sess.results.push(qr);
                        } else {
                            let msg = qr
                                .error_msg
                                .as_deref()
                                .unwrap_or("Failed to fetch more rows");
                            sess.set_status(format!("⚠ {}", msg));
                        }
                    }
                } else {
                    // Fresh query result
                    sess.results.push(qr);
                    sess.scroll_offset = 0;
                    sess.col_scroll_offset = 0;
                    sess.table_selection = None;
                }

                // Enforce the per-session results cap (drop oldest pages).
                if sess.results.len() > cap {
                    let excess = sess.results.len() - cap;
                    sess.results.drain(0..excess);
                }
            }
        }
    }

    // -------------------------------------------------------------------
    // SQL completion (see docs/sql-completion.md)
    // -------------------------------------------------------------------

    /// Build a completion context for a session's editor at its cursor.
    fn completion_context(&self, idx: usize) -> (CompletionContext, usize, usize) {
        let ed = &self.sessions[idx].editor;
        let dialect = self.session_db_type(idx);
        let text = ed.text();
        let ctx = completion::analyze(&text, ed.cursor_char_offset(), dialect);
        (ctx, ed.cursor_row, ed.cursor_col)
    }

    /// Ctrl+Space: analyze the statement and open the popup with whatever is
    /// already cached. Missing metadata is requested in the background; the
    /// keystroke path never touches the database.
    pub fn open_completion(&mut self) {
        let idx = self.active_idx;
        if !self.sessions[idx].is_connected {
            self.sessions[idx].set_status("Completion needs a connection (Ctrl+O)");
            return;
        }
        let (ctx, row, col) = self.completion_context(idx);
        if ctx.in_literal {
            self.sessions[idx].set_status("No completion inside a string or comment");
            return;
        }
        self.sessions[idx].metadata.set_dialect(ctx.dialect);
        let items = completion::build_items(&ctx, &self.sessions[idx].metadata);
        let loading =
            !self.sessions[idx].metadata.bootstrapped() || self.sessions[idx].metadata.loading();
        let mut popup = CompletionPopup::new(items, ctx.word_start, row, col, loading);
        popup.prefix = ctx.prefix.clone();
        if popup.items.is_empty() && !loading {
            popup.note = Some("No suggestions".into());
        }
        self.sessions[idx].completion = Some(popup);
        self.ensure_completion_metadata(idx, &ctx);
    }

    /// Recompute the open popup after an edit or after metadata arrives.
    pub fn refresh_completion(&mut self) {
        let idx = self.active_idx;
        if self.sessions[idx].completion.is_none() {
            return;
        }
        let (ctx, row, col) = self.completion_context(idx);
        if ctx.in_literal {
            self.sessions[idx].completion = None;
            return;
        }
        let items = completion::build_items(&ctx, &self.sessions[idx].metadata);
        let loading =
            !self.sessions[idx].metadata.bootstrapped() || self.sessions[idx].metadata.loading();
        let popup = self.sessions[idx]
            .completion
            .as_mut()
            .expect("completion checked above");
        if popup.prefix != ctx.prefix {
            popup.selected = 0;
            popup.prefix = ctx.prefix.clone();
        }
        popup.items = items;
        popup.word_start = ctx.word_start;
        popup.cursor_row = row;
        popup.cursor_col = col;
        popup.loading = loading;
        popup.note = if popup.items.is_empty() && !loading {
            Some("No suggestions".into())
        } else {
            None
        };
        popup.selected = popup.selected.min(popup.items.len().saturating_sub(1));
        self.ensure_completion_metadata(idx, &ctx);
    }

    pub fn close_completion(&mut self) {
        self.sessions[self.active_idx].completion = None;
    }

    /// Move the popup highlight (Up/Down/Page*).
    pub fn move_completion(&mut self, delta: isize) {
        if let Some(p) = self.sessions[self.active_idx].completion.as_mut() {
            p.move_selection(delta);
        }
    }

    /// Insert the highlighted suggestion, replacing the word being typed.
    pub fn accept_completion(&mut self) {
        let idx = self.active_idx;
        let Some(popup) = self.sessions[idx].completion.take() else {
            return;
        };
        let Some(item) = popup.items.get(popup.selected) else {
            return;
        };
        let insert = item.insert_text.clone();
        let ed = &mut self.sessions[idx].editor;
        // The popup is closed on any cursor movement, but check the row anyway
        // so a stale popup can never edit the wrong line.
        if ed.cursor_row != popup.cursor_row {
            return;
        }
        let Some(line_len) = ed.lines.get(ed.cursor_row).map(|l| l.len()) else {
            return;
        };
        let col = ed.cursor_col.min(line_len);
        let start = popup.word_start.min(col);
        let line = &ed.lines[ed.cursor_row];
        if !line.is_char_boundary(start) || !line.is_char_boundary(col) {
            return;
        }
        ed.push_undo();
        let line = &mut ed.lines[ed.cursor_row];
        line.replace_range(start..col, &insert);
        ed.cursor_col = start + insert.len();
    }

    /// Connection for a session index (metadata workers share it with user
    /// queries and serialize through the session's `exec_lock`).
    fn connection_for(&self, idx: usize) -> Option<Arc<dyn DbConnection>> {
        let id = self.sessions.get(idx)?.id;
        self.conn_map.lock().ok()?.get(&id).cloned()
    }

    fn request_bootstrap(&mut self, idx: usize) {
        let Some(conn) = self.connection_for(idx) else {
            return;
        };
        let sess = &mut self.sessions[idx];
        if !sess.metadata.pending.insert("*".into()) {
            return;
        }
        let (id, generation, exec_lock) =
            (sess.id, sess.metadata.generation, sess.exec_lock.clone());
        metadata::spawn_meta_job(
            conn,
            exec_lock,
            self.meta_tx.clone(),
            id,
            generation,
            MetaRequest::Bootstrap,
        );
    }

    fn request_objects(&mut self, idx: usize, schemas: Vec<(String, Option<String>)>) {
        let Some(conn) = self.connection_for(idx) else {
            return;
        };
        let dialect = self.sessions[idx].metadata.dialect;
        let id = self.sessions[idx].id;
        let generation = self.sessions[idx].metadata.generation;
        let exec_lock = self.sessions[idx].exec_lock.clone();
        for (schema, prefix) in schemas {
            let key = format!("o:{}", metadata::norm_ident(dialect, &schema, false));
            if !self.sessions[idx].metadata.pending.insert(key) {
                continue;
            }
            metadata::spawn_meta_job(
                conn.clone(),
                exec_lock.clone(),
                self.meta_tx.clone(),
                id,
                generation,
                MetaRequest::Objects {
                    schema: schema.clone(),
                    prefix,
                },
            );
        }
    }

    fn request_columns(&mut self, idx: usize, refs: Vec<TableRef>) {
        if refs.is_empty() {
            return;
        }
        let Some(conn) = self.connection_for(idx) else {
            return;
        };
        let dialect = self.sessions[idx].metadata.dialect;
        let current_schema = self.sessions[idx].metadata.current_schema.clone();
        let id = self.sessions[idx].id;
        let generation = self.sessions[idx].metadata.generation;
        let exec_lock = self.sessions[idx].exec_lock.clone();

        let mut fresh: Vec<TableRef> = Vec::new();
        for r in refs {
            let schema = r.schema.as_deref().unwrap_or(&current_schema);
            let key = format!(
                "c:{}:{}",
                metadata::norm_ident(dialect, schema, false),
                metadata::norm_ident(dialect, &r.name, false)
            );
            if self.sessions[idx].metadata.pending.insert(key) {
                fresh.push(r);
            }
        }
        if fresh.is_empty() {
            return;
        }
        metadata::spawn_meta_job(
            conn,
            exec_lock,
            self.meta_tx.clone(),
            id,
            generation,
            MetaRequest::Columns {
                refs: fresh,
                current_schema,
            },
        );
    }

    /// Request whatever the current context needs, at most once per key while
    /// a request is in flight and never synchronously.
    fn ensure_completion_metadata(&mut self, idx: usize, ctx: &CompletionContext) {
        if !self.sessions[idx].is_connected {
            return;
        }
        if !self.sessions[idx].metadata.can_request() {
            return;
        }

        let mut want_bootstrap = false;
        let mut object_schemas: Vec<(String, Option<String>)> = Vec::new();
        let mut column_refs: Vec<TableRef> = Vec::new();

        {
            let store = &self.sessions[idx].metadata;
            let current = store.current_schema.clone();

            if !store.bootstrapped() {
                want_bootstrap = true;
            }

            let need_objects = match ctx.parts.len() {
                0 => matches!(ctx.clause, Clause::From | Clause::Join | Clause::Dml),
                1 => {
                    let q = &ctx.parts[0];
                    completion::find_ref(ctx, &q.text, q.quoted).is_none()
                        && store.find_schema(&q.text, q.quoted).is_some()
                }
                _ => false,
            };

            if need_objects {
                let schema = match ctx.parts.first() {
                    Some(q) => store.find_schema(&q.text, q.quoted).map(|s| s.to_string()),
                    None => (!current.is_empty()).then(|| current.clone()),
                };
                if let Some(schema) = schema {
                    if store.objects_need_load(&schema) {
                        // No prefix when the qualifier is a full schema name:
                        // the user wants the whole (capped) list.
                        object_schemas.push((schema, None));
                    }
                } else if ctx.parts.len() == 1 {
                    // A partial word that is not a schema name is most likely
                    // a partial object name in the current schema — push the
                    // prefix to the server so huge schemas transfer only the
                    // matching rows instead of the full list.
                    let q = &ctx.parts[0];
                    if !current.is_empty()
                        && !q.text.is_empty()
                        && store.objects_need_load(&current)
                    {
                        object_schemas.push((current.clone(), Some(q.text.clone())));
                    }
                }
            }

            // Columns of every table in the statement (one batched query).
            for r in ctx.refs.iter().take(20) {
                if ctx
                    .ctes
                    .iter()
                    .any(|c| store.ident_eq(c, &r.name, r.quoted))
                {
                    continue;
                }
                let schema = match r.schema.as_deref() {
                    Some(s) => Some(s),
                    None if !current.is_empty() => Some(current.as_str()),
                    None => None,
                };
                let Some(schema) = schema else {
                    continue;
                };
                if store.columns_need_load(schema, &r.name) {
                    column_refs.push(r.clone());
                }
            }

            // `schema.table.` in a statement with no FROM clause yet.
            if ctx.parts.len() >= 2 {
                let schema_part = &ctx.parts[ctx.parts.len() - 2];
                let table_part = &ctx.parts[ctx.parts.len() - 1];
                if completion::find_ref(ctx, &schema_part.text, schema_part.quoted).is_none() {
                    if let Some(schema) = store.find_schema(&schema_part.text, schema_part.quoted) {
                        if store.columns_need_load(schema, &table_part.text) {
                            column_refs.push(TableRef {
                                schema: Some(schema.to_string()),
                                schema_quoted: schema_part.quoted,
                                name: table_part.text.clone(),
                                quoted: table_part.quoted,
                                alias: None,
                            });
                        }
                    }
                }
            }
        }

        if want_bootstrap {
            self.request_bootstrap(idx);
        }
        if !object_schemas.is_empty() {
            self.request_objects(idx, object_schemas);
        }
        if !column_refs.is_empty() {
            self.request_columns(idx, column_refs);
        }
    }

    /// Apply background metadata results. Stale generations are discarded so
    /// a DDL invalidation can never be overwritten by an older response.
    pub fn poll_metadata(&mut self) {
        let mut touched_active = false;
        while let Ok(msg) = self.meta_rx.try_recv() {
            self.ui_dirty = true;
            let Some(idx) = self.sessions.iter().position(|s| s.id == msg.session_id) else {
                continue;
            };
            let sess = &mut self.sessions[idx];
            if msg.generation != sess.metadata.generation {
                continue;
            }
            match msg.kind {
                MetaKind::Bootstrap {
                    current_schema,
                    schemas,
                } => {
                    sess.metadata.pending.remove("*");
                    let mut ok = true;
                    match current_schema {
                        Ok(cs) => sess.metadata.current_schema = cs,
                        Err(e) => {
                            sess.metadata.mark_error(e);
                            ok = false;
                        }
                    }
                    match schemas {
                        Ok(v) => sess.metadata.put_schemas(v),
                        Err(e) => {
                            sess.metadata.mark_error(e);
                            ok = false;
                        }
                    }
                    if ok {
                        sess.metadata.mark_ok();
                    }
                }
                MetaKind::Objects {
                    schema,
                    complete,
                    objects,
                } => {
                    let key = format!("o:{}", sess.metadata.schema_key(&schema));
                    sess.metadata.pending.remove(&key);
                    match objects {
                        Ok(objs) => {
                            sess.metadata.put_objects(&schema, objs, complete);
                            sess.metadata.mark_ok();
                        }
                        Err(e) => sess.metadata.mark_error(e),
                    }
                }
                MetaKind::Columns {
                    requested,
                    found,
                    error,
                } => {
                    for key in &requested {
                        sess.metadata
                            .pending
                            .remove(&format!("c:{}:{}", key.0, key.1));
                    }
                    match error {
                        Some(e) => sess.metadata.mark_error(e),
                        None => {
                            for tc in found {
                                sess.metadata.put_columns(&tc.schema, &tc.table, tc.columns);
                            }
                            // Cache misses as empty so a nonexistent/unauthorized
                            // table is not queried on every keystroke.
                            for key in requested {
                                sess.metadata.mark_columns_loaded(key);
                            }
                            sess.metadata.mark_ok();
                        }
                    }
                }
            }
            if idx == self.active_idx {
                touched_active = true;
            }
        }
        if touched_active {
            self.refresh_completion();
        }
    }

    /// Run a short catalog/session operation on the active session's connection.
    /// Background workers use `active_connection()` + `exec_lock` directly so
    /// the UI thread never blocks; this helper is kept for parity in tests.
    #[allow(dead_code)]
    fn with_active_conn_sync<T>(
        &self,
        op: impl FnOnce(&dyn DbConnection) -> Result<T, String>,
    ) -> Result<T, String> {
        let sess = &self.sessions[self.active_idx];
        if sess.pending_query || sess.paging {
            return Err("Connection busy (query running) — wait or cancel with Esc.".into());
        }
        let id = sess.id;
        let exec_lock = sess.exec_lock.clone();
        let conn = self
            .conn_map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
            .ok_or_else(|| String::from("Not connected. Use Ctrl+O to connect."))?;
        let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
        op(conn.as_ref())
    }

    /// Query the backend for its session list (background; use
    /// `request_session_list` — this sync variant is kept for tests).
    #[allow(dead_code)]
    pub fn get_session_info(&self) -> Result<Vec<DbSessionInfo>, String> {
        self.with_active_conn_sync(|c| {
            c.query_sessions().map_err(|e| {
                if c.db_type() == DbType::Oracle {
                    OracleConnection::friendly_session_error(&e.to_string())
                } else {
                    e.to_string()
                }
            })
        })
    }

    /// Number of visible columns in the F2 session browser (shared by
    /// Oracle + Postgres layouts, so `s` cycling is stable across backends).
    pub const SESSION_VIEW_COL_COUNT: usize = 11;

    /// Whether a session row counts as ACTIVE (Oracle `ACTIVE` / Postgres
    /// `active`, case-insensitive).
    pub fn session_info_is_active(info: &DbSessionInfo) -> bool {
        info.status.eq_ignore_ascii_case("active")
    }

    /// Short header label for a session-browser sort column (Oracle naming;
    /// Postgres maps to the same positions).
    pub fn session_view_col_label(col: usize) -> &'static str {
        match col {
            0 => "SID",
            1 => "Serial#",
            2 => "DB User",
            3 => "OS User",
            4 => "Machine",
            5 => "RAC/Node",
            6 => "Service",
            7 => "Status",
            8 => "Program",
            9 => "SQL_ID",
            10 => "Logon Time",
            _ => "?",
        }
    }

    fn compare_session_info(
        a: &DbSessionInfo,
        b: &DbSessionInfo,
        col: usize,
    ) -> std::cmp::Ordering {
        let cmp_ci = |x: &str, y: &str| {
            x.bytes()
                .map(|b| b.to_ascii_lowercase())
                .cmp(y.bytes().map(|b| b.to_ascii_lowercase()))
                .then_with(|| x.cmp(y))
        };
        match col {
            0 => a.sid.cmp(&b.sid),
            1 => a.serial.cmp(&b.serial),
            2 => cmp_ci(&a.username, &b.username),
            3 => cmp_ci(&a.osuser, &b.osuser),
            4 => cmp_ci(&a.machine, &b.machine),
            5 => cmp_ci(&a.ha_node, &b.ha_node),
            6 => cmp_ci(&a.service_name, &b.service_name),
            7 => cmp_ci(&a.status, &b.status),
            8 => cmp_ci(&a.program, &b.program),
            9 => cmp_ci(&a.sql_id, &b.sql_id),
            10 => a.logon_time.cmp(&b.logon_time),
            _ => std::cmp::Ordering::Equal,
        }
    }

    /// Apply the active session's F2 filter + sort to a raw list.
    fn apply_session_view(&self, idx: usize, mut list: Vec<DbSessionInfo>) -> Vec<DbSessionInfo> {
        let sess = &self.sessions[idx];
        if sess.session_view_active_only {
            list.retain(Self::session_info_is_active);
        }
        if let Some(col) = sess.session_view_sort_col {
            let desc = sess.session_view_sort_desc;
            list.sort_by(|a, b| {
                let ord = Self::compare_session_info(a, b, col);
                if desc {
                    ord.reverse()
                } else {
                    ord
                }
            });
        }
        list
    }

    /// Clamp the F2 cursor into the visible (filtered/sorted) list.
    fn clamp_session_cursor(&mut self, idx: usize) {
        let visible_len = self.visible_session_list_len(idx);
        let sess = &mut self.sessions[idx];
        if visible_len == 0 {
            sess.session_view_cursor = 0;
        } else {
            sess.session_view_cursor = sess.session_view_cursor.min(visible_len - 1);
        }
    }

    fn visible_session_list_len(&self, idx: usize) -> usize {
        let sess = &self.sessions[idx];
        let mut len = 0;
        for info in &sess.session_list_cache {
            if sess.session_view_active_only && !Self::session_info_is_active(info) {
                continue;
            }
            len += 1;
        }
        len
    }

    /// Toggle the ACTIVE-only filter (`a`). Resets the cursor + reloads SQL.
    pub fn toggle_session_active_filter(&mut self) {
        let idx = self.active_idx;
        {
            let sess = &mut self.sessions[idx];
            sess.session_view_active_only = !sess.session_view_active_only;
            sess.session_view_cursor = 0;
            let msg = if sess.session_view_active_only {
                "Session browser: showing ACTIVE sessions only (a to show all)"
            } else {
                "Session browser: showing all sessions"
            };
            sess.set_status(msg);
        }
        self.clamp_session_cursor(idx);
        self.schedule_selected_sql();
    }

    /// Cycle the sort column (`s`): col0 → col1 → … → last → unsorted → col0…
    /// Each step sorts ascending; `S` toggles the direction.
    pub fn cycle_session_sort(&mut self) {
        let idx = self.active_idx;
        {
            let sess = &mut self.sessions[idx];
            sess.session_view_sort_col = match sess.session_view_sort_col {
                None => Some(0),
                Some(c) if c + 1 < Self::SESSION_VIEW_COL_COUNT => Some(c + 1),
                Some(_) => None,
            };
            sess.session_view_sort_desc = false;
            sess.session_view_cursor = 0;
            let msg = match sess.session_view_sort_col {
                None => "Session browser: cleared sorting (DB order)".to_string(),
                Some(c) => format!(
                    "Session browser: sorted by {} ▲ (s: next col, S: direction)",
                    Self::session_view_col_label(c)
                ),
            };
            sess.set_status(msg);
        }
        self.clamp_session_cursor(idx);
        self.schedule_selected_sql();
    }

    /// Toggle sort direction (`S`). No-op message when nothing is sorted.
    pub fn toggle_session_sort_dir(&mut self) {
        let idx = self.active_idx;
        {
            let sess = &mut self.sessions[idx];
            match sess.session_view_sort_col {
                None => {
                    sess.session_view_sort_col = Some(0);
                    sess.session_view_sort_desc = false;
                    sess.session_view_cursor = 0;
                    sess.set_status(format!(
                        "Session browser: sorted by {} ▲ (s: next col, S: direction)",
                        Self::session_view_col_label(0)
                    ));
                }
                Some(c) => {
                    sess.session_view_sort_desc = !sess.session_view_sort_desc;
                    sess.session_view_cursor = 0;
                    let arrow = if sess.session_view_sort_desc {
                        "▼"
                    } else {
                        "▲"
                    };
                    sess.set_status(format!(
                        "Session browser: sorted by {} {} (s: next col, S: direction)",
                        Self::session_view_col_label(c),
                        arrow
                    ));
                }
            }
        }
        self.clamp_session_cursor(idx);
        self.schedule_selected_sql();
    }

    /// Request an F2 list refresh in the background (never blocks the UI).
    /// Returns the currently cached visible list; the fresh list arrives via
    /// `poll_f2()` and auto-loads the cursor row's SQL. Duplicate requests
    /// while one is in flight are coalesced.
    pub fn refresh_session_list(&mut self) -> Vec<DbSessionInfo> {
        self.request_session_list();
        self.visible_session_list()
    }

    fn request_session_list(&mut self) {
        let idx = self.active_idx;
        let sess_id = self.sessions[idx].id;
        if self.sessions[idx].session_list_loading {
            return;
        }
        let Some(conn) = self.active_connection() else {
            let sess = &mut self.sessions[idx];
            sess.session_view_error = Some("Not connected. Use Ctrl+O to connect.".into());
            sess.session_list_cache.clear();
            sess.session_list_since = Some(std::time::Instant::now());
            sess.session_view_cursor = 0;
            return;
        };
        let exec_lock = self.sessions[idx].exec_lock.clone();
        let req = self.sessions[idx].session_list_req.wrapping_add(1);
        self.sessions[idx].session_list_req = req;
        self.sessions[idx].session_list_loading = true;
        let tx = self.f2list_tx.clone();
        thread::spawn(move || {
            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let res = conn.query_sessions().map_err(|e| {
                if conn.db_type() == DbType::Oracle {
                    OracleConnection::friendly_session_error(&e.to_string())
                } else {
                    e.to_string()
                }
            });
            let _ = tx.send(F2ListMsg {
                sid: sess_id,
                req,
                result: res,
            });
        });
    }

    /// Cached F2 list (no DB hit). Renderers and cursor movement must use
    /// this — never query the database from a draw call.
    pub fn cached_session_list(&self) -> Vec<DbSessionInfo> {
        self.sessions[self.active_idx].session_list_cache.clone()
    }

    /// Visible F2 list: cache + ACTIVE filter + column sort. Renderers and
    /// cursor movement must use this (never the raw cache) so the highlight
    /// always indexes the rows actually shown.
    pub fn visible_session_list(&self) -> Vec<DbSessionInfo> {
        let idx = self.active_idx;
        let raw = self.sessions[idx].session_list_cache.clone();
        self.apply_session_view(idx, raw)
    }

    /// Seconds since the last F2 list refresh (None = never refreshed).
    pub fn session_list_age_secs(&self) -> Option<u64> {
        self.sessions[self.active_idx]
            .session_list_since
            .map(|t| t.elapsed().as_secs())
    }

    /// Whether the cached F2 list is stale and due for auto-refresh.
    /// `session_refresh_secs == 0` disables auto-refresh (manual `R` only),
    /// except that a never-fetched list still counts as stale.
    pub fn session_list_stale(&self) -> bool {
        let sess = &self.sessions[self.active_idx];
        match sess.session_list_since {
            None => true,
            Some(since) => {
                if self.session_refresh_secs == 0 {
                    false
                } else {
                    since.elapsed() >= std::time::Duration::from_secs(self.session_refresh_secs)
                }
            }
        }
    }

    /// TTL-guarded F2 list: returns the cache immediately, kicking off a
    /// background refresh when stale. Renderers must use
    /// `visible_session_list()` instead to stay side-effect free.
    #[allow(dead_code)]
    pub(crate) fn fresh_session_list(&mut self) -> Vec<DbSessionInfo> {
        if self.session_list_stale() {
            self.ui_dirty = true;
            self.request_session_list();
        }
        self.visible_session_list()
    }

    /// Periodic auto-refresh for the F2 browser. Called every frame from the
    /// TUI loop; only requests when the browser is open and the TTL expired.
    /// Never blocks: the refresh runs on a worker thread.
    pub fn tick_session_view(&mut self) {
        // Settle-debounce: a scheduled per-row preload whose deadline passed
        // fires here (UI-thread cheap check; the fetch runs on a worker).
        self.fire_due_sql();
        if self.sessions[self.active_idx].mode != SessionMode::SessionView {
            return;
        }
        if self.sessions[self.active_idx].pending_query
            || self.sessions[self.active_idx].paging
            || self.sessions[self.active_idx].session_list_loading
            || self.sessions[self.active_idx].sql_loading
            || self.sessions[self.active_idx].plan_loading
        {
            return;
        }
        if self.session_list_stale() {
            self.ui_dirty = true;
            self.request_session_list();
        }
    }

    /// Open the F2 session browser: reset selection/plan state, request a
    /// background refresh; the cursor row's SQL loads when the list arrives.
    pub fn enter_session_view(&mut self) {
        let idx = self.active_idx;
        {
            let s = &mut self.sessions[idx];
            s.mode = SessionMode::SessionView;
            s.session_view_cursor = 0;
            s.session_view_col_scroll = 0;
            s.session_view_max_col_scroll = 0;
            s.session_view_active_only = false;
            s.session_view_sort_col = None;
            s.session_view_sort_desc = false;
            s.plan_sql_text = None;
            s.plan_sql_error = None;
            s.plan_for = None;
            s.plan_result = None;
            s.plan_scroll = 0;
            s.plan_hscroll = 0;
            s.sql_scroll = 0;
            s.session_view_error = None;
            s.sql_loading = false;
            s.sql_debounce_until = None;
            s.plan_loading = false;
        }
        self.request_session_list();
    }

    /// Debounce delay before a scheduled F2 SQL preload fires (ms). Rapid
    /// arrow-key scrolling reschedules instead of fetching, so only the
    /// settled row hits the wire — and in-flight loads are invalidated via
    /// `sql_req` (stale worker results are dropped in `poll_f2`).
    const F2_SQL_DEBOUNCE_MS: u64 = 250;

    /// Schedule a debounced preload of the highlighted row's (capped) SQL.
    /// Cancels any in-flight load by bumping `sql_req` so its late result
    /// is dropped as stale. No-op outside SessionView.
    pub fn schedule_selected_sql(&mut self) {
        let idx = self.active_idx;
        if self.sessions[idx].mode != SessionMode::SessionView {
            return;
        }
        // Invalidate in-flight SQL so a fast scroll doesn't pay for rows
        // nobody looks at; the worker result arrives stale and is dropped.
        self.sessions[idx].sql_req = self.sessions[idx].sql_req.wrapping_add(1);
        self.sessions[idx].sql_loading = false;
        self.sessions[idx].sql_debounce_until = Some(
            std::time::Instant::now() + std::time::Duration::from_millis(Self::F2_SQL_DEBOUNCE_MS),
        );
    }

    /// Fire a due debounced preload (called from `tick_session_view` and
    /// `poll_f2`). Skips while a query page is loading or another SQL fetch
    /// is already in flight.
    fn fire_due_sql(&mut self) {
        let due = {
            let sess = &self.sessions[self.active_idx];
            matches!(sess.sql_debounce_until, Some(t) if t <= std::time::Instant::now())
        };
        if !due {
            return;
        }
        self.sessions[self.active_idx].sql_debounce_until = None;
        let (in_view, busy) = {
            let sess = &self.sessions[self.active_idx];
            (
                sess.mode == SessionMode::SessionView,
                sess.pending_query || sess.paging || sess.sql_loading || sess.session_list_loading,
            )
        };
        if in_view && !busy {
            self.ui_dirty = true;
            self.load_selected_sql();
        }
    }

    /// Move the F2 highlight and preload that row's SQL in the background.
    /// Arrow keys never touch the database on the UI thread anymore.
    pub fn move_session_cursor(&mut self, delta: isize) {
        let len = self.visible_session_list().len();
        if len == 0 {
            // No rows yet (list still loading) — let the list arrival load SQL.
            return;
        }
        let idx = self.active_idx;
        let cur = self.sessions[idx].session_view_cursor as isize;
        let next = cur.saturating_add(delta).clamp(0, len as isize - 1) as usize;
        if next != self.sessions[idx].session_view_cursor {
            self.sessions[idx].session_view_cursor = next;
            // Debounced: fires only when the cursor settles, so fast
            // scrolling issues one capped fetch instead of one per row.
            self.schedule_selected_sql();
        } else {
            // Cursor didn't move (already at top/bottom): only reload when we
            // have neither text nor a recorded failure for this row and no
            // load is in flight. Without the `plan_for` guard an idle session
            // (no SQL_ID) would reload on every key press, and without the
            // error guard `poll_f2` would retry it on every frame.
            let (has_text, has_error, loading, already_for_row) = {
                let sess = &self.sessions[self.active_idx];
                let label = self
                    .visible_session_list()
                    .get(sess.session_view_cursor)
                    .map(|info| format!("{} {}", info.sid, info.username));
                (
                    sess.plan_sql_text.is_some(),
                    sess.plan_sql_error.is_some(),
                    sess.sql_loading,
                    label.as_ref() == sess.plan_for.as_ref(),
                )
            };
            if !has_text && !has_error && !loading && !already_for_row {
                self.schedule_selected_sql();
            }
        }
    }

    /// Load the capped preview (~1KB) of the highlighted F2 row in the
    /// background. Clears any previous plan; failures surface as a status
    /// message when the worker result arrives. Reads from the visible
    /// (filtered/sorted) list. Full text is fetched only on demand
    /// (`explain_selected`), so arrow-key scrolling never pulls CLOBs or
    /// multi-MB query text over the wire.
    pub fn load_selected_sql(&mut self) {
        // A direct load consumes any pending debounce (no double fetch).
        self.sessions[self.active_idx].sql_debounce_until = None;
        let (info, label) = {
            let idx = self.active_idx;
            let cursor = self.sessions[idx].session_view_cursor;
            match self.visible_session_list().get(cursor).cloned() {
                Some(info) => {
                    let label = format!("{} {}", info.sid, info.username);
                    (Some(info), Some(label))
                }
                None => (None, None),
            }
        };
        let Some(info) = info else {
            let idx = self.active_idx;
            let s = &mut self.sessions[idx];
            s.plan_sql_text = None;
            s.plan_sql_error = None;
            s.plan_result = None;
            s.plan_for = None;
            return;
        };
        let label = label.unwrap_or_default();
        let idx = self.active_idx;
        let Some(conn) = self.active_connection() else {
            let sess = &mut self.sessions[idx];
            sess.plan_sql_text = None;
            sess.plan_sql_error = Some("Not connected. Use Ctrl+O to connect.".into());
            sess.plan_result = None;
            sess.plan_for = Some(label);
            sess.set_status("No SQL text: Not connected. Use Ctrl+O to connect.".to_string());
            return;
        };
        let exec_lock = self.sessions[idx].exec_lock.clone();
        let req = self.sessions[idx].sql_req.wrapping_add(1);
        let sid;
        {
            let sess = &mut self.sessions[idx];
            sess.sql_req = req;
            sess.sql_loading = true;
            sess.plan_for = Some(label.clone());
            sess.plan_scroll = 0;
            sess.plan_hscroll = 0;
            sess.sql_scroll = 0;
            sess.plan_result = None;
            sess.plan_sql_text = None;
            sess.plan_sql_error = None;
            sid = sess.id;
        }
        let tx = self.f2sql_tx.clone();
        thread::spawn(move || {
            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let res = conn.session_sql_preview(&info).map_err(|e| e.to_string());
            let _ = tx.send(F2SqlMsg {
                sid,
                req,
                label,
                result: res,
            });
        });
    }

    /// Run EXPLAIN for the highlighted F2 row's SQL in the background.
    /// The worker fetches the FULL text on demand (`session_sql`) and then
    /// explains it, so the arrow-key preload pane can stay capped (~1KB)
    /// without truncating the explained statement. Idle rows (no SQL_ID)
    /// are a no-op.
    pub fn explain_selected(&mut self) {
        let idx = self.active_idx;
        // Idle rows record `plan_sql_error`: nothing to EXPLAIN.
        if self.sessions[idx].plan_sql_error.is_some() {
            return;
        }
        if self.sessions[idx].plan_loading {
            return;
        }
        let info = match self
            .visible_session_list()
            .get(self.sessions[idx].session_view_cursor)
            .cloned()
        {
            Some(info) => info,
            None => return,
        };
        let max_rows = self.sessions[idx].page_size;
        let Some(conn) = self.active_connection() else {
            self.sessions[idx].set_status("Not connected. Use Ctrl+O to connect.");
            return;
        };
        let exec_lock = self.sessions[idx].exec_lock.clone();
        let req = self.sessions[idx].plan_req.wrapping_add(1);
        let sid;
        {
            let sess = &mut self.sessions[idx];
            sess.plan_req = req;
            sess.plan_loading = true;
            sess.set_status("Loading full SQL + EXPLAIN…");
            sid = sess.id;
        }
        let tx = self.f2plan_tx.clone();
        thread::spawn(move || {
            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let result = conn.explain_session(&info, max_rows);
            let _ = tx.send(F2PlanMsg { sid, req, result });
        });
    }

    /// Drain finished background F2 list / SQL / EXPLAIN results.
    /// Called every frame (like `poll_result`). Stale responses are dropped.
    pub fn poll_f2(&mut self) {
        for _ in 0..16 {
            let msg = match self.f2list_rx.try_recv() {
                Ok(m) => m,
                Err(_) => break,
            };
            self.ui_dirty = true;
            let Some(sess) = self.sessions.iter_mut().find(|s| s.id == msg.sid) else {
                continue;
            };
            if sess.session_list_req != msg.req {
                continue;
            }
            sess.session_list_loading = false;
            match msg.result {
                Ok(list) => {
                    sess.session_view_error = None;
                    sess.session_list_cache = list;
                    sess.session_list_since = Some(std::time::Instant::now());
                }
                Err(err) => {
                    sess.session_view_error = Some(err);
                    sess.session_list_cache.clear();
                    sess.session_list_since = Some(std::time::Instant::now());
                    sess.session_view_cursor = 0;
                    continue;
                }
            }
        }
        // Clamp cursor after list updates (needs active session index).
        {
            let idx = self.active_idx;
            self.clamp_session_cursor(idx);
        }
        // If the list just arrived and no SQL is loaded yet, schedule it
        // (debounced: fires when the cursor settles). Guarded by `plan_for`:
        // idle rows (no SQL_ID) resolve to an error which leaves
        // `plan_sql_text` as None — without the label check we would spawn a
        // failing load on every frame and the SQL/plan panes would flicker
        // between "Loading…" states. A row is only (re)loaded when the
        // highlight points at a label we have not attempted yet (or after an
        // explicit `r`/`R`, which clears `plan_for`). Skipped while a query
        // page is loading so F2 never contends with the main result fetch.
        let need_sql = {
            let sess = &self.sessions[self.active_idx];
            if sess.mode != SessionMode::SessionView
                || sess.session_list_cache.is_empty()
                || sess.plan_sql_text.is_some()
                || sess.sql_loading
                || sess.pending_query
                || sess.paging
                || sess.sql_debounce_until.is_some()
            {
                false
            } else if sess.plan_sql_error.is_some() {
                // A recorded failure for this exact row: stay stable until
                // the cursor moves or the user retries with `r`.
                let cur_label = self
                    .visible_session_list()
                    .get(sess.session_view_cursor)
                    .map(|info| format!("{} {}", info.sid, info.username));
                cur_label.as_ref() != sess.plan_for.as_ref()
            } else {
                let cur_label = self
                    .visible_session_list()
                    .get(sess.session_view_cursor)
                    .map(|info| format!("{} {}", info.sid, info.username));
                // First load (`plan_for` None) or highlight moved to a new row.
                sess.plan_for.is_none() || cur_label.as_ref() != sess.plan_for.as_ref()
            }
        };
        if need_sql {
            self.schedule_selected_sql();
        }
        // A debounce whose deadline passed while the list was loading fires
        // now that the rows are in.
        self.fire_due_sql();
        for _ in 0..16 {
            let msg = match self.f2sql_rx.try_recv() {
                Ok(m) => m,
                Err(_) => break,
            };
            self.ui_dirty = true;
            let Some(sess) = self.sessions.iter_mut().find(|s| s.id == msg.sid) else {
                continue;
            };
            if sess.sql_req != msg.req {
                continue;
            }
            sess.sql_loading = false;
            sess.plan_for = Some(msg.label);
            sess.plan_scroll = 0;
            sess.plan_hscroll = 0;
            sess.sql_scroll = 0;
            sess.plan_result = None;
            match msg.result {
                Ok(text) => {
                    sess.plan_sql_text = Some(text);
                    sess.plan_sql_error = None;
                }
                Err(e) => {
                    sess.plan_sql_text = None;
                    sess.plan_sql_error = Some(e.clone());
                    sess.set_status(format!("No SQL text: {}", e));
                }
            }
        }
        for _ in 0..8 {
            let msg = match self.f2plan_rx.try_recv() {
                Ok(m) => m,
                Err(_) => break,
            };
            self.ui_dirty = true;
            let Some(sess) = self.sessions.iter_mut().find(|s| s.id == msg.sid) else {
                continue;
            };
            if sess.plan_req != msg.req {
                continue;
            }
            sess.plan_loading = false;
            sess.plan_result = Some(msg.result);
            sess.plan_scroll = 0;
            sess.plan_hscroll = 0;
        }
    }

    // ---------------- F12 DB explorer ----------------

    /// Open the explorer (or re-enter it). Loads the schema list on first
    /// open; later opens reuse the cache until `r` refreshes it.
    pub fn enter_db_explorer(&mut self) {
        let idx = self.active_idx;
        {
            let s = &mut self.sessions[idx];
            s.mode = SessionMode::DbExplorer;
            s.explorer_filtering = false;
        }
        if !self.sessions[idx].explorer_loaded {
            self.refresh_explorer();
        } else {
            self.clamp_explorer_cursor();
        }
    }

    /// (Re)load the top-level schema list in the background (never blocks).
    pub fn refresh_explorer(&mut self) {
        let idx = self.active_idx;
        let Some(conn) = self.active_connection() else {
            let sess = &mut self.sessions[idx];
            sess.explorer_loaded = true;
            sess.explorer_error =
                Some("Not connected. Use Ctrl+O to connect.".into());
            return;
        };
        let exec_lock = self.sessions[idx].exec_lock.clone();
        let sid = self.sessions[idx].id;
        self.sessions[idx].explorer_struct_pending += 1;
        // Mark loaded so the tree renders a loading state instead of empty.
        self.sessions[idx].explorer_loaded = true;
        let tx = self.cat_tx.clone();
        thread::spawn(move || {
            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let result = conn.list_schemas().map_err(|e| e.to_string());
            let _ = tx.send(CatMsg::Schemas { sid, result });
        });
    }

    /// Refresh the node under the cursor (schema groups, group objects or
    /// object columns/detail), or the whole tree when sitting on nothing.
    pub fn refresh_explorer_node(&mut self) {
        let rows = self.explorer_visible_rows();
        let cur = self.sessions[self.active_idx].explorer_cursor;
        let Some(row) = rows.get(cur).cloned() else {
            self.refresh_explorer();
            return;
        };
        match row {
            ExplorerRow::Schema { idx } => {
                self.sessions[self.active_idx].explorer_schemas[idx].groups = None;
                self.sessions[self.active_idx].explorer_schemas[idx].load_error = None;
                self.sessions[self.active_idx].explorer_schemas[idx].expanded = true;
                self.load_schema_groups(idx);
            }
            ExplorerRow::Group { sidx, gidx } => {
                if let Some(g) = self.sessions[self.active_idx]
                    .explorer_schemas
                    .get_mut(sidx)
                    .and_then(|s| s.groups.as_mut())
                    .and_then(|g| g.get_mut(gidx))
                {
                    g.objects = None;
                    g.load_error = None;
                    g.expanded = true;
                }
                self.load_group_objects(sidx, gidx);
            }
            ExplorerRow::Table { sidx, gidx, tidx } => {
                self.reload_object_detail(sidx, gidx, tidx, true);
            }
            ExplorerRow::Column {
                sidx, gidx, tidx, ..
            } => {
                if let Some(t) = self.object_mut(sidx, gidx, tidx) {
                    t.columns = None;
                    t.load_error = None;
                    t.expanded = true;
                }
                self.load_table_columns(sidx, gidx, tidx);
            }
        }
        self.clamp_explorer_cursor();
    }

    /// Mutable access to one object node.
    fn object_mut(&mut self, sidx: usize, gidx: usize, tidx: usize) -> Option<&mut ExplorerTable> {
        self.sessions[self.active_idx]
            .explorer_schemas
            .get_mut(sidx)?
            .groups
            .as_mut()?
            .get_mut(gidx)?
            .objects
            .as_mut()?
            .get_mut(tidx)
    }

    /// (Re)load structure + detail of one object. `structure` also reloads
    /// the column list (used by `r`); cursor movement only triggers detail.
    fn reload_object_detail(&mut self, sidx: usize, gidx: usize, tidx: usize, structure: bool) {
        let (expandable, has_prev, has_ddl) = match self.sessions[self.active_idx]
            .explorer_schemas
            .get(sidx)
            .and_then(|s| s.groups.as_ref())
            .and_then(|g| g.get(gidx))
            .and_then(|g| g.objects.as_ref())
            .and_then(|o| o.get(tidx))
        {
            Some(t) => (t.is_expandable(), t.has_preview(), t.has_ddl()),
            None => return,
        };
        if structure {
            if let Some(t) = self.object_mut(sidx, gidx, tidx) {
                if expandable {
                    t.columns = None;
                    t.load_error = None;
                    t.expanded = true;
                }
                t.preview = None;
                t.ddl = None;
                t.ddl_error = None;
            }
            if expandable {
                self.load_table_columns(sidx, gidx, tidx);
            }
        }
        if has_prev {
            self.request_preview(sidx, gidx, tidx);
        }
        if has_ddl {
            self.request_ddl(sidx, gidx, tidx);
        }
    }

    /// Load the type-group folders of one schema in the background.
    fn load_schema_groups(&mut self, sidx: usize) {
        let schema = match self.sessions[self.active_idx].explorer_schemas.get(sidx) {
            Some(s) => s.name.clone(),
            None => return,
        };
        let Some(conn) = self.active_connection() else {
            return;
        };
        let exec_lock = self.sessions[self.active_idx].exec_lock.clone();
        let sid = self.sessions[self.active_idx].id;
        self.sessions[self.active_idx].explorer_struct_pending += 1;
        let tx = self.cat_tx.clone();
        thread::spawn(move || {
            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let result = conn
                .list_object_groups(&schema)
                .map_err(|e| e.to_string());
            let _ = tx.send(CatMsg::Groups {
                sid,
                schema,
                result,
            });
        });
    }

    /// Load the objects of one type-group folder in the background.
    fn load_group_objects(&mut self, sidx: usize, gidx: usize) {
        let (schema, key) = match self.sessions[self.active_idx]
            .explorer_schemas
            .get(sidx)
            .and_then(|s| s.groups.as_ref())
            .and_then(|g| g.get(gidx))
        {
            Some(g) => (
                self.sessions[self.active_idx].explorer_schemas[sidx]
                    .name
                    .clone(),
                g.key.clone(),
            ),
            None => return,
        };
        let Some(conn) = self.active_connection() else {
            return;
        };
        let exec_lock = self.sessions[self.active_idx].exec_lock.clone();
        let sid = self.sessions[self.active_idx].id;
        self.sessions[self.active_idx].explorer_struct_pending += 1;
        let tx = self.cat_tx.clone();
        thread::spawn(move || {
            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let result = conn
                .list_objects(&schema, &key)
                .map_err(|e| e.to_string());
            let _ = tx.send(CatMsg::Objects {
                sid,
                schema,
                group: key,
                result,
            });
        });
    }

    fn load_table_columns(&mut self, sidx: usize, gidx: usize, tidx: usize) {
        let (schema, name, kind) = match self.sessions[self.active_idx]
            .explorer_schemas
            .get(sidx)
            .and_then(|s| s.groups.as_ref())
            .and_then(|g| g.get(gidx))
            .and_then(|g| g.objects.as_ref())
            .and_then(|o| o.get(tidx))
        {
            Some(t) => (
                self.sessions[self.active_idx].explorer_schemas[sidx]
                    .name
                    .clone(),
                t.name.clone(),
                t.kind.clone(),
            ),
            None => return,
        };
        let Some(conn) = self.active_connection() else {
            return;
        };
        let exec_lock = self.sessions[self.active_idx].exec_lock.clone();
        let sid = self.sessions[self.active_idx].id;
        self.sessions[self.active_idx].explorer_struct_pending += 1;
        let tx = self.cat_tx.clone();
        thread::spawn(move || {
            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            let result = conn
                .list_columns(&schema, &name, &kind)
                .map_err(|e| e.to_string());
            let _ = tx.send(CatMsg::Columns {
                sid,
                schema,
                name,
                kind,
                result,
            });
        });
    }

    /// Drain finished background explorer structure loads. Called every frame.
    /// Results are applied by name so concurrent expansions stay correct.
    pub fn poll_cat(&mut self) {
        for _ in 0..16 {
            let msg = match self.cat_rx.try_recv() {
                Ok(m) => m,
                Err(_) => break,
            };
            self.ui_dirty = true;
            match msg {
                CatMsg::Schemas { sid, result } => {
                    let Some(sess) = self.sessions.iter_mut().find(|s| s.id == sid) else {
                        continue;
                    };
                    sess.explorer_struct_pending =
                        sess.explorer_struct_pending.saturating_sub(1);
                    match result {
                        Ok(names) => {
                            let prev = std::mem::take(&mut sess.explorer_schemas);
                            sess.explorer_schemas = names
                                .into_iter()
                                .map(|n| {
                                    let p = prev.iter().find(|p| p.name == n);
                                    ExplorerSchema {
                                        name: n,
                                        expanded: p.map(|p| p.expanded).unwrap_or(false),
                                        groups: p.and_then(|p| p.groups.clone()),
                                        load_error: None,
                                    }
                                })
                                .collect();
                            sess.explorer_loaded = true;
                            sess.explorer_error = None;
                            if sess.explorer_schemas.is_empty() {
                                sess.explorer_error = Some(
                                    "No schemas found (or no dictionary access).".into(),
                                );
                            }
                        }
                        Err(e) => {
                            sess.explorer_loaded = true;
                            sess.explorer_error = Some(explorer_error_hint(&e));
                        }
                    }
                }
                CatMsg::Groups { sid, schema, result } => {
                    let Some(sess) = self.sessions.iter_mut().find(|s| s.id == sid) else {
                        continue;
                    };
                    sess.explorer_struct_pending =
                        sess.explorer_struct_pending.saturating_sub(1);
                    let Some(entry) = sess
                        .explorer_schemas
                        .iter_mut()
                        .find(|s| s.name == schema)
                    else {
                        continue;
                    };
                    match result {
                        Ok(mut groups) => {
                            groups.sort_by(|a, b| {
                                explorer_group_order(&a.0)
                                    .cmp(&explorer_group_order(&b.0))
                                    .then(a.0.cmp(&b.0))
                            });
                            let prev = entry.groups.take().unwrap_or_default();
                            entry.groups = Some(
                                groups
                                    .into_iter()
                                    .map(|(key, count)| {
                                        let mut g = prev
                                            .iter()
                                            .find(|p| p.key == key)
                                            .cloned()
                                            .unwrap_or_else(|| ExplorerGroup::new(key, count));
                                        g.count = count;
                                        g.load_error = None;
                                        g
                                    })
                                    .collect(),
                            );
                            entry.load_error = None;
                            if entry.groups.as_ref().map(|g| g.is_empty()).unwrap_or(true) {
                                entry.load_error =
                                    Some(format!("Schema '{}' has no visible objects.", schema));
                            }
                        }
                        Err(e) => {
                            entry.groups = Some(Vec::new());
                            entry.load_error = Some(explorer_error_hint(&e));
                        }
                    }
                }
                CatMsg::Objects {
                    sid,
                    schema,
                    group,
                    result,
                } => {
                    let Some(sess) = self.sessions.iter_mut().find(|s| s.id == sid) else {
                        continue;
                    };
                    sess.explorer_struct_pending =
                        sess.explorer_struct_pending.saturating_sub(1);
                    let entry = sess
                        .explorer_schemas
                        .iter_mut()
                        .find(|s| s.name == schema)
                        .and_then(|s| s.groups.as_mut())
                        .and_then(|gs| gs.iter_mut().find(|g| g.key == group));
                    let Some(entry) = entry else { continue };
                    match result {
                        Ok(items) => {
                            let prev = entry.objects.take().unwrap_or_default();
                            entry.objects = Some(
                                items
                                    .into_iter()
                                    .take(2500)
                                    .map(|(name, kind)| {
                                        let mut t = prev
                                            .iter()
                                            .find(|p| p.name == name && p.kind == kind)
                                            .cloned()
                                            .unwrap_or_else(|| {
                                                ExplorerTable::new(name, kind)
                                            });
                                        t.load_error = None;
                                        t
                                    })
                                    .collect(),
                            );
                            entry.load_error = None;
                            if entry.objects.as_ref().map(|o| o.is_empty()).unwrap_or(true) {
                                entry.load_error = Some(format!(
                                    "No {} in schema '{}'.",
                                    explorer_group_label(&group).to_lowercase(),
                                    schema
                                ));
                            }
                        }
                        Err(e) => {
                            entry.objects = Some(Vec::new());
                            entry.load_error = Some(explorer_error_hint(&e));
                        }
                    }
                }
                CatMsg::Columns {
                    sid,
                    schema,
                    name,
                    kind: _,
                    result,
                } => {
                    let Some(sess) = self.sessions.iter_mut().find(|s| s.id == sid) else {
                        continue;
                    };
                    sess.explorer_struct_pending =
                        sess.explorer_struct_pending.saturating_sub(1);
                    let entry = sess
                        .explorer_schemas
                        .iter_mut()
                        .find(|s| s.name == schema)
                        .and_then(|s| s.groups.as_mut())
                        .and_then(|gs| {
                            gs.iter_mut().find_map(|g| {
                                g.objects.as_mut()?.iter_mut().find(|o| o.name == name)
                            })
                        });
                    let Some(entry) = entry else { continue };
                    match result {
                        Ok(cols) => {
                            entry.columns = Some(cols);
                            entry.load_error = None;
                        }
                        Err(e) => {
                            entry.columns = Some(Vec::new());
                            entry.load_error = Some(explorer_error_hint(&e));
                        }
                    }
                }
            }
        }
        let idx = self.active_idx;
        self.clamp_explorer_cursor();
        let _ = idx;
    }

    /// Flat visible rows in tree order, honoring expansion + text filter.
    /// Pure (no DB access) so it is safe to call every frame.
    pub fn explorer_visible_rows(&self) -> Vec<ExplorerRow> {
        let sess = &self.sessions[self.active_idx];
        let mut rows = Vec::new();
        for (sidx, schema) in sess.explorer_schemas.iter().enumerate() {
            rows.push(ExplorerRow::Schema { idx: sidx });
            if !schema.expanded {
                continue;
            }
            if let Some(groups) = schema.groups.as_ref() {
                for (gidx, group) in groups.iter().enumerate() {
                    rows.push(ExplorerRow::Group { sidx, gidx });
                    if !group.expanded {
                        continue;
                    }
                    if let Some(objects) = group.objects.as_ref() {
                        for (tidx, table) in objects.iter().enumerate() {
                            rows.push(ExplorerRow::Table { sidx, gidx, tidx });
                            if !table.expanded {
                                continue;
                            }
                            if let Some(cols) = table.columns.as_ref() {
                                for cidx in 0..cols.len() {
                                    rows.push(ExplorerRow::Column {
                                        sidx,
                                        gidx,
                                        tidx,
                                        cidx,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        let filter = sess.explorer_filter.trim().to_lowercase();
        if filter.is_empty() {
            return rows;
        }
        // Keep matching rows plus their ancestors in O(N) using tracked
        // parent indices (rows are emitted in pre-order tree sequence).
        let mut keep = vec![false; rows.len()];
        let mut cur_schema: Option<usize> = None;
        let mut cur_group: Option<usize> = None;
        let mut cur_table: Option<usize> = None;
        for (i, row) in rows.iter().enumerate() {
            match row {
                ExplorerRow::Schema { .. } => {
                    cur_schema = Some(i);
                    cur_group = None;
                    cur_table = None;
                }
                ExplorerRow::Group { .. } => {
                    cur_group = Some(i);
                    cur_table = None;
                }
                ExplorerRow::Table { .. } => {
                    cur_table = Some(i);
                }
                ExplorerRow::Column { .. } => {}
            }
            let label = explorer_row_label(sess, row);
            if label.to_lowercase().contains(&filter) {
                keep[i] = true;
                if let Some(si) = cur_schema {
                    keep[si] = true;
                }
                if matches!(row, ExplorerRow::Table { .. } | ExplorerRow::Column { .. }) {
                    if let Some(gi) = cur_group {
                        keep[gi] = true;
                    }
                }
                if matches!(row, ExplorerRow::Column { .. }) {
                    if let Some(ti) = cur_table {
                        keep[ti] = true;
                    }
                }
            }
        }
        rows.into_iter()
            .enumerate()
            .filter(|(i, _)| keep[*i])
            .map(|(_, r)| r)
            .collect()
    }

    fn clamp_explorer_cursor(&mut self) {
        let len = self.explorer_visible_rows().len();
        let sess = &mut self.sessions[self.active_idx];
        if len == 0 {
            sess.explorer_cursor = 0;
            sess.explorer_scroll = 0;
            return;
        }
        sess.explorer_cursor = sess.explorer_cursor.min(len - 1);
    }

    /// Search label for one explorer row (same text as the filter uses).
    pub fn explorer_row_search_label(&self, row: &ExplorerRow) -> String {
        let sess = &self.sessions[self.active_idx];
        explorer_row_label(sess, row)
    }

    /// Move the highlight; auto-scrolls handled at render time.
    pub fn move_explorer_cursor(&mut self, delta: isize) {        let len = self.explorer_visible_rows().len() as isize;
        if len == 0 {
            return;
        }
        let cur = self.sessions[self.active_idx].explorer_cursor as isize;
        let next = cur.saturating_add(delta).clamp(0, len - 1) as usize;
        if next == self.sessions[self.active_idx].explorer_cursor {
            return;
        }
        self.sessions[self.active_idx].explorer_cursor = next;
        self.sessions[self.active_idx].explorer_detail_scroll = 0;
        self.sessions[self.active_idx].explorer_detail_col_scroll = 0;
        // Debounce detail loads (200ms) and bump latest_seq so scrolling past
        // many tables skips intermediate WAN preview/DDL queries.
        self.sessions[self.active_idx]
            .explorer_latest_seq
            .fetch_add(1, Ordering::SeqCst);
        self.sessions[self.active_idx].explorer_debounce_until =
            Some(std::time::Instant::now() + std::time::Duration::from_millis(200));
    }

    /// Shared read access to one object node.
    fn object_ref(&self, sidx: usize, gidx: usize, tidx: usize) -> Option<&ExplorerTable> {
        self.sessions[self.active_idx]
            .explorer_schemas
            .get(sidx)?
            .groups
            .as_ref()?
            .get(gidx)?
            .objects
            .as_ref()?
            .get(tidx)
    }

    /// Expand/collapse the row under the cursor, lazy-loading on first open.
    /// Non-expandable leaves (procedures/…) load their DDL instead.
    /// Returns true when the cursor sits on an expandable node.
    pub fn toggle_explorer_cursor(&mut self) -> bool {
        let rows = self.explorer_visible_rows();
        let cur = self.sessions[self.active_idx].explorer_cursor;
        let Some(row) = rows.get(cur).cloned() else {
            return false;
        };
        // Non-expandable leaves never expand — load their DDL instead.
        if let ExplorerRow::Table { sidx, gidx, tidx } = &row {
            let expandable = self
                .object_ref(*sidx, *gidx, *tidx)
                .map(|t| t.is_expandable())
                .unwrap_or(false);
            if !expandable {
                self.maybe_load_detail_for_cursor();
                return false;
            }
        }
        match row {
            ExplorerRow::Schema { idx } => {
                let expanded = self.sessions[self.active_idx].explorer_schemas[idx].expanded;
                if expanded {
                    self.sessions[self.active_idx].explorer_schemas[idx].expanded = false;
                } else {
                    let needs_load = self.sessions[self.active_idx].explorer_schemas[idx]
                        .groups
                        .is_none();
                    self.sessions[self.active_idx].explorer_schemas[idx].expanded = true;
                    if needs_load {
                        self.load_schema_groups(idx);
                    }
                }
                self.clamp_explorer_cursor();
                true
            }
            ExplorerRow::Group { sidx, gidx } => {
                let expanded = self.sessions[self.active_idx].explorer_schemas[sidx]
                    .groups
                    .as_ref()
                    .and_then(|g| g.get(gidx))
                    .map(|g| g.expanded)
                    .unwrap_or(false);
                if expanded {
                    if let Some(g) = self.sessions[self.active_idx].explorer_schemas[sidx]
                        .groups
                        .as_mut()
                        .and_then(|g| g.get_mut(gidx))
                    {
                        g.expanded = false;
                    }
                } else {
                    let needs_load = self.sessions[self.active_idx].explorer_schemas[sidx]
                        .groups
                        .as_ref()
                        .and_then(|g| g.get(gidx))
                        .map(|g| g.objects.is_none())
                        .unwrap_or(false);
                    if let Some(g) = self.sessions[self.active_idx].explorer_schemas[sidx]
                        .groups
                        .as_mut()
                        .and_then(|g| g.get_mut(gidx))
                    {
                        g.expanded = true;
                    }
                    if needs_load {
                        self.load_group_objects(sidx, gidx);
                    }
                }
                self.clamp_explorer_cursor();
                true
            }
            ExplorerRow::Table { sidx, gidx, tidx } => {
                let expanded = self
                    .object_ref(sidx, gidx, tidx)
                    .map(|t| t.expanded)
                    .unwrap_or(false);
                if expanded {
                    if let Some(t) = self.object_mut(sidx, gidx, tidx) {
                        t.expanded = false;
                    }
                } else {
                    let needs_load = self
                        .object_ref(sidx, gidx, tidx)
                        .map(|t| t.columns.is_none())
                        .unwrap_or(false);
                    if let Some(t) = self.object_mut(sidx, gidx, tidx) {
                        t.expanded = true;
                    }
                    if needs_load {
                        self.load_table_columns(sidx, gidx, tidx);
                    }
                }
                self.clamp_explorer_cursor();
                self.maybe_load_detail_for_cursor();
                true
            }
            ExplorerRow::Column { .. } => {
                self.maybe_load_detail_for_cursor();
                false
            }
        }
    }

    /// Collapse the row under the cursor (or jump to its parent).
    pub fn collapse_explorer_cursor(&mut self) {
        let rows = self.explorer_visible_rows();
        let cur = self.sessions[self.active_idx].explorer_cursor;
        let Some(row) = rows.get(cur).cloned() else {
            return;
        };
        match row {
            ExplorerRow::Schema { idx } => {
                self.sessions[self.active_idx].explorer_schemas[idx].expanded = false;
            }
            ExplorerRow::Group { sidx, gidx } => {
                let expanded = self.sessions[self.active_idx].explorer_schemas[sidx]
                    .groups
                    .as_ref()
                    .and_then(|g| g.get(gidx))
                    .map(|g| g.expanded)
                    .unwrap_or(false);
                if expanded {
                    if let Some(g) = self.sessions[self.active_idx].explorer_schemas[sidx]
                        .groups
                        .as_mut()
                        .and_then(|g| g.get_mut(gidx))
                    {
                        g.expanded = false;
                    }
                } else if let Some(pos) = rows[..cur]
                    .iter()
                    .rposition(|r| matches!(r, ExplorerRow::Schema { idx } if *idx == sidx))
                {
                    self.sessions[self.active_idx].explorer_cursor = pos;
                }
            }
            ExplorerRow::Table { sidx, gidx, tidx } => {
                let expanded = self
                    .object_ref(sidx, gidx, tidx)
                    .map(|t| t.expanded)
                    .unwrap_or(false);
                if expanded {
                    if let Some(t) = self.object_mut(sidx, gidx, tidx) {
                        t.expanded = false;
                    }
                } else if let Some(pos) = rows[..cur].iter().rposition(|r| {
                    matches!(r, ExplorerRow::Group { sidx: ps, gidx: pg }
                        if *ps == sidx && *pg == gidx)
                }) {
                    self.sessions[self.active_idx].explorer_cursor = pos;
                }
            }
            ExplorerRow::Column {
                sidx, gidx, tidx, ..
            } => {
                if let Some(pos) = rows[..cur].iter().rposition(|r| {
                    matches!(r, ExplorerRow::Table { sidx: ps, gidx: pg, tidx: pt }
                        if *ps == sidx && *pg == gidx && *pt == tidx)
                }) {
                    self.sessions[self.active_idx].explorer_cursor = pos;
                }
            }
        }
        self.clamp_explorer_cursor();
    }

    /// Mouse support: select a visible row WITHOUT toggling expansion
    /// (used to distinguish single-click select from arrow/double-click).
    pub fn explorer_select(&mut self, visible_idx: usize) {
        let len = self.explorer_visible_rows().len();
        if len == 0 {
            return;
        }
        self.sessions[self.active_idx].explorer_cursor = visible_idx.min(len - 1);
        self.sessions[self.active_idx].explorer_detail_scroll = 0;
        self.sessions[self.active_idx].explorer_detail_col_scroll = 0;
        self.maybe_load_detail_for_cursor();
    }

    /// (sidx, gidx, tidx) of the object under the cursor (tables/views, or
    /// a column's parent table). None on folders, schemas and empty trees.
    fn cursor_object_idx(&self) -> Option<(usize, usize, usize)> {
        let rows = self.explorer_visible_rows();
        match rows
            .get(self.sessions[self.active_idx].explorer_cursor)?
            .clone()
        {
            ExplorerRow::Table { sidx, gidx, tidx } => Some((sidx, gidx, tidx)),
            ExplorerRow::Column {
                sidx, gidx, tidx, ..
            } => Some((sidx, gidx, tidx)),
            _ => None,
        }
    }

    /// Build `SELECT * FROM schema.table` for the row under the cursor
    /// (row-bearing objects, or a column's parent) and put it into the
    /// editor. Returns None for folders, code, indexes and Oracle sequences.
    pub fn explorer_sql_for_cursor(&mut self) -> Option<String> {
        let (sidx, gidx, tidx) = self.cursor_object_idx()?;
        let sess = &self.sessions[self.active_idx];
        let schema = sess.explorer_schemas.get(sidx)?.name.clone();
        let obj = self.object_ref(sidx, gidx, tidx)?;
        let table = obj.name.clone();
        let db_type = self.active_db_type();
        // Only row-bearing relations (and PG sequences) make a SELECT.
        match (db_type, obj.kind.as_str()) {
            (DbType::Oracle, "TABLE" | "VIEW" | "MVIEW" | "FOREIGN TABLE") => Some(format!(
                "SELECT * FROM {}.{};",
                crate::db::connection::ora_ident(&schema),
                crate::db::connection::ora_ident(&table)
            )),
            (DbType::Postgres, "TABLE" | "VIEW" | "MVIEW" | "FOREIGN TABLE" | "SEQUENCE") => {
                Some(format!(
                    "SELECT * FROM {}.{};",
                    pg_quote_ident(&schema),
                    pg_quote_ident(&table)
                ))
            }
            _ => None,
        }
    }

    /// Rows fetched per preview page in the explorer detail pane. Scrolling
    /// to the end (or `Ctrl+F`) appends another page.
    pub const EXPLORER_PREVIEW_LIMIT: usize = 20;

    /// Base preview query for one object (no LIMIT/OFFSET — paging is applied
    /// by `execute_query_paged`), or None when it has no row preview
    /// (indexes; Oracle sequences use a properties query instead — see the
    /// SEQUENCE arm). Pure and unit-tested.
    ///
    /// When the explorer already knows the columns, pass them: the query
    /// projects an explicit column list and truncates CLOB/TEXT payloads to
    /// 1k per value instead of pulling full LOBs over the wire. `None`
    /// falls back to `SELECT *` (first visit, columns not loaded yet).
    fn explorer_preview_sql_diet(
        db_type: DbType,
        schema: &str,
        name: &str,
        kind: &str,
        columns: Option<&[ColumnInfo]>,
    ) -> Option<String> {
        match kind {
            "TABLE" | "VIEW" | "MVIEW" | "FOREIGN TABLE" => Some(match db_type {
                DbType::Oracle => crate::db::connection::oracle_preview_select(
                    schema, name, columns,
                ),
                DbType::Postgres => {
                    crate::db::postgres::pg_preview_select(schema, name, columns)
                }
            }),
            // Sequences have no table data: show live properties instead.
            // (NEXTVAL would advance the sequence — never preview that way.)
            "SEQUENCE" => Some(match db_type {
                DbType::Oracle => format!(
                    "SELECT LAST_NUMBER, MIN_VALUE, MAX_VALUE, INCREMENT_BY, \
                     CYCLE_FLAG, CACHE_SIZE FROM ALL_SEQUENCES \
                     WHERE SEQUENCE_OWNER = '{}' AND SEQUENCE_NAME = '{}'",
                    schema.replace('\'', "''"),
                    name.replace('\'', "''")
                ),
                // Postgres sequences expose one row via the sequence relation;
                // the diet still applies once columns are known.
                DbType::Postgres => {
                    crate::db::postgres::pg_preview_select(schema, name, columns)
                }
            }),
            _ => None,
        }
    }

    /// Kick off the background load matching the cursor: a 20-row preview
    /// for row-bearing objects, DDL/source for the rest. Cached results are
    /// reused; at most one flight per object.
    pub fn maybe_load_detail_for_cursor(&mut self) {
        let Some((sidx, gidx, tidx)) = self.cursor_object_idx() else {
            return;
        };
        let Some(obj) = self.object_ref(sidx, gidx, tidx) else {
            return;
        };
        let (has_prev, has_ddl) = (obj.has_preview(), obj.has_ddl());
        if has_prev {
            self.request_preview(sidx, gidx, tidx);
        }
        if has_ddl {
            self.request_ddl(sidx, gidx, tidx);
        }
    }

    /// Force a reload of the preview/DDL under the cursor (`d` key).
    pub fn reload_explorer_detail(&mut self) {
        let Some((sidx, gidx, tidx)) = self.cursor_object_idx() else {
            return;
        };
        if let Some(t) = self.object_mut(sidx, gidx, tidx) {
            t.preview = None;
            t.preview_loading = false;
            t.preview_error = None;
            t.ddl = None;
            t.ddl_error = None;
        }
        self.maybe_load_detail_for_cursor();
    }

    fn request_preview(&mut self, sidx: usize, gidx: usize, tidx: usize) {
        let obj = match self.object_ref(sidx, gidx, tidx) {
            Some(o) => o,
            None => return,
        };
        if obj.preview.is_some() || obj.preview_loading {
            return;
        }
        self.start_preview_page(sidx, gidx, tidx, 0);
    }

    /// Fetch the next page for the preview under the cursor. Used by an
    /// explicit `Ctrl+F`; scrolling uses [`Self::maybe_fetch_explorer_preview_page`].
    pub fn fetch_explorer_preview_page(&mut self) {
        let Some((sidx, gidx, tidx)) = self.cursor_object_idx() else {
            return;
        };
        let offset = {
            let obj = match self.object_ref(sidx, gidx, tidx) {
                Some(o) => o,
                None => return,
            };
            if obj.preview_loading {
                return;
            }
            match obj.preview.as_ref() {
                Some(p) if !p.is_error && p.truncated => p.page_offset + p.rows.len(),
                Some(_) => {
                    self.sessions[self.active_idx].set_status("No more rows to fetch");
                    return;
                }
                None => 0,
            }
        };
        self.start_preview_page(sidx, gidx, tidx, offset);
    }

    /// Auto-paging hook for the explorer detail pane: once the user scrolls
    /// into the last few loaded rows, append the next page in the background.
    pub fn maybe_fetch_explorer_preview_page(&mut self) {
        let Some((sidx, gidx, tidx)) = self.cursor_object_idx() else {
            return;
        };
        let (truncated, loading, loaded, failed) = {
            let obj = match self.object_ref(sidx, gidx, tidx) {
                Some(o) => o,
                None => return,
            };
            let Some(p) = obj.preview.as_ref() else {
                return;
            };
            (
                !p.is_error && p.truncated,
                obj.preview_loading,
                p.rows.len(),
                obj.preview_error.is_some(),
            )
        };
        if loading || !truncated || failed {
            return;
        }
        let scroll = self.sessions[self.active_idx].explorer_detail_scroll;
        if scroll + 10 < loaded {
            return;
        }
        if self.max_rows > 0 && loaded >= self.max_rows {
            self.sessions[self.active_idx]
                .set_status(format!("Reached max_rows limit ({})", self.max_rows));
            if let Some(obj) = self.object_mut(sidx, gidx, tidx) {
                if let Some(p) = obj.preview.as_mut() {
                    p.truncated = false;
                }
            }
            return;
        }
        let offset = {
            let Some(obj) = self.object_ref(sidx, gidx, tidx) else {
                return;
            };
            obj.preview
                .as_ref()
                .map(|p| p.page_offset + p.rows.len())
                .unwrap_or(0)
        };
        self.start_preview_page(sidx, gidx, tidx, offset);
    }

    /// Shared loader for the first and subsequent preview pages.
    fn start_preview_page(&mut self, sidx: usize, gidx: usize, tidx: usize, offset: usize) {
        let obj = match self.object_ref(sidx, gidx, tidx) {
            Some(o) => o.clone(),
            None => return,
        };
        let db_type = self.active_db_type();
        let schema = match self.sessions[self.active_idx].explorer_schemas.get(sidx) {
            Some(s) => s.name.clone(),
            None => return,
        };
        // Diet: when the column list is already cached (loaded alongside the
        // tree node), project explicit columns and truncate CLOB/TEXT
        // payloads to 1k per value instead of SELECT *-ing full LOBs.
        // First visit (no columns yet) falls back to SELECT * for the page.
        let sql = match Self::explorer_preview_sql_diet(
            db_type,
            &schema,
            &obj.name,
            &obj.kind,
            obj.columns.as_deref(),
        ) {
            Some(s) => s,
            None => return,
        };
        let req = {
            let entry = match self.object_mut(sidx, gidx, tidx) {
                Some(e) => e,
                None => return,
            };
            if entry.preview_loading {
                return;
            }
            entry.preview_req = entry.preview_req.wrapping_add(1);
            entry.preview_loading = true;
            entry.preview_error = None;
            entry.preview_req
        };
        let sid = self.sessions[self.active_idx].id;
        let (name, kind) = (obj.name.clone(), obj.kind.clone());
        let conn = self.active_connection();
        let exec_lock = self.sessions[self.active_idx].exec_lock.clone();
        let latest_seq = self.sessions[self.active_idx].explorer_latest_seq.clone();
        let my_seq = latest_seq.load(Ordering::SeqCst);
        let tx = self.explorer_tx.clone();
        thread::spawn(move || {
            let result = match conn {
                Some(c) => {
                    // Serialize with editor queries on the same connection.
                    let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if offset == 0 && latest_seq.load(Ordering::SeqCst) != my_seq {
                        let _ = tx.send(ExplorerMsg::Skipped {
                            sid,
                            schema,
                            name,
                            kind,
                            req: Some(req),
                        });
                        return;
                    }
                    c.execute_query_paged(&sql, offset, Self::EXPLORER_PREVIEW_LIMIT)
                }
                None => QueryRow::error(
                    "Not connected. Use Ctrl+O to connect.".into(),
                    0,
                    offset,
                    Self::EXPLORER_PREVIEW_LIMIT,
                ),
            };
            let _ = tx.send(ExplorerMsg::Preview {
                sid,
                schema,
                table: name,
                kind,
                req,
                result,
            });
        });
    }

    /// Load DDL/source for one explorer object in the background.
    /// Stale-while-revalidate cache: an already-loaded `ddl` is never
    /// refetched on cursor movement (only `d` / reload clears it), so
    /// revisiting an object costs zero round trips.
    fn request_ddl(&mut self, sidx: usize, gidx: usize, tidx: usize) {
        let obj = match self.object_ref(sidx, gidx, tidx) {
            Some(o) => o.clone(),
            None => return,
        };
        if !obj.has_ddl() {
            return;
        }
        let sess = &mut self.sessions[self.active_idx];
        let schema = match sess.explorer_schemas.get(sidx) {
            Some(s) => s.name.clone(),
            None => return,
        };
        let entry = match self.object_mut(sidx, gidx, tidx) {
            Some(e) => e,
            None => return,
        };
        if entry.ddl.is_some() || entry.ddl_loading {
            return;
        }
        entry.ddl_loading = true;
        entry.ddl_error = None;
        let sid = self.sessions[self.active_idx].id;
        let (name, kind) = (obj.name.clone(), obj.kind.clone());
        let conn = self.active_connection();
        let exec_lock = self.sessions[self.active_idx].exec_lock.clone();
        let latest_seq = self.sessions[self.active_idx].explorer_latest_seq.clone();
        let my_seq = latest_seq.load(Ordering::SeqCst);
        let tx = self.explorer_tx.clone();
        thread::spawn(move || {
            let result = match conn {
                Some(c) => {
                    let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if latest_seq.load(Ordering::SeqCst) != my_seq {
                        let _ = tx.send(ExplorerMsg::Skipped {
                            sid,
                            schema,
                            name,
                            kind,
                            req: None,
                        });
                        return;
                    }
                    c.object_ddl(&schema, &name, &kind)
                        // {:#} keeps the whole cause chain, not just the top line.
                        .map_err(|e| format!("{:#}", e))
                }
                None => Err("Not connected. Use Ctrl+O to connect.".into()),
            };
            let _ = tx.send(ExplorerMsg::Ddl {
                sid,
                schema,
                name,
                kind,
                result,
            });
        });
    }

    /// Mutable access to a cached object by (session id, schema, name,
    /// kind). Names alone don't identify objects — a table and a function
    /// may share one.
    fn find_cached_object<'a>(
        sessions: &'a mut [Session],
        sid: usize,
        schema: &str,
        name: &str,
        kind: &str,
    ) -> Option<&'a mut ExplorerTable> {
        let sess = sessions.iter_mut().find(|s| s.id == sid)?;
        for s in sess
            .explorer_schemas
            .iter_mut()
            .filter(|s| s.name == schema)
        {
            let Some(groups) = s.groups.as_mut() else {
                continue;
            };
            for g in groups.iter_mut() {
                let Some(objs) = g.objects.as_mut() else {
                    continue;
                };
                if let Some(e) = objs.iter_mut().find(|o| o.name == name && o.kind == kind) {
                    return Some(e);
                }
            }
        }
        None
    }

    /// Drain finished background preview/DDL loads into the tree cache.
    /// Called every frame (like `poll_result`).
    pub fn poll_explorer(&mut self) {
        // Fire any settled F12 cursor-move debounce.
        let due = matches!(
            self.sessions[self.active_idx].explorer_debounce_until,
            Some(t) if t <= std::time::Instant::now()
        );
        if due {
            self.sessions[self.active_idx].explorer_debounce_until = None;
            if self.sessions[self.active_idx].mode == SessionMode::DbExplorer {
                self.ui_dirty = true;
                self.maybe_load_detail_for_cursor();
            }
        }
        for _ in 0..16 {
            let msg = match self.explorer_rx.try_recv() {
                Ok(m) => m,
                Err(_) => break,
            };
            self.ui_dirty = true;
            match msg {
                ExplorerMsg::Preview {
                    sid,
                    schema,
                    table,
                    kind,
                    req,
                    result,
                } => {
                    if let Some(e) =
                        Self::find_cached_object(&mut self.sessions, sid, &schema, &table, &kind)
                    {
                        if e.preview_req != req {
                            // A newer request (reload/next page) superseded this
                            // one; leave its loading flag alone.
                            continue;
                        }
                        let expected = e.preview.as_ref().map(|p| p.page_offset + p.rows.len());
                        if result.page_offset == 0 {
                            // First page (or a reload): replace the preview.
                            e.preview_error = None;
                            e.preview = Some(result);
                            e.preview_loading = false;
                        } else if expected != Some(result.page_offset) {
                            // Stale continuation (object was reloaded while the
                            // request was in flight). Leave the in-flight flags
                            // alone so the newer load can finish.
                        } else if result.is_error {
                            let msg = result
                                .error_msg
                                .as_deref()
                                .unwrap_or("Failed to load more rows");
                            e.preview_error = Some(explorer_error_hint(msg));
                            e.preview_loading = false;
                        } else if let Some(p) = e.preview.as_mut() {
                            p.rows.extend(result.rows);
                            p.truncated = result.truncated;
                            p.elapsed_ms = p.elapsed_ms.saturating_add(result.elapsed_ms);
                            p.byte_count = p.byte_count.saturating_add(result.byte_count);
                            p.total_fetched = p.rows.len();
                            p.page_size = result.page_size;
                            e.preview_error = None;
                            e.preview_loading = false;
                        }
                    }
                }
                ExplorerMsg::Ddl {
                    sid,
                    schema,
                    name,
                    kind,
                    result,
                } => {
                    if let Some(e) =
                        Self::find_cached_object(&mut self.sessions, sid, &schema, &name, &kind)
                    {
                        match result {
                            Ok(text) => {
                                e.ddl = Some(text);
                                e.ddl_error = None;
                            }
                            Err(err) => {
                                e.ddl = None;
                                e.ddl_error = Some(explorer_error_hint(&err));
                            }
                        }
                        e.ddl_loading = false;
                    }
                }
                ExplorerMsg::Skipped {
                    sid,
                    schema,
                    name,
                    kind,
                    req,
                } => {
                    if let Some(e) =
                        Self::find_cached_object(&mut self.sessions, sid, &schema, &name, &kind)
                    {
                        match req {
                            Some(r) if e.preview_req == r => e.preview_loading = false,
                            Some(_) => {}
                            None => e.ddl_loading = false,
                        }
                    }
                }
            }
        }
    }

    pub fn check_connections(&mut self) {
        let map = self.conn_map.lock().unwrap_or_else(|e| e.into_inner());
        for session in &mut self.sessions {
            let connected = map.contains_key(&session.id);
            if session.is_connected != connected {
                session.is_connected = connected;
                self.ui_dirty = true;
            }
        }
    }

    pub fn active_connection(&self) -> Option<Arc<dyn DbConnection>> {
        let id = self.sessions[self.active_idx].id;
        let map = self.conn_map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&id).cloned()
    }

    // ---------------- F4 Toad-style Object Describe / DDL ----------------

    /// Open the F4 DDL viewer for the identifier under the SQL editor cursor
    /// (or active single-identifier selection). Returns true when opened.
    pub fn open_ddl_at_cursor(&mut self) -> bool {
        let idx = self.active_idx;
        let dialect = self.active_db_type();
        let target_opt = {
            let sess = &self.sessions[idx];
            let text = sess.editor.text();
            let off = sess.editor.cursor_char_offset();
            let sel = sess.selected_text();
            ddl::extract_ddl_target(&text, off, sel.as_deref(), dialect)
        };
        let Some(target) = target_opt else {
            self.sessions[idx].set_status(
                "Put the cursor on an object name (table, index, view, package, …) and press F4",
            );
            return false;
        };
        if !self.sessions[idx].is_connected {
            self.sessions[idx].set_status("Not connected — press Ctrl+O to connect first");
            return false;
        }
        self.start_ddl_load(target, SessionMode::Query, false);
        true
    }

    /// Open the F4 DDL viewer for the object highlighted in the F12 DB explorer.
    pub fn open_ddl_from_explorer(&mut self) -> bool {
        let Some((sidx, gidx, tidx)) = self.cursor_object_idx() else {
            self.sessions[self.active_idx]
                .set_status("Select an object (table, index, view, routine, …) first");
            return false;
        };
        let (schema, name, kind) = {
            let sess = &self.sessions[self.active_idx];
            let Some(s) = sess.explorer_schemas.get(sidx) else {
                return false;
            };
            let Some(obj) = self.object_ref(sidx, gidx, tidx) else {
                return false;
            };
            (s.name.clone(), obj.name.clone(), obj.kind.clone())
        };
        let target = DdlTarget {
            schema: Some(schema),
            schema_quoted: true,
            name,
            name_quoted: true,
            kind_hint: Some(kind),
        };
        self.start_ddl_load(target, SessionMode::DbExplorer, false);
        true
    }

    /// Reload the currently open F4 DDL target from the database.
    pub fn reload_ddl(&mut self) {
        let idx = self.active_idx;
        let Some(target) = self.sessions[idx].ddl_target.clone() else {
            return;
        };
        let ret = self.sessions[idx].ddl_return_mode.clone();
        self.start_ddl_load(target, ret, true);
    }

    fn start_ddl_load(&mut self, target: DdlTarget, return_mode: SessionMode, force: bool) {
        let idx = self.active_idx;
        // Stale-while-revalidate: reopening the same target reuses the cached
        // DDL instead of hitting the database again. Explicit reload (`r`)
        // passes `force` to bypass the cache.
        if !force {
            let sess = &mut self.sessions[idx];
            if sess.ddl_target.as_ref() == Some(&target) && sess.ddl_object.is_some() {
                sess.mode = SessionMode::ObjectDdl;
                sess.ddl_loading = false;
                sess.ddl_error = None;
                sess.set_status("DDL from cache (press r to reload)");
                return;
            }
        }
        let conn = self.active_connection();
        let (sid, req, exec_lock) = {
            let sess = &mut self.sessions[idx];
            sess.ddl_req_seq = sess.ddl_req_seq.wrapping_add(1);
            sess.ddl_target = Some(target.clone());
            sess.ddl_object = None;
            sess.ddl_error = None;
            sess.ddl_loading = true;
            sess.ddl_scroll = 0;
            sess.ddl_hscroll = 0;
            if sess.mode != SessionMode::ObjectDdl {
                sess.ddl_return_mode = return_mode;
            }
            sess.mode = SessionMode::ObjectDdl;
            (sess.id, sess.ddl_req_seq, sess.exec_lock.clone())
        };
        let tx = self.ddl_tx.clone();
        thread::spawn(move || {
            let result = match conn {
                Some(c) => {
                    let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
                    c.describe_object(&target)
                        .map_err(|e| explorer_error_hint(&format!("{:#}", e)))
                }
                None => Err("Not connected. Use Ctrl+O to connect.".into()),
            };
            let _ = tx.send(DdlMsg { sid, req, result });
        });
    }

    /// Drain finished F4 DDL lookups onto their sessions.
    pub fn poll_ddl(&mut self) {
        while let Ok(msg) = self.ddl_rx.try_recv() {
            self.ui_dirty = true;
            let Some(sess) = self.sessions.iter_mut().find(|s| s.id == msg.sid) else {
                continue;
            };
            if sess.ddl_req_seq != msg.req {
                continue;
            }
            sess.ddl_loading = false;
            match msg.result {
                Ok(obj) => {
                    sess.ddl_object = Some(obj);
                    sess.ddl_error = None;
                }
                Err(err) => {
                    if Self::is_cancelled_msg(&err) {
                        sess.ddl_error = Some("DDL lookup cancelled.".into());
                    } else {
                        sess.ddl_error = Some(err);
                    }
                    sess.ddl_object = None;
                }
            }
        }
    }

    // ---------------- F6 Performance & DBA Dashboard ----------------

    /// Auto-refresh cadence when live `a` mode is enabled in F6. 30s keeps a
    /// live-ish dashboard while cutting steady-state wire bytes ~6x vs the
    /// old 5s cadence (each tick is a snapshot + a full DBA query).
    pub const PERF_AUTO_REFRESH_SECS: u64 = 30;

    /// Row cap for F6 DBA queries. Diagnostic top-N queries already limit to
    /// 30 in SQL; 100 bounds the un-limited ones (session lists) while still
    /// filling the viewport several times over.
    pub const PERF_MAX_ROWS: usize = 100;

    /// Error fragments meaning "this DBA view/column/extension is not visible
    /// or not supported on this DB version" (missing grant, missing extension,
    /// older server version, or non-Exadata column). Used to run the cheaper
    /// fallback SQL directly on later refreshes instead of paying for the
    /// failing primary every tick.
    fn perf_is_priv_error(err_txt: &str) -> bool {
        let lower = err_txt.to_ascii_lowercase();
        err_txt.contains("ORA-00942")
            || err_txt.contains("ORA-01031")
            || err_txt.contains("ORA-00904")
            || err_txt.contains("42P01")
            || err_txt.contains("42501")
            || err_txt.contains("42703")
            || err_txt.contains("42883")
            || lower.contains("does not exist")
            || lower.contains("permission denied")
            || lower.contains("invalid identifier")
            || lower.contains("no function matches")
    }

    /// Enter the F6 Performance dashboard and kick off an initial snapshot +
    /// query run if connected.
    pub fn enter_performance(&mut self) {
        let idx = self.active_idx;
        let query_count = perf::perf_queries_for(self.active_db_type()).len();
        {
            let sess = &mut self.sessions[idx];
            sess.mode = SessionMode::Performance;
            if query_count > 0 && sess.perf_cursor >= query_count {
                sess.perf_cursor = 0;
            }
            sess.perf_scroll = 0;
            sess.perf_col_scroll = 0;
            sess.perf_sql_scroll = 0;
        }
        if self.sessions[idx].is_connected {
            self.refresh_performance(true);
        }
    }

    /// Move the F6 DBA query selection by `delta` and load/run the query if not
    /// already cached (rapid moves supersede earlier queued requests).
    pub fn move_perf_cursor(&mut self, delta: isize) {
        let count = perf::perf_queries_for(self.active_db_type()).len();
        if count == 0 {
            return;
        }
        let idx = self.active_idx;
        let cur = self.sessions[idx].perf_cursor as isize;
        let next = cur.saturating_add(delta).clamp(0, count as isize - 1) as usize;
        self.select_perf_query(next, false);
    }

    /// Jump to the first query of the next (`dir > 0`, `]`) or previous
    /// (`dir < 0`, `[`) category in the F6 DBA query catalog.
    pub fn jump_perf_category(&mut self, dir: isize) {
        let specs = perf::perf_queries_for(self.active_db_type());
        if specs.is_empty() {
            return;
        }
        let mut starts: Vec<usize> = Vec::new();
        for (i, spec) in specs.iter().enumerate() {
            if i == 0 || specs[i - 1].category != spec.category {
                starts.push(i);
            }
        }
        if starts.len() <= 1 {
            return;
        }
        let cur = self.sessions[self.active_idx]
            .perf_cursor
            .min(specs.len() - 1);
        let cur_group = starts.iter().rposition(|&s| s <= cur).unwrap_or(0);
        let target_group = if dir >= 0 {
            (cur_group + 1) % starts.len()
        } else if cur_group == 0 {
            starts.len() - 1
        } else {
            cur_group - 1
        };
        self.select_perf_query(starts[target_group], false);
    }

    /// Jump directly to DBA query `query_idx`. When `force_run` is true (e.g.
    /// `1`..`0` keys or `Enter`), always re-executes against the DB; otherwise
    /// reuses a cached result if present. A forced run also retries the
    /// primary SQL once, clearing a cached privilege-fallback in case grants
    /// were fixed since.
    pub fn select_perf_query(&mut self, query_idx: usize, force_run: bool) {
        let count = perf::perf_queries_for(self.active_db_type()).len();
        if count == 0 {
            return;
        }
        let clamped = query_idx.min(count - 1);
        let idx = self.active_idx;
        let changed = self.sessions[idx].perf_cursor != clamped;
        {
            let sess = &mut self.sessions[idx];
            sess.perf_cursor = clamped;
            if changed {
                sess.perf_scroll = 0;
                sess.perf_col_scroll = 0;
                sess.perf_sql_scroll = 0;
            }
            if force_run {
                sess.perf_fallback_cache.remove(&clamped);
            }
        }
        let cached = self.sessions[idx].perf_results.contains_key(&clamped);
        if force_run || !cached {
            self.refresh_performance(false);
        }
    }

    /// Toggle 30-second live `btop`-style auto-refresh (`a` in F6).
    pub fn toggle_perf_auto_refresh(&mut self) {
        let idx = self.active_idx;
        let on = {
            let sess = &mut self.sessions[idx];
            sess.perf_auto_refresh = !sess.perf_auto_refresh;
            let msg = if sess.perf_auto_refresh {
                format!(
                    "Performance live auto-refresh ON (every {}s — press a to pause)",
                    Self::PERF_AUTO_REFRESH_SECS
                )
            } else {
                "Performance live auto-refresh OFF (press R/Enter to refresh)".to_string()
            };
            sess.set_status(msg);
            sess.perf_auto_refresh
        };
        if on {
            self.refresh_performance(true);
        }
    }

    /// Periodic tick called from the main TUI loop: runs an auto-refresh when
    /// F6 is open, `perf_auto_refresh` is enabled, and the connection is idle.
    pub fn tick_perf(&mut self) {
        let idx = self.active_idx;
        let sess = &self.sessions[idx];
        if sess.mode != SessionMode::Performance
            || !sess.perf_auto_refresh
            || !sess.is_connected
            || sess.perf_loading
            || sess.pending_query
            || sess.paging
        {
            return;
        }
        let due = match sess.perf_last_refresh {
            None => true,
            Some(since) => {
                since.elapsed() >= std::time::Duration::from_secs(Self::PERF_AUTO_REFRESH_SECS)
            }
        };
        if due {
            self.ui_dirty = true;
            // Heavy / cell-interconnect views opt out of auto-refresh so live
            // polling still updates the top telemetry strip without hammering
            // storage cells or large relation sizing functions.
            let specs = perf::perf_queries_for(self.active_db_type());
            let cursor = self.sessions[idx]
                .perf_cursor
                .min(specs.len().saturating_sub(1));
            let run_query = specs
                .get(cursor)
                .map(|s| s.allow_auto_refresh)
                .unwrap_or(true);
            self.refresh_performance_with_opts(true, run_query);
        }
    }

    /// SQL text of the currently highlighted F6 DBA query.
    pub fn active_perf_query_sql(&self) -> Option<String> {
        let specs = perf::perf_queries_for(self.active_db_type());
        let cursor = self.sessions[self.active_idx].perf_cursor;
        specs.get(cursor).map(|q| format!("{};", q.sql.trim_end_matches(';')))
    }

    /// Spawn a background worker to run the selected F6 DBA query and
    /// optionally refresh the top health snapshot (skipped unless the F6 view
    /// is actually visible, so background ticks never move bytes).
    pub fn refresh_performance(&mut self, include_snapshot: bool) {
        self.refresh_performance_with_opts(include_snapshot, true);
    }

    fn refresh_performance_with_opts(&mut self, include_snapshot: bool, run_query: bool) {
        let idx = self.active_idx;
        let include_snapshot =
            include_snapshot && self.sessions[idx].mode == SessionMode::Performance;
        let db_type = self.active_db_type();
        let specs = perf::perf_queries_for(db_type);
        if specs.is_empty() {
            return;
        }
        let query_idx = self.sessions[idx].perf_cursor.min(specs.len() - 1);
        let spec = specs[query_idx];
        let conn = self.active_connection();
        // A cached privilege/compat failure means the primary is known-bad: run
        // the fallback directly (one query instead of primary-then-fallback).
        let use_fallback = self.sessions[idx].perf_fallback_cache.contains(&query_idx)
            && spec.fallback_sql.is_some();

        let (sid, req, latest_seq, exec_lock) = {
            let sess = &mut self.sessions[idx];
            let next_req = sess.perf_latest_seq.fetch_add(1, Ordering::SeqCst) + 1;
            sess.perf_loading = true;
            sess.perf_last_refresh = Some(std::time::Instant::now());
            (
                sess.id,
                next_req,
                sess.perf_latest_seq.clone(),
                sess.exec_lock.clone(),
            )
        };
        let tx = self.perf_tx.clone();

        thread::spawn(move || {
            let Some(c) = conn else {
                let _ = tx.send(PerfMsg {
                    sid,
                    req,
                    query_idx,
                    snapshot: include_snapshot
                        .then(|| Err("Not connected. Use Ctrl+O to connect.".into())),
                    query_result: run_query.then(|| {
                        QueryRow::error(
                            "Not connected. Use Ctrl+O to connect.".into(),
                            0,
                            0,
                            Self::PERF_MAX_ROWS,
                        )
                    }),
                    used_fallback: false,
                    priv_failed: false,
                });
                return;
            };

            let _guard = exec_lock.lock().unwrap_or_else(|e| e.into_inner());
            // If the user already navigated to another query while we waited on
            // `exec_lock`, skip running the superseded query on the database.
            if latest_seq.load(Ordering::SeqCst) != req {
                return;
            }

            let snapshot = if include_snapshot {
                Some(c.collect_perf_snapshot().map_err(|e| format!("{:#}", e)))
            } else {
                None
            };

            if !run_query {
                let _ = tx.send(PerfMsg {
                    sid,
                    req,
                    query_idx,
                    snapshot,
                    query_result: None,
                    used_fallback: false,
                    priv_failed: false,
                });
                return;
            }

            let mut qr;
            let mut priv_failed = false;
            if use_fallback {
                // Primary is known-bad for this session: one cheap query.
                qr = c.execute_query(
                    spec.fallback_sql.unwrap_or(spec.sql),
                    Self::PERF_MAX_ROWS,
                );
            } else {
                qr = c.execute_query(spec.sql, Self::PERF_MAX_ROWS);
            }
            if qr.is_error && !use_fallback {
                let err_txt = qr.error_msg.as_deref().unwrap_or("");
                if Self::perf_is_priv_error(err_txt) {
                    priv_failed = true;
                    if let Some(fb) = spec.fallback_sql {
                        qr = c.execute_query(fb, Self::PERF_MAX_ROWS);
                    }
                }
            }
            if qr.is_error {
                if let Some(msg) = qr.error_msg.take() {
                    qr.error_msg = Some(match c.db_type() {
                        DbType::Oracle => perf_oracle_error_hint(&msg),
                        DbType::Postgres => perf_postgres_error_hint(&msg),
                    });
                }
            }

            let _ = tx.send(PerfMsg {
                sid,
                req,
                query_idx,
                snapshot,
                query_result: Some(qr),
                used_fallback: use_fallback,
                priv_failed,
            });
        });
    }

    /// Drain finished F6 snapshot + DBA query results.
    pub fn poll_perf(&mut self) {
        while let Ok(msg) = self.perf_rx.try_recv() {
            self.ui_dirty = true;
            let Some(sess) = self.sessions.iter_mut().find(|s| s.id == msg.sid) else {
                continue;
            };
            let current_latest = sess.perf_latest_seq.load(Ordering::SeqCst);
            if msg.req == current_latest {
                sess.perf_loading = false;
            }
            if let Some(snap_res) = msg.snapshot {
                match snap_res {
                    Ok(mut snap) => {
                        sess.perf_history.record(&mut snap);
                        sess.perf_snapshot = Some(snap);
                        sess.perf_snapshot_error = None;
                    }
                    Err(err) => {
                        if !Self::is_cancelled_msg(&err) {
                            sess.perf_snapshot_error = Some(err);
                        }
                    }
                }
            }
            if let Some(qr) = msg.query_result {
                let cancelled = qr.is_error
                    && qr
                        .error_msg
                        .as_deref()
                        .is_some_and(Self::is_cancelled_msg);
                if cancelled {
                    sess.set_status("Performance query cancelled");
                } else {
                    // Remember privilege failures so the next refresh runs the
                    // fallback directly (one query, not primary-then-fallback).
                    // Only queries with a fallback opt in; a primary that
                    // recovers is retried via manual re-run (cache cleared).
                    if msg.priv_failed && !msg.used_fallback {
                        sess.perf_fallback_cache.insert(msg.query_idx);
                    }
                    sess.perf_results.insert(msg.query_idx, qr);
                }
            }
        }
    }
}

fn perf_oracle_error_hint(msg: &str) -> String {
    if msg.contains("ORA-00942") || msg.contains("ORA-01031") {
        format!(
            "{}\n\nHint: Performance queries read V$/GV$ dynamic views (V$SESSION, V$SQL, \
             V$SESSTAT, V$PROCESS, V$SGAINFO, V$OSSTAT, V$CELL). Ask your DBA for:\n  \
             GRANT SELECT_CATALOG_ROLE TO <your_user>;",
            msg
        )
    } else {
        msg.to_string()
    }
}

fn perf_postgres_error_hint(msg: &str) -> String {
    if msg.contains("42501") || msg.to_ascii_lowercase().contains("permission denied") {
        format!(
            "{}\n\nHint: PostgreSQL performance views (pg_stat_io, pg_stat_replication, \
             pg_stat_statements, pg_settings) require monitoring privileges. Ask your DBA for:\n  \
             GRANT pg_monitor TO <your_user>;",
            msg
        )
    } else {
        msg.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::completion::{CompletionItem, CompletionPopup, ItemKind};
    use crate::db::connection::{MetaObject, MetaObjectKind};

    #[test]
    fn perf_priv_error_detection_covers_both_backends() {
        assert!(SessionManager::perf_is_priv_error(
            "ORA-00942: table or view does not exist"
        ));
        assert!(SessionManager::perf_is_priv_error(
            "ORA-01031: insufficient privileges"
        ));
        assert!(SessionManager::perf_is_priv_error(
            "relation \"pg_stat_statements\" does not exist"
        ));
        assert!(SessionManager::perf_is_priv_error(
            "permission denied for table pg_stat_activity (SQLSTATE 42501)"
        ));
        assert!(SessionManager::perf_is_priv_error(
            "ERROR: relation \"x\" does not exist (42P01)"
        ));
        assert!(SessionManager::perf_is_priv_error(
            "ORA-00904: \"IO_CELL_OFFLOAD_ELIGIBLE_BYTES\": invalid identifier"
        ));
        assert!(SessionManager::perf_is_priv_error(
            "ERROR: column \"num_timed\" does not exist (42703)"
        ));
        assert!(SessionManager::perf_is_priv_error(
            "ERROR: function pg_sys_cpu_usage_info() does not exist (42883)"
        ));
        assert!(!SessionManager::perf_is_priv_error("ORA-12170: TNS timeout"));
        assert!(!SessionManager::perf_is_priv_error("connection refused"));

        let pg_hint = perf_postgres_error_hint("ERROR: permission denied for view pg_stat_io (42501)");
        assert!(pg_hint.contains("GRANT pg_monitor"));
        assert_eq!(
            perf_postgres_error_hint("connection closed"),
            "connection closed"
        );
    }

    fn fake_group(key: &str, objects: Vec<ExplorerTable>) -> ExplorerGroup {
        ExplorerGroup {
            key: key.into(),
            count: objects.len() as u64,
            expanded: true,
            objects: Some(objects),
            load_error: None,
        }
    }

    fn fake_explorer() -> SessionManager {
        let mut sm = SessionManager::new();
        let mut emp = ExplorerTable::new("EMP".into(), "TABLE".into());
        emp.expanded = true;
        emp.columns = Some(vec![
            ColumnInfo {
                name: "EMPNO".into(),
                data_type: "NUMBER".into(),
                nullable: false,
            },
            ColumnInfo {
                name: "ENAME".into(),
                data_type: "VARCHAR2".into(),
                nullable: true,
            },
        ]);
        let dept = ExplorerTable::new("DEPT".into(), "TABLE".into());
        let emp_v = ExplorerTable::new("EMP_V".into(), "VIEW".into());
        let calc = ExplorerTable::new("CALC_BONUS".into(), "PROCEDURE".into());
        sm.sessions[0].explorer_schemas = vec![
            ExplorerSchema {
                name: "SCOTT".into(),
                expanded: true,
                groups: Some(vec![
                    fake_group("TABLES", vec![emp, dept]),
                    fake_group("VIEWS", vec![emp_v]),
                    fake_group("PROCEDURES", vec![calc]),
                ]),
                load_error: None,
            },
            ExplorerSchema {
                name: "HR".into(),
                expanded: false,
                groups: None,
                load_error: None,
            },
        ];
        sm.sessions[0].explorer_loaded = true;
        sm
    }

    #[test]
    fn open_completion_uses_cached_metadata() {
        let mut sm = SessionManager::new();
        {
            let sess = &mut sm.sessions[0];
            sess.is_connected = true;
            sess.conn_dialog.db_type = DbType::Oracle;
            sess.metadata.current_schema = "SCOTT".into();
            sess.metadata.put_schemas(vec!["SCOTT".into()]);
            sess.metadata.put_objects(
                "SCOTT",
                vec![MetaObject {
                    schema: "SCOTT".into(),
                    name: "EMP".into(),
                    kind: MetaObjectKind::Table,
                }],
                true,
            );
            sess.metadata.put_columns(
                "SCOTT",
                "EMP",
                vec![ColumnInfo {
                    name: "EMPNO".into(),
                    data_type: "NUMBER".into(),
                    nullable: false,
                }],
            );
            sess.editor.set_text("SELECT * FROM emp e WHERE e.");
            sess.editor.cursor_col = sess.editor.lines[0].len();
        }
        sm.open_completion();
        let popup = sm.sessions[0].completion.as_ref().expect("popup opened");
        assert!(!popup.loading);
        assert!(popup.items.iter().any(|i| i.label == "EMPNO"));
        sm.move_completion(1);
        sm.close_completion();
        assert!(sm.sessions[0].completion.is_none());
    }

    #[test]
    fn completion_accept_replaces_typed_word() {
        let mut sm = SessionManager::new();
        {
            let sess = &mut sm.sessions[0];
            sess.editor.set_text("SELECT * FROM emp e WHERE e.em");
            sess.editor.cursor_row = 0;
            sess.editor.cursor_col = sess.editor.lines[0].len();
            sess.completion = Some(CompletionPopup::new(
                vec![CompletionItem {
                    label: "EMPNO".into(),
                    insert_text: "EMPNO".into(),
                    kind: ItemKind::Column,
                    detail: "NUMBER".into(),
                }],
                28,
                0,
                30,
                false,
            ));
        }
        sm.accept_completion();
        assert_eq!(
            sm.sessions[0].editor.text(),
            "SELECT * FROM emp e WHERE e.EMPNO"
        );
        assert_eq!(sm.sessions[0].editor.cursor_col, 33);
        assert!(sm.sessions[0].completion.is_none());
    }

    #[test]
    fn completion_accept_ignores_stale_row() {
        let mut sm = SessionManager::new();
        {
            let sess = &mut sm.sessions[0];
            sess.editor.set_text("SELECT *\nFROM emp");
            sess.editor.cursor_row = 1;
            sess.editor.cursor_col = 3;
            sess.completion = Some(CompletionPopup::new(
                vec![CompletionItem {
                    label: "EMPNO".into(),
                    insert_text: "EMPNO".into(),
                    kind: ItemKind::Column,
                    detail: String::new(),
                }],
                0,
                0,
                0,
                false,
            ));
        }
        sm.accept_completion();
        assert_eq!(sm.sessions[0].editor.text(), "SELECT *\nFROM emp");
    }

    #[test]
    fn explorer_tree_flattens_in_order() {
        let sm = fake_explorer();
        let rows = sm.explorer_visible_rows();
        // SCOTT + Tables + EMP + 2 cols + DEPT + Views + EMP_V
        //   + Procedures + CALC_BONUS + HR = 11 rows.
        assert_eq!(rows.len(), 11);
        assert!(matches!(rows[0], ExplorerRow::Schema { idx: 0 }));
        assert!(matches!(rows[1], ExplorerRow::Group { sidx: 0, gidx: 0 }));
        assert!(matches!(
            rows[2],
            ExplorerRow::Table {
                sidx: 0,
                gidx: 0,
                tidx: 0
            }
        ));
        assert!(matches!(
            rows[3],
            ExplorerRow::Column {
                sidx: 0,
                gidx: 0,
                tidx: 0,
                cidx: 0
            }
        ));
        assert!(matches!(
            rows[5],
            ExplorerRow::Table {
                sidx: 0,
                gidx: 0,
                tidx: 1
            }
        ));
        assert!(matches!(rows[6], ExplorerRow::Group { sidx: 0, gidx: 1 }));
        assert!(matches!(rows[8], ExplorerRow::Group { sidx: 0, gidx: 2 }));
        assert!(matches!(rows[10], ExplorerRow::Schema { idx: 1 }));
    }

    #[test]
    fn explorer_filter_keeps_parents_for_context() {
        let mut sm = fake_explorer();
        sm.sessions[0].explorer_filter = "dept".into();
        let rows = sm.explorer_visible_rows();
        // DEPT matches + Tables folder + SCOTT for context; nothing else.
        assert_eq!(rows.len(), 3);
        assert!(matches!(rows[0], ExplorerRow::Schema { idx: 0 }));
        assert!(matches!(rows[1], ExplorerRow::Group { sidx: 0, gidx: 0 }));
        assert!(matches!(
            rows[2],
            ExplorerRow::Table {
                sidx: 0,
                gidx: 0,
                tidx: 1
            }
        ));
    }

    #[test]
    fn explorer_filter_matches_group_labels() {
        let mut sm = fake_explorer();
        sm.sessions[0].explorer_filter = "procedure".into();
        let rows = sm.explorer_visible_rows();
        // Procedures folder + CALC_BONUS + SCOTT for context.
        assert_eq!(rows.len(), 3);
        assert!(matches!(rows[1], ExplorerRow::Group { sidx: 0, gidx: 2 }));
    }

    #[test]
    fn explorer_object_predicates() {
        let proc = ExplorerTable::new("p".into(), "PROCEDURE".into());
        assert!(!proc.has_preview() && proc.has_ddl() && !proc.is_expandable());
        let tbl = ExplorerTable::new("t".into(), "TABLE".into());
        assert!(tbl.has_preview() && !tbl.has_ddl() && tbl.is_expandable());
        let idx = ExplorerTable::new("i".into(), "INDEX".into());
        assert!(!idx.has_preview() && idx.has_ddl() && idx.is_expandable());
        let seq = ExplorerTable::new("s".into(), "SEQUENCE".into());
        assert!(seq.has_preview() && seq.has_ddl() && seq.is_expandable());
        let mv = ExplorerTable::new("m".into(), "MVIEW".into());
        assert!(mv.has_preview() && !mv.has_ddl());
    }

    #[test]
    fn explorer_group_labels_and_order() {
        assert_eq!(explorer_group_label("TABLES"), "Tables");
        assert_eq!(explorer_group_label("MVIEWS"), "Materialized Views");
        assert!(explorer_group_order("TABLES") < explorer_group_order("VIEWS"));
        assert!(explorer_group_order("VIEWS") < explorer_group_order("INDEXES"));
        assert!(explorer_group_order("INDEXES") < explorer_group_order("FUNCTIONS"));
    }

    #[test]
    fn explorer_preview_sql_per_kind() {
        // Row-bearing relations use a base SELECT; paging adds LIMIT/OFFSET.
        // No cached columns yet -> SELECT * fallback.
        let ora_tbl =
            SessionManager::explorer_preview_sql_diet(DbType::Oracle, "SCOTT", "EMP", "TABLE", None);
        assert_eq!(ora_tbl.as_deref(), Some("SELECT * FROM SCOTT.EMP"));
        let pg_tbl = SessionManager::explorer_preview_sql_diet(
            DbType::Postgres,
            "public",
            "emp",
            "MVIEW",
            None,
        );
        assert_eq!(pg_tbl.as_deref(), Some("SELECT * FROM \"public\".\"emp\""));
        // Indexes have no row preview; code neither.
        assert_eq!(
            SessionManager::explorer_preview_sql_diet(
                DbType::Postgres,
                "public",
                "i",
                "INDEX",
                None
            ),
            None
        );
        assert_eq!(
            SessionManager::explorer_preview_sql_diet(
                DbType::Oracle,
                "SCOTT",
                "P",
                "PROCEDURE",
                None
            ),
            None
        );
        // Sequences preview properties (never NEXTVAL).
        let seq =
            SessionManager::explorer_preview_sql_diet(DbType::Oracle, "SCOTT", "SEQ", "SEQUENCE", None)
                .unwrap();
        assert!(seq.contains("ALL_SEQUENCES"));
        assert!(!seq.contains("NEXTVAL"));
    }

    #[test]
    fn explorer_preview_sql_diet_truncates_wide_columns() {
        // Cached columns -> explicit list, wide payloads truncated to 1k.
        let cols = vec![
            ColumnInfo {
                name: "ID".into(),
                data_type: "NUMBER".into(),
                nullable: false,
            },
            ColumnInfo {
                name: "BODY".into(),
                data_type: "CLOB".into(),
                nullable: true,
            },
        ];
        let ora = SessionManager::explorer_preview_sql_diet(
            DbType::Oracle,
            "SCOTT",
            "DOCS",
            "TABLE",
            Some(&cols),
        )
        .unwrap();
        assert!(ora.contains("ID"), "{}", ora);
        assert!(ora.contains("DBMS_LOB.SUBSTR"), "{}", ora);
        assert!(!ora.contains("SELECT *"), "{}", ora);

        let pg_cols = vec![
            ColumnInfo {
                name: "id".into(),
                data_type: "integer".into(),
                nullable: false,
            },
            ColumnInfo {
                name: "payload".into(),
                data_type: "text".into(),
                nullable: true,
            },
        ];
        let pg = SessionManager::explorer_preview_sql_diet(
            DbType::Postgres,
            "public",
            "events",
            "TABLE",
            Some(&pg_cols),
        )
        .unwrap();
        assert!(pg.contains("\"id\""), "{}", pg);
        assert!(pg.contains("LEFT("), "{}", pg);
        assert!(!pg.contains("SELECT *"), "{}", pg);
    }

    #[test]
    fn explorer_preview_pages_append_in_place() {
        fn page(offset: usize, vals: &[&str], truncated: bool) -> QueryRow {
            let rows: Vec<Vec<String>> = vals.iter().map(|v| vec![(*v).to_string()]).collect();
            QueryRow {
                columns: vec!["X".into()],
                total_fetched: rows.len(),
                rows,
                truncated,
                elapsed_ms: 1,
                is_error: false,
                error_msg: None,
                rows_affected: None,
                page_offset: offset,
                page_size: SessionManager::EXPLORER_PREVIEW_LIMIT,
                byte_count: 0,
                raw_meta: Default::default(),
            }
        }

        let mut sm = fake_explorer();
        let sid = sm.sessions[0].id;
        sm.explorer_tx
            .send(ExplorerMsg::Preview {
                sid,
                schema: "SCOTT".into(),
                table: "EMP".into(),
                kind: "TABLE".into(),
                req: 0,
                result: page(0, &["1", "2"], true),
            })
            .unwrap();
        sm.poll_explorer();
        {
            let e =
                SessionManager::find_cached_object(&mut sm.sessions, sid, "SCOTT", "EMP", "TABLE")
                    .unwrap();
            assert_eq!(e.preview.as_ref().unwrap().rows.len(), 2);
        }

        sm.explorer_tx
            .send(ExplorerMsg::Preview {
                sid,
                schema: "SCOTT".into(),
                table: "EMP".into(),
                kind: "TABLE".into(),
                req: 0,
                result: page(2, &["3"], false),
            })
            .unwrap();
        sm.poll_explorer();
        let e = SessionManager::find_cached_object(&mut sm.sessions, sid, "SCOTT", "EMP", "TABLE")
            .unwrap();
        let p = e.preview.as_ref().unwrap();
        assert_eq!(p.page_offset, 0);
        assert_eq!(p.rows.len(), 3);
        assert_eq!(p.rows[2], vec!["3".to_string()]);
        assert!(!p.truncated);
        assert!(!e.preview_loading);
    }

    #[test]
    fn explorer_sql_quotes_postgres_idents() {
        let mut sm = fake_explorer();
        sm.sessions[0].explorer_cursor = 2; // EMP table row.
                                            // Oracle: bare identifiers.
        sm.sessions[0].conn_dialog.db_type = DbType::Oracle;
        assert_eq!(
            sm.explorer_sql_for_cursor().as_deref(),
            Some("SELECT * FROM SCOTT.EMP;")
        );
        // Postgres: quoted identifiers.
        sm.sessions[0].conn_dialog.db_type = DbType::Postgres;
        assert_eq!(
            sm.explorer_sql_for_cursor().as_deref(),
            Some("SELECT * FROM \"SCOTT\".\"EMP\";")
        );
        // Schema rows have no SQL.
        sm.sessions[0].explorer_cursor = 0;
        assert_eq!(sm.explorer_sql_for_cursor(), None);
    }

    #[test]
    fn parse_file_directive_basic() {
        assert_eq!(parse_file_directive("@file.sql"), Some("file.sql".into()));
        assert_eq!(parse_file_directive("@ file.sql;"), Some("file.sql".into()));
        assert_eq!(
            parse_file_directive("@@sub/inc.sql"),
            Some("@@sub/inc.sql".into())
        );
        assert_eq!(parse_file_directive("select 1 from dual"), None);
        assert_eq!(parse_file_directive("@"), None);
        assert_eq!(parse_file_directive("   "), None);
    }

    #[test]
    fn conn_dialog_toggle_switches_port_default() {
        let mut dlg = ConnectionDialog::default();
        assert_eq!(dlg.db_type, DbType::Oracle);
        assert_eq!(dlg.port, "1521");
        dlg.toggle_db_type();
        assert_eq!(dlg.db_type, DbType::Postgres);
        assert_eq!(dlg.port, "5432");
        // Custom ports are left alone.
        dlg.port = "15432".into();
        dlg.toggle_db_type();
        assert_eq!(dlg.db_type, DbType::Oracle);
        assert_eq!(dlg.port, "15432");
    }

    #[test]
    fn conn_dialog_to_params_cross_fills_names() {
        let mut dlg = ConnectionDialog::default();
        dlg.set_db_type(DbType::Postgres);
        dlg.service = "myapp".into();
        dlg.database.clear();
        let params = dlg.to_params();
        assert_eq!(params.database, "myapp");
        assert_eq!(params.port, 5432);
    }

    #[test]
    fn expand_statements_plain_and_nested() {
        let cwd = std::env::temp_dir();
        let dir = cwd.join("frog_test_expand");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/inc.sql"), "select 2 from dual;").unwrap();
        std::fs::write(dir.join("main.sql"), "select 1 from dual;\n@@sub/inc.sql").unwrap();

        // @main resolves from cwd, and nested @@sub/inc.sql resolves relative to main.sql.
        let stmts = expand_statements(vec!["@main.sql".into()], &dir).unwrap();
        assert_eq!(stmts, vec!["select 1 from dual", "select 2 from dual"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_statements_missing_file_errors() {
        let res = expand_statements(
            vec!["@nonexistent_xyz.sql".into()],
            std::path::Path::new("/tmp"),
        );
        assert!(res.is_err());
    }

    #[test]
    fn is_cancelled_msg_detects_cancellation() {
        assert!(SessionManager::is_cancelled_msg("Query cancelled"));
        assert!(SessionManager::is_cancelled_msg(
            "ORA-01013: user requested cancel of current operation"
        ));
        assert!(SessionManager::is_cancelled_msg(
            "The operation was interrupted"
        ));
        assert!(!SessionManager::is_cancelled_msg(
            "ORA-00942: table or view does not exist"
        ));
        assert!(!SessionManager::is_cancelled_msg(
            "ORA-00001: unique constraint violated"
        ));
    }

    fn split(text: &str) -> Vec<String> {
        SqlEditor::statements_with_ranges(text)
            .into_iter()
            .map(|(_, _, s)| s)
            .collect()
    }

    #[test]
    fn splitter_respects_string_literals() {
        assert_eq!(
            split("select 'a;b' from dual;"),
            vec!["select 'a;b' from dual"]
        );
        assert_eq!(
            split("insert into t values ('x;y;z');"),
            vec!["insert into t values ('x;y;z')"]
        );
    }

    #[test]
    fn splitter_respects_comments() {
        // `;` inside a line comment is not a terminator; single statement produced.
        assert_eq!(
            split("select 1 -- ; ;\nfrom dual;"),
            vec!["select 1 -- ; ;\nfrom dual"]
        );
        let sql = "select /* ; ; */ 1 from dual;";
        assert_eq!(split(sql), vec!["select /* ; ; */ 1 from dual"]);
    }

    #[test]
    fn splitter_keeps_plsql_block_together() {
        // Interior `;` are kept; the block is one statement that terminates at END;
        let block = "BEGIN\n  x := 1;\n  dbms_output.put_line('hi');\nEND;\n/";
        assert_eq!(
            split(block),
            vec!["BEGIN\n  x := 1;\n  dbms_output.put_line('hi');\nEND"]
        );
    }

    #[test]
    fn splitter_does_not_treat_create_table_as_plsql() {
        assert_eq!(
            split("create table t (id number);\nselect 1 from dual;"),
            vec!["create table t (id number)", "select 1 from dual"]
        );
        // Named PL/SQL blocks still stay together.
        assert_eq!(
            split("CREATE OR REPLACE PROCEDURE p AS BEGIN x := 1; END;"),
            vec!["CREATE OR REPLACE PROCEDURE p AS BEGIN x := 1; END"]
        );
    }

    #[test]
    fn splitter_end_block_requires_exact_word() {
        // An identifier ending in "END" must not terminate a PL/SQL block...
        let sql = "BEGIN\n  x := LEGEND;\n  y := 2;\nEND;";
        assert_eq!(split(sql), vec![sql.trim_end_matches(';')]);
        // ...and a normal DML statement still splits normally.
        assert_eq!(
            split("select * from t where w = 'END'"),
            vec!["select * from t where w = 'END'"]
        );
    }

    #[test]
    fn splitter_splits_multiple_statements() {
        assert_eq!(
            split("select 1 from dual; select 2 from dual;"),
            vec!["select 1 from dual", "select 2 from dual"]
        );
    }

    #[test]
    fn editor_word_jumps_and_undo() {
        let mut ed = SqlEditor::new();
        ed.set_text("select empno, ename from emp");
        ed.undo_stack.clear();
        ed.redo_stack.clear();
        ed.cursor_row = 0;
        ed.cursor_col = ed.lines[0].len();
        ed.move_word_left();
        assert_eq!(&ed.lines[0][ed.cursor_col..], "emp");
        ed.move_word_left();
        assert_eq!(&ed.lines[0][ed.cursor_col..], "from emp");
        ed.move_word_right();
        assert_eq!(&ed.lines[0][ed.cursor_col..], "emp");
        ed.move_word_right();
        assert_eq!(&ed.lines[0][ed.cursor_col..], "");

        // Undo / redo round-trips a word deletion.
        ed.cursor_col = "select ".len();
        ed.delete_range((0, "select ".len()), (0, "select empno".len()));
        assert_eq!(ed.lines[0], "select , ename from emp");
        assert!(ed.undo());
        assert_eq!(ed.lines[0], "select empno, ename from emp");
        assert!(ed.redo());
        assert_eq!(ed.lines[0], "select , ename from emp");
    }

    #[test]
    fn editor_hscroll_tracks_cursor() {
        let mut ed = SqlEditor::new();
        ed.set_text(&"x".repeat(100));
        ed.cursor_row = 0;
        ed.cursor_col = 100;
        ed.ensure_cursor_visible_sized(10, 20);
        assert_eq!(ed.col_offset, 81);
        ed.cursor_col = 0;
        ed.ensure_cursor_visible_sized(10, 20);
        assert_eq!(ed.col_offset, 0);
    }

    #[test]
    fn editor_handles_multibyte_chars() {
        let mut ed = SqlEditor::new();
        ed.lines[0] = "from v".to_string();
        ed.cursor_col = "from v".len();

        ed.insert_char('§');
        assert_eq!(ed.lines[0], "from v§");
        assert!(ed.lines[0].is_char_boundary(ed.cursor_col));

        ed.insert_char('e');
        ed.insert_char('x');
        assert_eq!(ed.lines[0], "from v§ex");
        assert!(ed.lines[0].is_char_boundary(ed.cursor_col));

        ed.move_left();
        ed.move_left();
        ed.move_left();
        assert!(ed.lines[0].is_char_boundary(ed.cursor_col));

        ed.move_right();
        ed.move_right();
        ed.move_right();
        assert!(ed.lines[0].is_char_boundary(ed.cursor_col));

        ed.backspace();
        assert_eq!(ed.lines[0], "from v§e");
        assert!(ed.lines[0].is_char_boundary(ed.cursor_col));

        ed.move_left();
        ed.delete();
        assert_eq!(ed.lines[0], "from v§");
        assert!(ed.lines[0].is_char_boundary(ed.cursor_col));

        ed.move_left();
        ed.delete();
        assert_eq!(ed.lines[0], "from v");
        assert!(ed.lines[0].is_char_boundary(ed.cursor_col));
    }

    #[test]
    fn table_drag_selection_extracts_tsv() {
        let mut sm = SessionManager::new();
        let sess = &mut sm.sessions[0];
        sess.results.push(QueryRow {
            columns: vec!["A".into(), "B".into(), "C".into()],
            rows: vec![
                vec!["a1".into(), "b1".into(), "c1".into()],
                vec!["a2".into(), "b2".into(), "c2".into()],
                vec!["a3".into(), "b3".into(), "c3".into()],
            ],
            truncated: false,
            elapsed_ms: 1,
            is_error: false,
            error_msg: None,
            rows_affected: None,
            page_offset: 0,
            page_size: 100,
            byte_count: 0,
            total_fetched: 3,
            raw_meta: Default::default(),
        });
        // Rect over B..C, rows 1..2 (0-based) — header + TSV, no borders.
        sess.table_selection = Some(TableSelection {
            anchor_row: Some(0),
            anchor_col: 1,
            cursor_row: Some(1),
            cursor_col: 2,
        });
        assert_eq!(
            sess.selected_table_text(false, false).as_deref(),
            Some("B\tC\nb1\tc1\nb2\tc2")
        );
        // Reversed endpoints give the same text.
        sess.table_selection = Some(TableSelection {
            anchor_row: Some(1),
            anchor_col: 2,
            cursor_row: Some(0),
            cursor_col: 1,
        });
        assert_eq!(
            sess.selected_table_text(false, false).as_deref(),
            Some("B\tC\nb1\tc1\nb2\tc2")
        );
        // Out-of-range endpoints clamp to the data, single cell = empty.
        sess.table_selection = Some(TableSelection {
            anchor_row: Some(0),
            anchor_col: 0,
            cursor_row: Some(99),
            cursor_col: 99,
        });
        assert_eq!(
            sess.selected_table_text(false, false).as_deref(),
            Some("A\tB\tC\na1\tb1\tc1\na2\tb2\tc2\na3\tb3\tc3")
        );
        sess.table_selection = Some(TableSelection {
            anchor_row: Some(1),
            anchor_col: 1,
            cursor_row: Some(1),
            cursor_col: 1,
        });
        assert_eq!(sess.selected_table_text(false, false), None);
        // Header-row drag copies just the column names.
        sess.table_selection = Some(TableSelection {
            anchor_row: None,
            anchor_col: 0,
            cursor_row: None,
            cursor_col: 1,
        });
        assert_eq!(sess.selected_table_text(false, false).as_deref(), Some("A\tB"));
        // Header-through-data drag copies names plus those rows.
        sess.table_selection = Some(TableSelection {
            anchor_row: None,
            anchor_col: 1,
            cursor_row: Some(0),
            cursor_col: 2,
        });
        assert_eq!(
            sess.selected_table_text(false, false).as_deref(),
            Some("B\tC\nb1\tc1")
        );
        sess.table_selection = None;
        assert_eq!(sess.selected_table_text(false, false), None);
    }

    #[test]
    fn editor_drag_selection_extracts_and_deletes() {
        let mut sm = SessionManager::new();
        let sess = &mut sm.sessions[0];
        sess.editor.lines = vec![
            "select *".to_string(),
            "from all_tables".to_string(),
            "where rownum < 10".to_string(),
        ];
        // Single-line selection: "all_tables".
        sess.editor_selection = Some(EditorSelection {
            anchor_row: 1,
            anchor_col: 5,
            cursor_row: 1,
            cursor_col: 15,
        });
        assert_eq!(sess.selected_text().as_deref(), Some("all_tables"));
        // Reversed endpoints give the same text.
        sess.editor_selection = Some(EditorSelection {
            anchor_row: 1,
            anchor_col: 15,
            cursor_row: 1,
            cursor_col: 5,
        });
        assert_eq!(sess.selected_text().as_deref(), Some("all_tables"));
        // Multi-line selection joins with newlines.
        sess.editor_selection = Some(EditorSelection {
            anchor_row: 0,
            anchor_col: 7,
            cursor_row: 1,
            cursor_col: 4,
        });
        assert_eq!(sess.selected_text().as_deref(), Some("*\nfrom"));
        // Empty selection yields nothing.
        sess.editor_selection = Some(EditorSelection {
            anchor_row: 0,
            anchor_col: 3,
            cursor_row: 0,
            cursor_col: 3,
        });
        assert_eq!(sess.selected_text(), None);
        // Deleting a range joins head and tail, parks cursor at start.
        sess.editor_selection = Some(EditorSelection {
            anchor_row: 0,
            anchor_col: 7,
            cursor_row: 1,
            cursor_col: 4,
        });
        assert!(sess.delete_selection());
        assert_eq!(sess.editor.lines[0], "select  all_tables");
        assert_eq!(sess.editor.lines.len(), 2);
        assert_eq!((sess.editor.cursor_row, sess.editor.cursor_col), (0, 7));
        assert_eq!(sess.editor_selection, None);
        assert!(!sess.delete_selection());
    }

    #[test]
    fn editor_vertical_move_onto_border_glyph_stays_on_boundary() {
        // Regression: crash from the screenshot — `delete` panicked at
        // `&line[cursor..]` with "byte index 1 is not a char boundary, it is
        // inside '│'". A vertical move kept the byte column (1) onto a line
        // starting with a 3-byte box glyph, then Delete sliced mid-char.
        let mut ed = SqlEditor::new();
        ed.lines = vec!["ab".to_string(), "│select".to_string()];
        ed.cursor_row = 0;
        ed.cursor_col = 1;
        ed.move_down();
        assert!(ed.lines[1].is_char_boundary(ed.cursor_col));
        // Must not panic.
        ed.delete();
        ed.backspace();
        ed.newline();
        ed.kill_line();
        for line in &ed.lines {
            assert!(line.is_char_boundary(ed.cursor_col.min(line.len())));
        }
    }

    fn fake_session_info(sid: i32, username: &str, status: &str) -> DbSessionInfo {
        DbSessionInfo {
            sid,
            serial: sid * 10,
            username: username.into(),
            osuser: format!("os_{}", username.to_ascii_lowercase()),
            status: status.into(),
            machine: format!("client-{}.corp", sid),
            ha_node: format!("1:orcl1@dbnode{}", (sid % 2) + 1),
            service_name: "PROD_RW".into(),
            inst_id: Some(1),
            program: "prog".into(),
            sql_id: String::new(),
            sql_child_number: None,
            logon_time: format!("2024-01-01 00:00:{:02}", sid.rem_euclid(60)),
        }
    }

    #[test]
    fn session_active_filter_toggles() {
        let mut sm = SessionManager::new();
        sm.sessions[0].session_list_cache = vec![
            fake_session_info(1, "SCOTT", "ACTIVE"),
            fake_session_info(2, "HR", "INACTIVE"),
            fake_session_info(3, "SYS", "active"),
        ];
        assert_eq!(sm.visible_session_list().len(), 3);
        sm.toggle_session_active_filter();
        assert!(sm.sessions[0].session_view_active_only);
        let visible = sm.visible_session_list();
        assert_eq!(visible.len(), 2);
        assert!(visible.iter().all(SessionManager::session_info_is_active));
        sm.toggle_session_active_filter();
        assert!(!sm.sessions[0].session_view_active_only);
        assert_eq!(sm.visible_session_list().len(), 3);
    }

    #[test]
    fn session_sort_cycles_columns() {
        let mut sm = SessionManager::new();
        sm.sessions[0].session_list_cache = vec![
            fake_session_info(30, "C", "INACTIVE"),
            fake_session_info(10, "A", "ACTIVE"),
            fake_session_info(20, "B", "ACTIVE"),
        ];
        // Unsorted = DB order.
        assert_eq!(
            sm.visible_session_list()
                .iter()
                .map(|s| s.sid)
                .collect::<Vec<_>>(),
            vec![30, 10, 20]
        );
        // 1st s sorts by 1st column (SID asc).
        sm.cycle_session_sort();
        assert_eq!(sm.sessions[0].session_view_sort_col, Some(0));
        assert_eq!(
            sm.visible_session_list()
                .iter()
                .map(|s| s.sid)
                .collect::<Vec<_>>(),
            vec![10, 20, 30]
        );
        // 2nd s sorts by 2nd column (Serial# asc — mirrors SID here).
        sm.cycle_session_sort();
        assert_eq!(sm.sessions[0].session_view_sort_col, Some(1));
        assert_eq!(
            sm.visible_session_list()
                .iter()
                .map(|s| s.sid)
                .collect::<Vec<_>>(),
            vec![10, 20, 30]
        );
        // 3rd s sorts by 3rd column (User asc).
        sm.cycle_session_sort();
        assert_eq!(sm.sessions[0].session_view_sort_col, Some(2));
        assert_eq!(
            sm.visible_session_list()
                .iter()
                .map(|s| s.username.clone())
                .collect::<Vec<_>>(),
            vec!["A", "B", "C"]
        );
        // Direction toggle reverses.
        sm.toggle_session_sort_dir();
        assert!(sm.sessions[0].session_view_sort_desc);
        assert_eq!(
            sm.visible_session_list()
                .iter()
                .map(|s| s.username.clone())
                .collect::<Vec<_>>(),
            vec!["C", "B", "A"]
        );
        // Cycling through the rest wraps back to unsorted (DB order).
        for _ in 2..SessionManager::SESSION_VIEW_COL_COUNT {
            sm.cycle_session_sort();
        }
        assert_eq!(sm.sessions[0].session_view_sort_col, None);
        assert_eq!(
            sm.visible_session_list()
                .iter()
                .map(|s| s.sid)
                .collect::<Vec<_>>(),
            vec![30, 10, 20]
        );
    }

    #[test]
    fn session_sort_supports_osuser_machine_and_ha_node() {
        let mut sm = SessionManager::new();
        let mut s1 = fake_session_info(1, "APP", "ACTIVE");
        s1.osuser = "zoe".into();
        s1.machine = "web-02".into();
        s1.ha_node = "2:prod2@exadb02".into();
        s1.service_name = "PROD_RO".into();

        let mut s2 = fake_session_info(2, "APP", "ACTIVE");
        s2.osuser = "alice".into();
        s2.machine = "web-01".into();
        s2.ha_node = "1:prod1@exadb01".into();
        s2.service_name = "PROD_RW".into();

        sm.sessions[0].session_list_cache = vec![s1, s2];

        // Col 3: OS User
        sm.sessions[0].session_view_sort_col = Some(3);
        sm.sessions[0].session_view_sort_desc = false;
        assert_eq!(
            sm.visible_session_list().iter().map(|s| s.osuser.as_str()).collect::<Vec<_>>(),
            vec!["alice", "zoe"]
        );

        // Col 4: Machine
        sm.sessions[0].session_view_sort_col = Some(4);
        assert_eq!(
            sm.visible_session_list().iter().map(|s| s.machine.as_str()).collect::<Vec<_>>(),
            vec!["web-01", "web-02"]
        );

        // Col 5: RAC/Node
        sm.sessions[0].session_view_sort_col = Some(5);
        assert_eq!(
            sm.visible_session_list().iter().map(|s| s.ha_node.as_str()).collect::<Vec<_>>(),
            vec!["1:prod1@exadb01", "2:prod2@exadb02"]
        );

        // Col 6: Service
        sm.sessions[0].session_view_sort_col = Some(6);
        assert_eq!(
            sm.visible_session_list().iter().map(|s| s.service_name.as_str()).collect::<Vec<_>>(),
            vec!["PROD_RO", "PROD_RW"]
        );
    }

    #[test]
    fn jump_perf_category_cycles_all_categories() {
        let mut sm = SessionManager::new();
        assert_eq!(sm.sessions[0].perf_cursor, 0); // Core
        sm.jump_perf_category(1);
        assert_eq!(sm.sessions[0].perf_cursor, 10); // Diagnostics
        sm.jump_perf_category(1);
        assert_eq!(sm.sessions[0].perf_cursor, 14); // OsHost
        sm.jump_perf_category(1);
        assert_eq!(sm.sessions[0].perf_cursor, 16); // Exadata
        sm.jump_perf_category(1);
        assert_eq!(sm.sessions[0].perf_cursor, 0); // Wraps back to Core
        sm.jump_perf_category(-1);
        assert_eq!(sm.sessions[0].perf_cursor, 16); // Wraps backwards to Exadata
    }

    #[test]
    fn poll_result_keeps_pending_query_until_final_script_statement() {
        let mut sm = SessionManager::new();
        let id = sm.sessions[0].id;
        sm.sessions[0].job_seq = 1;
        sm.sessions[0].pending_query = true;

        // Statement 1 of 2 finishes (`done = false`): session must stay pending.
        let r1 = QueryRow::notice("Statement 1", 1, 100);
        sm.result_tx.send((id, 1, r1, false)).unwrap();
        sm.poll_result();
        assert!(sm.sessions[0].pending_query);
        assert_eq!(sm.sessions[0].results.len(), 1);

        // Statement 2 of 2 finishes (`done = true`): pending_query clears.
        let r2 = QueryRow::notice("Statement 2", 1, 100);
        sm.result_tx.send((id, 1, r2, true)).unwrap();
        sm.poll_result();
        assert!(!sm.sessions[0].pending_query);
        assert_eq!(sm.sessions[0].results.len(), 2);
    }

    #[test]
    fn conn_dialog_cursor_right_clamps_stale_cursor_safely() {
        let mut dlg = ConnectionDialog {
            active_field: 1, // Host
            host: "äb".into(),
            cursor: 99, // stale / out-of-bounds
            ..ConnectionDialog::default()
        };
        dlg.cursor_right();
        assert_eq!(dlg.cursor, dlg.host.len());

        // Mid-char byte index snaps cleanly to a valid UTF-8 boundary.
        dlg.cursor = 1; // inside 2-byte 'ä'
        dlg.cursor_right();
        assert!(dlg.host.is_char_boundary(dlg.cursor));
    }

    #[test]
    fn execute_query_at_subdir_resolves_nested_relative_includes() {
        let dir = std::env::temp_dir().join(format!("frog_test_at_subdir_{}", std::process::id()));
        let sub = dir.join("subdir");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("part.sql"), "select 2 from dual;").unwrap();
        std::fs::write(sub.join("setup.sql"), "select 1 from dual;\n@@part.sql").unwrap();

        let mut sm = SessionManager::new();
        sm.sessions[0].query_history.clear();
        let script_directive = format!("@{}", sub.join("setup.sql").display());
        sm.execute_query(&script_directive);

        // Both statements from setup.sql and its sibling @@part.sql were expanded.
        assert_eq!(
            sm.sessions[0].query_history,
            vec!["select 1 from dual", "select 2 from dual"]
        );
        assert!(sm.sessions[0]
            .status_message
            .as_deref()
            .unwrap_or("")
            .contains("2 statements"));

        let _ = std::fs::remove_file(history_path());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_parser_ignores_inline_frog_comments_without_timestamp() {
        let raw = "-- frog@2026-11-27 12:00:00;\nSELECT 1\n-- frog@note inside sql\nFROM dual;\n\
                   -- frog@2026-11-27 12:01:00;\nSELECT 2 FROM dual;\n";
        let parsed = parse_history_contents(raw);
        assert_eq!(
            parsed,
            vec![
                "SELECT 1\n-- frog@note inside sql\nFROM dual",
                "SELECT 2 FROM dual"
            ]
        );
    }

    #[test]
    fn explorer_preview_sql_quotes_mixed_case_oracle_identifiers() {
        assert_eq!(
            SessionManager::explorer_preview_sql_diet(
                DbType::Oracle,
                "SCOTT",
                "myTable",
                "TABLE",
                None
            )
            .as_deref(),
            Some("SELECT * FROM SCOTT.\"myTable\"")
        );
        assert_eq!(
            SessionManager::explorer_preview_sql_diet(DbType::Oracle, "SCOTT", "EMP", "TABLE", None)
                .as_deref(),
            Some("SELECT * FROM SCOTT.EMP")
        );
    }

    #[test]
    fn history_scroll_tracks_cursor_into_view() {
        let mut sm = SessionManager::new();
        let sess = &mut sm.sessions[0];
        sess.query_history = (0..50).map(|i| format!("SELECT {}", i)).collect();
        sess.history_cursor = 49;
        sess.history_scroll = 0;
        sess.ensure_history_cursor_visible(10);
        assert_eq!(sess.history_scroll, 40);
        sess.history_cursor = 5;
        sess.ensure_history_cursor_visible(10);
        assert_eq!(sess.history_scroll, 5);
    }

    #[test]
    fn editor_dirty_tracks_edits_and_clears_on_file_ops() {
        let mut ed = SqlEditor::new();
        assert!(!ed.dirty);
        assert!(ed.file_path.is_none());
        ed.insert_char('x');
        assert!(ed.dirty);
        ed.mark_saved(None);
        assert!(!ed.dirty);
        ed.newline();
        assert!(ed.dirty);
        ed.load_file_text(PathBuf::from("/tmp/q.sql"), "select 1;\n");
        assert!(!ed.dirty);
        assert_eq!(ed.text(), "select 1;\n");
        assert_eq!(ed.file_name().as_deref(), Some("q.sql"));
        ed.backspace();
        assert!(ed.dirty);
        ed.mark_saved(None);
        assert!(!ed.dirty);
        // Undo of a clean buffer still marks work-in-progress.
        ed.undo();
        assert!(ed.dirty);
    }

    #[test]
    fn editor_open_save_roundtrip_and_guards() {
        let dir = std::env::temp_dir()
            .join(format!("frog_test_editor_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("q.sql");
        std::fs::write(&file, "select 1;\nselect 2;\n").unwrap();

        let mut sm = SessionManager::new();
        let msg = sm
            .editor_open_file(&file.to_string_lossy())
            .expect("open");
        assert!(msg.contains("2 lines"));
        assert!(!sm.sessions[0].editor.dirty);
        assert_eq!(
            sm.sessions[0].editor.file_path.as_ref().unwrap(),
            &file
        );
        sm.sessions[0].editor.insert_char('x');
        assert!(sm.sessions[0].editor.dirty);
        assert!(sm.any_dirty());

        // Save reuses the path and clears dirty.
        let msg = sm.editor_save_file(None).expect("save");
        assert!(msg.contains("Saved"));
        assert!(!sm.sessions[0].editor.dirty);
        let back = std::fs::read_to_string(&file).unwrap();
        assert!(back.contains('x'));

        // Save-as adopts the new path.
        let other = dir.join("sub").join("r.sql");
        let msg = sm
            .editor_save_file(Some(&other.to_string_lossy()))
            .expect("save-as");
        assert!(msg.contains("r.sql"));
        assert_eq!(
            sm.sessions[0].editor.file_path.as_ref().unwrap(),
            &other
        );
        assert!(other.exists());

        // Binary files are rejected, missing files error, `~`/relative
        // expansion resolves against CWD.
        let bin = dir.join("b.sql");
        std::fs::write(&bin, b"select\x001;").unwrap();
        assert!(sm.editor_open_file(&bin.to_string_lossy()).is_err());
        assert!(sm.editor_open_file(&dir.join("nope.sql").to_string_lossy()).is_err());
        let rel = SessionManager::expand_editor_path("rel.sql");
        assert!(rel.ends_with("rel.sql"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn editor_save_writes_through_symlinks_and_keeps_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("frog_test_symlink_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.sql");
        std::fs::write(&real, "select 1;\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link.sql");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut sm = SessionManager::new();
        sm.editor_open_file(&link.to_string_lossy()).unwrap();
        sm.sessions[0].editor.insert_char('x');
        sm.editor_save_file(None).unwrap();

        // The symlink survives (the atomic rename must not replace it) and
        // the edit landed in the real target.
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert!(std::fs::read_to_string(&real).unwrap().contains('x'));
        // 0600 survives the temp+rename swap (a sensitive SQL file must not
        // silently become 0644).
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn editor_new_file_resets_buffer() {
        let mut sm = SessionManager::new();
        sm.sessions[0].editor.insert_char('a');
        sm.sessions[0].editor.file_path = Some(PathBuf::from("/tmp/x.sql"));
        assert!(sm.sessions[0].editor.dirty);
        sm.editor_new_file();
        assert_eq!(sm.sessions[0].editor.text(), "");
        assert!(!sm.sessions[0].editor.dirty);
        assert!(sm.sessions[0].editor.file_path.is_none());
    }

    fn sample_table() -> QueryRow {
        QueryRow {
            columns: vec!["A".into(), "B".into(), "C".into()],
            rows: vec![
                vec!["a1".into(), "b1".into(), "c1".into()],
                vec!["a2".into(), "b2".into(), "c2".into()],
            ],
            truncated: true,
            elapsed_ms: 7,
            is_error: false,
            error_msg: None,
            rows_affected: None,
            page_offset: 0,
            page_size: 100,
            byte_count: 12,
            total_fetched: 2,
            raw_meta: Default::default(),
        }
    }

    #[test]
    fn transpose_query_row_swaps_rows_and_columns() {
        let t = transpose_query_row(&sample_table());
        assert_eq!(t.columns, vec!["Column", "Row 1", "Row 2"]);
        assert_eq!(
            t.rows,
            vec![
                vec!["A".to_string(), "a1".to_string(), "a2".to_string()],
                vec!["B".to_string(), "b1".to_string(), "b2".to_string()],
                vec!["C".to_string(), "c1".to_string(), "c2".to_string()],
            ]
        );
        // Flags survive the view transform.
        assert!(t.truncated);
        assert_eq!(t.elapsed_ms, 7);
        assert!(!t.is_error);
        // Paging fields still describe the source rows (Ctrl+F pages those).
        assert_eq!(t.page_size, 100);
    }

    #[test]
    fn transpose_handles_ragged_and_empty_tables() {
        // Ragged rows pad with empty strings, never panic.
        let mut ragged = sample_table();
        ragged.rows[1].pop();
        let t = transpose_query_row(&ragged);
        assert_eq!(t.rows[2], vec!["C", "c1", ""]);
        // Zero data rows still lists the column names.
        let mut empty = sample_table();
        empty.rows.clear();
        let t = transpose_query_row(&empty);
        assert_eq!(t.columns, vec!["Column"]);
        assert_eq!(t.rows.len(), 3);
        assert_eq!(t.rows[0], vec!["A"]);
    }

    #[test]
    fn transpose_differences_only_keeps_varying_columns() {
        let mut qr = sample_table();
        // Column B is identical in every loaded row; A and C still differ.
        qr.rows[0][1] = "same".into();
        qr.rows[1][1] = "same".into();
        let t = transpose_query_row_filtered(&qr, true);
        // Header row (Column + one column per source row) is untouched.
        assert_eq!(t.columns, vec!["Column", "Row 1", "Row 2"]);
        assert_eq!(
            t.rows,
            vec![
                vec!["A".to_string(), "a1".to_string(), "a2".to_string()],
                vec!["C".to_string(), "c1".to_string(), "c2".to_string()],
            ]
        );
        assert_eq!(t.total_fetched, 2);
        // The unfiltered transpose still shows every source column.
        assert_eq!(transpose_query_row(&qr).rows.len(), 3);
    }

    #[test]
    fn transpose_differences_only_handles_empty_and_single_row_tables() {
        // All values identical -> header stays, no data rows remain.
        let mut all_same = sample_table();
        for row in &mut all_same.rows {
            row.fill("same".into());
        }
        let t = transpose_query_row_filtered(&all_same, true);
        assert_eq!(t.columns, vec!["Column", "Row 1", "Row 2"]);
        assert!(t.rows.is_empty());
        // One source row has nothing to compare; keep every column.
        let mut one_row = sample_table();
        one_row.rows.truncate(1);
        let t = transpose_query_row_filtered(&one_row, true);
        assert_eq!(t.rows.len(), 3);
        // No rows at all also keeps the column-name rows.
        let mut none = sample_table();
        none.rows.clear();
        let t = transpose_query_row_filtered(&none, true);
        assert_eq!(t.rows.len(), 3);
    }

    #[test]
    fn transpose_differences_only_treats_ragged_cells_as_empty() {
        let mut qr = sample_table();
        // B is empty in row 1 and missing (=> empty) in row 2, so B is
        // filtered; C is c1 vs missing and still varies.
        qr.rows[0][1] = String::new();
        qr.rows[1].truncate(1);
        let t = transpose_query_row_filtered(&qr, true);
        assert!(!t.rows.iter().any(|r| r[0] == "B"));
        assert!(t.rows.iter().any(|r| r[0] == "C"));
    }

    #[test]
    fn displayed_results_borrows_normal_and_owns_transposed() {
        let mut sm = SessionManager::new();
        sm.sessions[0].results.push(sample_table());
        // Normal view borrows (no copy).
        let normal = sm.sessions[0].displayed_results(false, false).unwrap();
        assert_eq!(normal.columns, sample_table().columns);
        // Transposed view is owned with swapped dims.
        let transposed = sm.sessions[0].displayed_results(true, false).unwrap();
        assert_eq!(transposed.columns.len(), 3); // Column + 2 rows
        assert_eq!(transposed.rows.len(), 3); // 3 original columns
        assert_eq!(transposed.rows[0][0], "A");
        // Errors and empty results never transpose.
        sm.sessions[0].results.push(QueryRow::error("boom".to_string(), 1, 0, 100));
        let err = sm.sessions[0].displayed_results(true, false).unwrap();
        assert!(err.is_error);
    }

    #[test]
    fn selected_cells_follow_the_transposed_view() {
        let mut sm = SessionManager::new();
        sm.sessions[0].results.push(sample_table());
        // Header "Row 1" + first two data rows of the transposed view:
        // columns Column..Row 1, rows 0..1 (A-row, B-row).
        sm.sessions[0].table_selection = Some(TableSelection {
            anchor_row: None,
            anchor_col: 0,
            cursor_row: Some(1),
            cursor_col: 1,
        });
        let (header, rows) = sm.sessions[0].selected_table_cells(true, false).unwrap();
        assert_eq!(header, vec!["Column", "Row 1"]);
        assert_eq!(
            rows,
            vec![
                vec!["A", "a1"],
                vec!["B", "b1"],
            ]
        );
        // Same rect on the raw view gives different cells.
        let (raw_header, _) = sm.sessions[0].selected_table_cells(false, false).unwrap();
        assert_eq!(raw_header, vec!["A", "B"]);
    }

    #[test]
    fn selected_cells_and_copy_follow_the_differences_view() {
        let mut sm = SessionManager::new();
        let mut qr = sample_table();
        for row in &mut qr.rows {
            row[1] = "same".into(); // B no longer differs
        }
        sm.sessions[0].results.push(qr);
        // Select the header + first filtered data row (A).
        sm.sessions[0].table_selection = Some(TableSelection {
            anchor_row: None,
            anchor_col: 0,
            cursor_row: Some(0),
            cursor_col: 1,
        });
        let (header, rows) = sm.sessions[0].selected_table_cells(true, true).unwrap();
        assert_eq!(header, vec!["Column", "Row 1"]);
        assert_eq!(rows, vec![vec!["A", "a1"]]);
        assert_eq!(
            sm.sessions[0].selected_table_text(true, true).as_deref(),
            Some("Column\tRow 1\nA\ta1")
        );
    }

    #[test]
    fn f2_sql_preload_is_debounced_and_cancels_in_flight() {
        let mut sm = SessionManager::new();
        // Fresh default: 180s auto-refresh (0 = manual only still).
        assert_eq!(sm.session_refresh_secs, 180);
        sm.sessions[0].mode = SessionMode::SessionView;
        // No-op outside SessionView.
        sm.sessions[0].mode = SessionMode::Query;
        sm.schedule_selected_sql();
        assert!(sm.sessions[0].sql_debounce_until.is_none());
        sm.sessions[0].mode = SessionMode::SessionView;
        // Schedule invalidates any in-flight load via sql_req bump.
        let before = sm.sessions[0].sql_req;
        sm.sessions[0].sql_loading = true;
        sm.schedule_selected_sql();
        assert!(sm.sessions[0].sql_req == before.wrapping_add(1));
        assert!(!sm.sessions[0].sql_loading);
        assert!(sm.sessions[0].sql_debounce_until.is_some());
        // Not due yet: nothing fires, debounce stays armed.
        sm.fire_due_sql();
        assert!(sm.sessions[0].sql_debounce_until.is_some());
        // Expired deadline with no connection: load attempt clears the
        // debounce and records the failure (no panic, no thread needed
        // beyond the early return).
        sm.sessions[0].sql_debounce_until =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
        sm.sessions[0].sql_loading = false;
        sm.fire_due_sql();
        assert!(sm.sessions[0].sql_debounce_until.is_none());
    }

    #[test]
    fn table_selection_clamp_preserves_reverse_diagonal_columns() {
        let sel = TableSelection {
            anchor_row: Some(5),
            anchor_col: 1,
            cursor_row: Some(1),
            cursor_col: 4,
        };
        let clamped = sel.clamp(10, 6).unwrap();
        assert_eq!(clamped, ((Some(1), 1), (Some(5), 4)));
    }

    #[test]
    fn editor_visual_col_set_text_insert_str_and_clear_line() {
        let mut ed = SqlEditor::new();
        ed.set_text("SELECT 'é'\r\nFROM dual\rWHERE 1=1");
        assert_eq!(ed.lines, vec!["SELECT 'é'", "FROM dual", "WHERE 1=1"]);
        // Mid-codepoint byte index inside 'é' must not panic.
        let _ = ed.visual_col(0, 9);
        // Single-step undo for multi-char insert_str and clear_line.
        ed.dirty = false;
        ed.cursor_row = 0;
        ed.cursor_col = ed.lines[0].len();
        ed.insert_str(" -- note\nAND 2=2");
        assert!(ed.dirty);
        assert_eq!(ed.lines.len(), 4);
        ed.undo();
        assert_eq!(ed.lines.len(), 3);

        ed.dirty = false;
        ed.cursor_row = 0;
        ed.clear_line();
        assert!(ed.dirty);
        assert_eq!(ed.lines[0], "");
        ed.undo();
        assert_eq!(ed.lines[0], "SELECT 'é'");
    }

    #[test]
    fn conn_dialog_debug_redacts_password() {
        let dlg = ConnectionDialog {
            password: "top_secret_pw".into(),
            ..Default::default()
        };
        let dbg = format!("{:?}", dlg);
        assert!(!dbg.contains("top_secret_pw"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn editor_move_to_start_end_and_kills() {
        let mut ed = SqlEditor::new();
        ed.set_text("select foo, bar\nfrom café\nwhere 1=1");

        ed.move_to_end();
        assert_eq!((ed.cursor_row, ed.cursor_col), (2, "where 1=1".len()));
        // kill_line at EOF is a no-op and does not pollute undo.
        ed.dirty = false;
        assert_eq!(ed.kill_line(), "");
        assert!(!ed.dirty);

        ed.move_to_start();
        assert_eq!((ed.cursor_row, ed.cursor_col), (0, 0));
        assert_eq!(ed.kill_word_backward(), "");

        // Forward kill word (Emacs M-d semantics: stops before trailing separators).
        assert_eq!(ed.kill_word_forward(), "select");
        assert_eq!(ed.lines[0], " foo, bar");
        assert_eq!(ed.kill_word_forward(), " foo");
        assert_eq!(ed.lines[0], ", bar");
        assert_eq!(ed.kill_word_forward(), ", bar");
        assert_eq!(ed.lines[0], "");

        // kill_line at EOL joins next line and returns newline.
        assert_eq!(ed.kill_line(), "\n");
        assert_eq!(ed.lines[0], "from café");
        // Kill across Unicode word.
        ed.move_to_line_end();
        assert_eq!(ed.kill_word_backward(), "café");
        assert_eq!(ed.lines[0], "from ");
        assert!(ed.undo());
        assert_eq!(ed.lines[0], "from café");
        assert_eq!(ed.cursor_col, "from café".len());
    }
}
