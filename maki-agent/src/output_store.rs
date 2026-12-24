use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use grep_regex::RegexMatcherBuilder;
use grep_searcher::{Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tracing::warn;

pub const MAX_SEARCH_RESULT_BYTES: usize = 8 * 1024;
pub const DEFAULT_SEARCH_LIMIT: usize = 80;

const RESULT_HINT_RESERVE_BYTES: usize = 160;
const RESULT_BODY_BYTES: usize = MAX_SEARCH_RESULT_BYTES - RESULT_HINT_RESERVE_BYTES;
const MAX_JSON_PARSE_BYTES: usize = 4 * 1024 * 1024;
const PRETTY_JSON_MIN_BYTES: usize = 2 * 1024;
const PRETTY_JSON_MAX_LINES: usize = 3;
const MAX_PREVIEW_KEYS: usize = 20;
const MIN_MARKDOWN_HEADINGS: usize = 2;
const MAX_HEADING_LEVEL: usize = 6;
const OUTLINE_HEADINGS: usize = 40;
const PLAIN_HEAD_LINES: usize = 15;
const PLAIN_TAIL_LINES: usize = 15;
const DIAGNOSTIC_LINES: usize = 10;
const BYTES_PER_ESTIMATED_TOKEN: usize = 4;
const PERCENT_SCALE: u128 = 100;
const CHUNK_TARGET_LINES: usize = 40;
const CHUNK_TOLERANCE_LINES: usize = 10;
const CONTEXT_LINES: usize = 2;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const CACHE_SESSIONS: usize = 32;
const BM25_K1: f64 = 1.5;
const BM25_B: f64 = 0.75;
const KIB: usize = 1024;
const MIB: usize = KIB * KIB;
const MANIFEST_FILE: &str = "manifest.jsonl";
const ID_PREFIX: &str = "out_";
const ARTIFACT_EXT: &str = "txt";
const ARCHIVED_RESULT: &str = "progressive_compaction";
const FULL_OUTPUT_MARKER: &str = "Full output: ";
const FULL_OUTPUT_SCAN_LINES: usize = 4;
const LIST_TARGET: &str = "list";
const SEARCH_TOOL_NAME: &str = "output_search";
const NO_STORED_OUTPUTS: &str = "No stored outputs for this session.";
const NO_MATCHES: &str = "No matches for query.";
const NO_REGEX_MATCHES: &str = "No matches for regex.";
const TRUNCATED_HINT: &str = "[output truncated; raise limit or narrow the query]";
const LINE_TRUNCATED: &str = " [line truncated]";
const PAGE_STORED_MARKER: &str = "Page stored as ";
const STORED_STUB_MARKER: &str = "[Output stored as ";
const FENCE_MIN_LEN: usize = 3;
const MAX_LINKED_PREVIEW_BYTES: usize = 256 * KIB;
const LINKED_PREVIEW_EDGE_BYTES: usize = 64 * KIB;
const LINKED_PREVIEW_SEPARATOR: &str = "\n...\n";
const NOT_A_REGULAR_FILE: &str = "linked output must be a regular file";
pub const COMPACTION_MANIFEST_HEADER: &str =
    "Stored tool outputs still available via `output_search`:";
pub const MAX_COMPACTION_MANIFEST_BYTES: usize = 2 * KIB;
const COMPACTION_MANIFEST_FOOTER: &str = "Use `output_search` with `ref=\"out_XX\"` or `query=\"...\"` to inspect any of them without rerunning.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputKind {
    Json,
    Markdown,
    Plain,
}

impl OutputKind {
    fn label(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Markdown => "markdown",
            Self::Plain => "plain",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestEntry {
    pub id: String,
    pub tool: String,
    pub call_id: String,
    pub bytes: usize,
    pub lines: usize,
    pub kind: OutputKind,
    pub path: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct SpillPolicy<'a> {
    pub threshold_bytes: usize,
    pub threshold_lines: usize,
    pub preview_bytes: usize,
    pub exclude_tools: &'a [String],
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SpillLimits {
    pub threshold_tokens: usize,
    pub remaining_context_percent: u32,
    pub remaining_context_tokens: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillResult {
    pub id: String,
    pub stub: String,
    pub bytes: usize,
    pub lines: usize,
    pub annotation: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct OutputQuery {
    pub target: Option<String>,
    pub query: Option<String>,
    pub regex: bool,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Debug, Error)]
pub enum OutputStoreError {
    #[error("output store I/O failed at {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("no stored output with ref `{0}`")]
    NotFound(String),
    #[error("search query must not be empty")]
    EmptyQuery,
    #[error("invalid regex `{pattern}`: {source}")]
    InvalidRegex {
        pattern: String,
        #[source]
        source: grep_regex::Error,
    },
    #[error("failed to encode manifest entry: {0}")]
    Encode(#[from] serde_json::Error),
}

static SPILL_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(Mutex::default);
static OUTPUT_CACHE: LazyLock<Mutex<OutputCache>> = LazyLock::new(Mutex::default);
#[cfg(test)]
static ARTIFACT_READS: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(Mutex::default);

pub fn should_spill(tool: &str, text: &str, policy: &SpillPolicy<'_>) -> bool {
    if policy.threshold_bytes == 0
        || policy
            .exclude_tools
            .iter()
            .any(|excluded| excluded.as_str() == tool)
    {
        return false;
    }
    text.len() > policy.threshold_bytes
        || (policy.threshold_lines > 0 && text.lines().nth(policy.threshold_lines).is_some())
}

pub fn should_spill_with_limits(
    tool: &str,
    text: &str,
    policy: &SpillPolicy<'_>,
    limits: &SpillLimits,
) -> bool {
    if policy.threshold_bytes == 0 || policy.exclude_tools.iter().any(|excluded| excluded == tool) {
        return false;
    }
    let estimated_tokens = text.len().div_ceil(BYTES_PER_ESTIMATED_TOKEN);
    should_spill(tool, text, policy)
        || (limits.threshold_tokens > 0 && estimated_tokens > limits.threshold_tokens)
        || (limits.remaining_context_percent > 0
            && limits.remaining_context_tokens.is_some_and(|remaining| {
                estimated_tokens as u128 * PERCENT_SCALE
                    > remaining as u128 * u128::from(limits.remaining_context_percent)
            }))
}

pub(crate) fn archive_tool_result(
    outputs_dir: &Path,
    call_id: &str,
    text: &str,
    preview_bytes: usize,
) -> Result<SpillResult, OutputStoreError> {
    store_output(
        outputs_dir,
        ARCHIVED_RESULT,
        call_id,
        text,
        false,
        preview_bytes,
    )
}

pub fn store_output(
    outputs_dir: &Path,
    tool: &str,
    call_id: &str,
    text: &str,
    is_markdown: bool,
    preview_bytes: usize,
) -> Result<SpillResult, OutputStoreError> {
    let dir_lock = spill_lock(outputs_dir);
    let _guard = lock_or_recover(&dir_lock);
    fs::create_dir_all(outputs_dir).map_err(|source| io_error(outputs_dir, source))?;
    let manifest_path = outputs_dir.join(MANIFEST_FILE);
    let entries = read_manifest(&manifest_path)?;
    let archive = tool == ARCHIVED_RESULT;
    let (kind, value) = if archive {
        (OutputKind::Plain, None)
    } else {
        detect_kind(text, is_markdown)
    };
    if archive
        && let Some(entry) = entries.iter().rev().find(|entry| {
            entry.tool == tool
                && entry.call_id == call_id
                && entry.bytes == text.len()
                && entry.path == format!("{}.{ARTIFACT_EXT}", entry.id)
                && Path::new(&entry.path).components().count() == 1
        })
    {
        let path = outputs_dir.join(&entry.path);
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
            && fs::read(&path).is_ok_and(|saved| saved == text.as_bytes())
        {
            return Ok(spill_result(
                outputs_dir,
                entry,
                &plain_preview(text, preview_bytes),
            ));
        }
    }
    if !archive
        && let Some(entry) =
            existing_output_ref(text).and_then(|id| entries.iter().find(|entry| entry.id == id))
    {
        let preview = build_preview(kind, value.as_ref(), text, preview_bytes);
        return Ok(spill_result(outputs_dir, entry, &preview));
    }

    let id = next_id(&entries);
    let linked = if archive {
        None
    } else {
        linked_output(text).and_then(|path| file_stats(&path).ok().map(|stats| (path, stats)))
    };
    let (artifact, bytes, lines, content) = match linked {
        Some((path, (bytes, lines))) => (
            path.to_string_lossy().into_owned(),
            bytes,
            lines,
            Cow::Borrowed(text),
        ),
        None => {
            let body = match (kind, value.as_ref()) {
                (OutputKind::Json, Some(json))
                    if text.len() > PRETTY_JSON_MIN_BYTES
                        && count_lines(text) <= PRETTY_JSON_MAX_LINES =>
                {
                    Cow::Owned(serde_json::to_string_pretty(json)?)
                }
                _ => Cow::Borrowed(text),
            };
            let name = format!("{id}.{ARTIFACT_EXT}");
            let artifact_path = outputs_dir.join(&name);
            fs::write(&artifact_path, body.as_bytes())
                .map_err(|source| io_error(&artifact_path, source))?;
            (name, body.len(), count_lines(&body), body)
        }
    };

    let entry = ManifestEntry {
        id: id.clone(),
        tool: tool.to_string(),
        call_id: call_id.to_string(),
        bytes,
        lines,
        kind,
        path: artifact,
        created_at: now_secs(),
    };
    append_manifest(&manifest_path, &entry)?;

    let preview = build_preview(kind, value.as_ref(), &content, preview_bytes);
    Ok(spill_result(outputs_dir, &entry, &preview))
}

pub fn store_linked_output(
    outputs_dir: &Path,
    tool: &str,
    call_id: &str,
    file_path: &Path,
    is_markdown: bool,
    preview_bytes: usize,
) -> Result<SpillResult, OutputStoreError> {
    let meta = fs::metadata(file_path).map_err(|source| io_error(file_path, source))?;
    if !meta.is_file() {
        return Err(io_error(
            file_path,
            io::Error::new(io::ErrorKind::InvalidInput, NOT_A_REGULAR_FILE),
        ));
    }
    let (bytes, lines) = file_stats(file_path).map_err(|source| io_error(file_path, source))?;
    let sample = preview_sample(file_path, bytes).map_err(|source| io_error(file_path, source))?;

    let dir_lock = spill_lock(outputs_dir);
    let _guard = lock_or_recover(&dir_lock);
    fs::create_dir_all(outputs_dir).map_err(|source| io_error(outputs_dir, source))?;
    let manifest_path = outputs_dir.join(MANIFEST_FILE);
    let entries = read_manifest(&manifest_path)?;
    let (kind, value) = detect_kind(&sample, is_markdown);
    let entry = ManifestEntry {
        id: next_id(&entries),
        tool: tool.to_string(),
        call_id: call_id.to_string(),
        bytes,
        lines,
        kind,
        path: file_path.to_string_lossy().into_owned(),
        created_at: now_secs(),
    };
    append_manifest(&manifest_path, &entry)?;

    let preview = build_preview(kind, value.as_ref(), &sample, preview_bytes);
    Ok(spill_result(outputs_dir, &entry, &preview))
}

fn append_manifest(manifest_path: &Path, entry: &ManifestEntry) -> Result<(), OutputStoreError> {
    let mut line = serde_json::to_string(entry)?;
    line.push('\n');
    let mut manifest = OpenOptions::new()
        .create(true)
        .append(true)
        .open(manifest_path)
        .map_err(|source| io_error(manifest_path, source))?;
    manifest
        .write_all(line.as_bytes())
        .map_err(|source| io_error(manifest_path, source))
}

fn spill_result(outputs_dir: &Path, entry: &ManifestEntry, preview: &str) -> SpillResult {
    let size = human_bytes(entry.bytes);
    let id = &entry.id;
    let lines = entry.lines;
    SpillResult {
        annotation: format!("stored as {id} ({size})"),
        stub: format!(
            "[Output stored as {id} ({}, {size}, {lines} lines)]\n{preview}\n{}",
            entry.tool,
            search_hint(id)
        ),
        id: id.clone(),
        bytes: entry.bytes,
        lines,
        path: resolve_artifact(outputs_dir, &entry.path),
    }
}

pub fn format_compaction_manifest(outputs_dir: &Path) -> Option<String> {
    let entries = read_manifest(&outputs_dir.join(MANIFEST_FILE)).ok()?;
    if entries.is_empty() {
        return None;
    }
    let frame_bytes = COMPACTION_MANIFEST_HEADER.len() + COMPACTION_MANIFEST_FOOTER.len() + 2;
    let kept = kept_rows(&entries, MAX_COMPACTION_MANIFEST_BYTES - frame_bytes);
    let omitted = entries.len() - kept.len();
    let mut out = COMPACTION_MANIFEST_HEADER.to_string();
    if omitted > 0 {
        out.push('\n');
        out.push_str(&omitted_note(omitted));
    }
    for row in kept.iter().rev() {
        out.push('\n');
        out.push_str(row);
    }
    out.push('\n');
    out.push_str(COMPACTION_MANIFEST_FOOTER);
    Some(out)
}

fn kept_rows(entries: &[ManifestEntry], budget: usize) -> Vec<String> {
    let mut used = 0;
    let mut rows = Vec::<String>::new();
    for entry in entries.iter().rev() {
        let row = format!(
            "- {} ({}, {}, {} lines, {})",
            entry.id,
            entry.tool,
            human_bytes(entry.bytes),
            entry.lines,
            entry.kind.label()
        );
        if used + row.len() + 1 > budget {
            used += omitted_note(entries.len()).len() + 1;
            while used > budget
                && let Some(oldest) = rows.pop()
            {
                used -= oldest.len() + 1;
            }
            break;
        }
        used += row.len() + 1;
        rows.push(row);
    }
    rows
}

fn omitted_note(omitted: usize) -> String {
    format!(
        "[{omitted} earlier stored outputs omitted; use {SEARCH_TOOL_NAME} with ref=\"{LIST_TARGET}\" to see all]"
    )
}

pub fn query_outputs(outputs_dir: &Path, query: &OutputQuery) -> Result<String, OutputStoreError> {
    let index = load_index(outputs_dir)?;
    if index.outputs.is_empty() {
        return Ok(NO_STORED_OUTPUTS.to_string());
    }
    let target = query.target.as_deref().filter(|t| *t != LIST_TARGET);
    match query.query.as_deref() {
        None => match target {
            None => Ok(list_outputs(&index)),
            Some(id) => windowed_read(&index, id, query),
        },
        Some(text) => {
            let text = text.trim();
            if text.is_empty() {
                return Err(OutputStoreError::EmptyQuery);
            }
            if query.regex {
                regex_search(&index, target, text, query)
            } else {
                bm25_search(&index, target, text, query)
            }
        }
    }
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn io_error(path: &Path, source: io::Error) -> OutputStoreError {
    OutputStoreError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn spill_lock(outputs_dir: &Path) -> Arc<Mutex<()>> {
    let mut locks = lock_or_recover(&SPILL_LOCKS);
    Arc::clone(locks.entry(outputs_dir.to_path_buf()).or_default())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn count_lines(text: &str) -> usize {
    text.lines().count()
}

fn read_manifest(manifest_path: &Path) -> Result<Vec<ManifestEntry>, OutputStoreError> {
    let content = match fs::read_to_string(manifest_path) {
        Ok(content) => content,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(io_error(manifest_path, source)),
    };
    Ok(content
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .filter_map(
            |(index, line)| match serde_json::from_str::<ManifestEntry>(line) {
                Ok(entry) => Some(entry),
                Err(source) => {
                    warn!(
                        manifest = %manifest_path.display(),
                        line = index + 1,
                        error = %source,
                        "skipping malformed output manifest line"
                    );
                    None
                }
            },
        )
        .collect())
}

fn next_id(entries: &[ManifestEntry]) -> String {
    let max = entries
        .iter()
        .filter_map(|entry| entry.id.strip_prefix(ID_PREFIX)?.parse::<usize>().ok())
        .max()
        .unwrap_or(0);
    format!("{ID_PREFIX}{:02}", max + 1)
}

fn linked_output(text: &str) -> Option<PathBuf> {
    text.lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(FULL_OUTPUT_SCAN_LINES)
        .find_map(|line| line.trim().strip_prefix(FULL_OUTPUT_MARKER))
        .map(|path| PathBuf::from(path.trim()))
        .filter(|path| path.is_file())
}

fn existing_output_ref(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .and_then(stored_ref_in_line)
}

fn stored_ref_in_line(line: &str) -> Option<&str> {
    [FULL_OUTPUT_MARKER, PAGE_STORED_MARKER, STORED_STUB_MARKER]
        .iter()
        .find_map(|marker| line.strip_prefix(marker))
        .and_then(leading_output_id)
}

fn leading_output_id(text: &str) -> Option<&str> {
    let digits = text.strip_prefix(ID_PREFIX)?;
    let len = digits.bytes().take_while(u8::is_ascii_digit).count();
    let ends_cleanly = !digits[len..].starts_with(|c: char| c.is_alphanumeric() || c == '_');
    (len > 0 && ends_cleanly).then(|| &text[..ID_PREFIX.len() + len])
}

fn file_stats(path: &Path) -> io::Result<(usize, usize)> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut bytes = 0;
    let mut newlines = 0;
    let mut last_byte = None;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let len = chunk.len();
        bytes += len;
        newlines += chunk.iter().filter(|&&byte| byte == b'\n').count();
        last_byte = chunk.last().copied();
        reader.consume(len);
    }
    let unterminated = usize::from(last_byte.is_some_and(|byte| byte != b'\n'));
    Ok((bytes, newlines + unterminated))
}

fn preview_sample(path: &Path, bytes: usize) -> io::Result<String> {
    let mut file = File::open(path)?;
    if bytes <= MAX_LINKED_PREVIEW_BYTES {
        let mut content = Vec::with_capacity(bytes);
        file.read_to_end(&mut content)?;
        return Ok(String::from_utf8_lossy(&content).into_owned());
    }
    let mut head = vec![0; LINKED_PREVIEW_EDGE_BYTES];
    file.read_exact(&mut head)?;
    file.seek(SeekFrom::End(-(LINKED_PREVIEW_EDGE_BYTES as i64)))?;
    let mut tail = vec![0; LINKED_PREVIEW_EDGE_BYTES];
    file.read_exact(&mut tail)?;
    Ok(format!(
        "{}{LINKED_PREVIEW_SEPARATOR}{}",
        String::from_utf8_lossy(&head),
        String::from_utf8_lossy(&tail)
    ))
}

fn detect_kind(text: &str, is_markdown: bool) -> (OutputKind, Option<Value>) {
    let trimmed = text.trim();
    if text.len() <= MAX_JSON_PARSE_BYTES
        && (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(value) = serde_json::from_str::<Value>(trimmed)
    {
        return (OutputKind::Json, Some(value));
    }
    if is_markdown || headings(text, true).len() >= MIN_MARKDOWN_HEADINGS {
        (OutputKind::Markdown, None)
    } else {
        (OutputKind::Plain, None)
    }
}

fn heading_level(line: &str) -> Option<usize> {
    let level = line.bytes().take_while(|&byte| byte == b'#').count();
    ((1..=MAX_HEADING_LEVEL).contains(&level) && line.as_bytes().get(level) == Some(&b' '))
        .then_some(level)
}

/// In `prose` mode a `#` line only counts at the start of the text or under a
/// blank line, so `# comment` lines in code never make it Markdown.
fn headings(content: &str, prose: bool) -> Vec<(usize, usize, &str)> {
    let mut fence = None;
    let mut found = Vec::new();
    let mut after_blank = true;
    for (index, line) in content.lines().enumerate() {
        match fence {
            Some((marker, len)) => {
                if fence_closes(line, marker, len) {
                    fence = None;
                }
            }
            None => match fence_open(line) {
                Some(open) => fence = Some(open),
                None => {
                    if let Some(level) = heading_level(line).filter(|_| !prose || after_blank) {
                        found.push((index + 1, level, line));
                    }
                }
            },
        }
        after_blank = line.trim().is_empty();
    }
    found
}

fn fence_open(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    let marker = trimmed.chars().next().filter(|&c| c == '`' || c == '~')?;
    let len = trimmed.chars().take_while(|&c| c == marker).count();
    (len >= FENCE_MIN_LEN).then_some((marker, len))
}

fn fence_closes(line: &str, marker: char, min_len: usize) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= min_len && trimmed.chars().all(|c| c == marker)
}

fn human_bytes(bytes: usize) -> String {
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KB", bytes as f64 / KIB as f64)
    } else {
        format!("{:.1} MB", bytes as f64 / MIB as f64)
    }
}

fn search_hint(id: &str) -> String {
    format!(
        "Use `{SEARCH_TOOL_NAME}` with ref=\"{id}\" (query=\"...\" or offset/limit) to inspect."
    )
}

fn prefix_within(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn suffix_within(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn build_preview(kind: OutputKind, value: Option<&Value>, content: &str, budget: usize) -> String {
    match (kind, value) {
        (OutputKind::Json, Some(value)) => json_preview(value, content, budget),
        (OutputKind::Markdown, _) => markdown_preview(content, budget),
        _ => plain_preview(content, budget),
    }
}

fn json_preview(value: &Value, content: &str, budget: usize) -> String {
    let head = format!("Preview ({}):\n", json_summary(value, budget));
    if head.len() >= budget {
        return prefix_within(content, budget).to_owned();
    }
    let body = prefix_within(content, budget - head.len());
    format!("{head}{body}")
}

fn json_summary(value: &Value, budget: usize) -> String {
    let keys = |map: &serde_json::Map<String, Value>| {
        map.keys()
            .take(MAX_PREVIEW_KEYS)
            .map(|key| prefix_within(key, budget))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match value {
        Value::Array(items) => {
            let item_keys = items
                .first()
                .and_then(Value::as_object)
                .map(keys)
                .unwrap_or_default();
            format!("JSON array: {} items, item keys=[{item_keys}]", items.len())
        }
        Value::Object(map) => {
            let arrays: String = map
                .iter()
                .filter_map(|(key, value)| {
                    value.as_array().map(|items| {
                        format!(", {}={} items", prefix_within(key, budget), items.len())
                    })
                })
                .take(MAX_PREVIEW_KEYS)
                .collect();
            format!("JSON object: keys=[{}]{arrays}", keys(map))
        }
        _ => String::new(),
    }
}

fn markdown_preview(content: &str, budget: usize) -> String {
    let found = headings(content, false);
    if found.is_empty() {
        return plain_preview(content, budget);
    }
    let mut per_level = [0usize; MAX_HEADING_LEVEL + 1];
    for &(_, level, _) in &found {
        per_level[level] += 1;
    }
    let deepest = found.iter().map(|&(_, level, _)| level).max().unwrap_or(0);
    let mut whole_levels = 0;
    let mut spare = OUTLINE_HEADINGS;
    while whole_levels < deepest && per_level[whole_levels + 1] <= spare {
        whole_levels += 1;
        spare -= per_level[whole_levels];
    }
    let mut entries = Vec::new();
    for &(line_no, level, line) in &found {
        let cut_level = level == whole_levels + 1;
        if level <= whole_levels || (cut_level && spare > 0) {
            entries.push(format!("{line_no}: {line}"));
            if cut_level {
                spare -= 1;
            }
        }
    }
    let left_out = found.len() - entries.len();
    let mut outline = entries.join("\n");
    if left_out > 0 {
        outline.push_str(&format!(
            "\n[{left_out} more headings, grep for '^#' to list them]"
        ));
    }
    prefix_within(&outline, budget).to_string()
}

fn plain_preview(content: &str, budget: usize) -> String {
    let lines = count_lines(content);
    if lines <= PLAIN_HEAD_LINES + PLAIN_TAIL_LINES {
        return prefix_within(content, budget).to_string();
    }
    let omitted = lines - PLAIN_HEAD_LINES - PLAIN_TAIL_LINES;
    let separator = format!("\n... ({omitted} lines omitted) ...\n");
    if separator.len() >= budget {
        return prefix_within(content, budget).to_owned();
    }
    let room = budget - separator.len();
    let diagnostics: Vec<&str> = content
        .lines()
        .rev()
        .skip(PLAIN_TAIL_LINES)
        .take(omitted)
        .filter(|line| is_diagnostic(line))
        .take(DIAGNOSTIC_LINES)
        .collect();
    let diagnostic_header = "[diagnostics]\n";
    let diagnostic_overhead = diagnostic_header.len() + 1;
    let diagnostic_budget = if diagnostics.is_empty() || room <= diagnostic_overhead {
        0
    } else {
        (room - diagnostic_overhead) / 2
    };
    let reserved = if diagnostic_budget == 0 {
        0
    } else {
        diagnostic_overhead + diagnostic_budget
    };
    let head_budget = (room - reserved) / 2;
    let tail_budget = room - reserved - head_budget;
    let head_text = content
        .lines()
        .take(PLAIN_HEAD_LINES)
        .map(|line| prefix_within(line, head_budget))
        .collect::<Vec<_>>()
        .join("\n");
    let mut tail_lines = content
        .lines()
        .rev()
        .take(PLAIN_TAIL_LINES)
        .map(|line| suffix_within(line, tail_budget))
        .collect::<Vec<_>>();
    tail_lines.reverse();
    let tail_text = tail_lines.join("\n");
    let head = prefix_within(&head_text, head_budget);
    let tail = suffix_within(&tail_text, tail_budget);
    if diagnostic_budget == 0 {
        return format!("{head}{separator}{tail}");
    }
    let diagnostic_text = diagnostics.into_iter().rev().collect::<Vec<_>>().join("\n");
    let diagnostic_text = prefix_within(&diagnostic_text, diagnostic_budget);
    format!("{head}{separator}{diagnostic_header}{diagnostic_text}\n{tail}")
}

fn is_diagnostic(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error:")
        || lower.contains("error[")
        || lower.contains("failed")
        || lower.starts_with("failures:")
        || lower.starts_with("test result:")
}

struct Chunk {
    start: usize,
    end: usize,
    terms: HashMap<String, usize>,
    len: usize,
}

impl Chunk {
    fn new(lines: &[&str], start: usize, end: usize) -> Self {
        let mut terms: HashMap<String, usize> = HashMap::new();
        let mut len = 0;
        for line in &lines[start..end] {
            for token in tokenize(line) {
                *terms.entry(token).or_default() += 1;
                len += 1;
            }
        }
        Self {
            start: start + 1,
            end,
            terms,
            len,
        }
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        let mut current = String::new();
        let mut prev_lower = false;
        for c in word.chars() {
            if c.is_uppercase() && prev_lower {
                tokens.push(std::mem::take(&mut current));
            }
            prev_lower = c.is_lowercase();
            current.extend(c.to_lowercase());
        }
        tokens.push(current);
    }
    tokens
}

fn is_chunk_boundary(line: &str) -> bool {
    line.trim().is_empty()
        || heading_level(line).is_some()
        || line.starts_with("},")
        || line.starts_with("  \"")
}

fn chunk_boundary(lines: &[&str], start: usize, target: usize) -> usize {
    for distance in 0..=CHUNK_TOLERANCE_LINES {
        for candidate in [target.checked_add(distance), target.checked_sub(distance)]
            .into_iter()
            .flatten()
        {
            if candidate > start && candidate < lines.len() && is_chunk_boundary(lines[candidate]) {
                return candidate;
            }
        }
    }
    target
}

fn chunk_ranges(lines: &[&str]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < lines.len() {
        let target = start + CHUNK_TARGET_LINES;
        let end = if target >= lines.len() {
            lines.len()
        } else {
            chunk_boundary(lines, start, target)
        };
        ranges.push((start, end));
        start = end;
    }
    ranges
}

fn build_chunks(text: &str) -> Vec<Chunk> {
    let lines: Vec<&str> = text.lines().collect();
    chunk_ranges(&lines)
        .into_iter()
        .map(|(start, end)| Chunk::new(&lines, start, end))
        .collect()
}

fn chunks_bytes(chunks: &[Chunk]) -> usize {
    chunks
        .iter()
        .map(|chunk| {
            std::mem::size_of::<Chunk>()
                + chunk
                    .terms
                    .keys()
                    .map(|term| term.len() + std::mem::size_of::<usize>())
                    .sum::<usize>()
        })
        .sum()
}

struct Loaded {
    stamp: FileStamp,
    text: String,
    lines: usize,
    chunks: OnceLock<Vec<Chunk>>,
}

struct OutputSlot {
    entry: ManifestEntry,
    artifact: PathBuf,
    data: Mutex<Option<Arc<Loaded>>>,
}

impl OutputSlot {
    fn load(&self) -> Result<Arc<Loaded>, OutputStoreError> {
        let mut data = lock_or_recover(&self.data);
        let linked = Path::new(&self.entry.path).is_absolute();
        if let Some(loaded) = data.as_ref()
            && (!linked || file_stamp(&self.artifact).is_ok_and(|stamp| stamp == loaded.stamp))
        {
            return Ok(Arc::clone(loaded));
        }
        let (text, stamp) = read_artifact(&self.artifact)?;
        let lines = if linked {
            count_lines(&text)
        } else {
            self.entry.lines
        };
        let loaded = Arc::new(Loaded {
            stamp,
            text,
            lines,
            chunks: OnceLock::new(),
        });
        *data = Some(Arc::clone(&loaded));
        Ok(loaded)
    }

    fn search_data(&self, targeted: bool) -> Result<Option<Arc<Loaded>>, OutputStoreError> {
        match self.load() {
            Ok(data) => Ok(Some(data)),
            Err(source) if targeted => Err(source),
            Err(source) => {
                warn!(artifact = %self.artifact.display(), error = %source, "skipping unreadable stored output");
                Ok(None)
            }
        }
    }

    fn loaded_bytes(&self) -> usize {
        lock_or_recover(&self.data).as_ref().map_or(0, |loaded| {
            loaded.text.len() + loaded.chunks.get().map_or(0, |chunks| chunks_bytes(chunks))
        })
    }

    fn reuse(&self, entry: &ManifestEntry, artifact: &Path) -> Option<Arc<Loaded>> {
        if self.entry != *entry || self.artifact.as_path() != artifact {
            return None;
        }
        let loaded = lock_or_recover(&self.data).clone()?;
        (loaded.stamp == file_stamp(&self.artifact).ok()?).then_some(loaded)
    }
}

#[derive(Default)]
struct SessionOutputIndex {
    outputs: Vec<OutputSlot>,
}

impl SessionOutputIndex {
    fn build(
        outputs_dir: &Path,
        entries: Vec<ManifestEntry>,
        previous: Option<&SessionOutputIndex>,
    ) -> Self {
        let outputs = entries
            .into_iter()
            .enumerate()
            .map(|(position, entry)| {
                let artifact = resolve_artifact(outputs_dir, &entry.path);
                let data = previous
                    .and_then(|index| index.outputs.get(position))
                    .and_then(|slot| slot.reuse(&entry, &artifact));
                OutputSlot {
                    entry,
                    artifact,
                    data: Mutex::new(data),
                }
            })
            .collect();
        Self { outputs }
    }

    fn loaded_bytes(&self) -> usize {
        self.outputs.iter().map(OutputSlot::loaded_bytes).sum()
    }
}

fn resolve_artifact(outputs_dir: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        outputs_dir.join(path)
    }
}

#[derive(PartialEq, Eq, Clone)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl FileStamp {
    fn of(meta: &Metadata) -> Self {
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

fn file_stamp(path: &Path) -> io::Result<FileStamp> {
    fs::metadata(path).map(|meta| FileStamp::of(&meta))
}

fn read_artifact(path: &Path) -> Result<(String, FileStamp), OutputStoreError> {
    let mut file = File::open(path).map_err(|source| io_error(path, source))?;
    let stamp = file
        .metadata()
        .map(|meta| FileStamp::of(&meta))
        .map_err(|source| io_error(path, source))?;
    #[cfg(test)]
    lock_or_recover(&ARTIFACT_READS).push(path.to_path_buf());
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|source| io_error(path, source))?;
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    Ok((text, stamp))
}

struct CachedIndex {
    stamp: FileStamp,
    index: Arc<SessionOutputIndex>,
    touched: u64,
}

#[derive(Default)]
struct OutputCache {
    entries: HashMap<PathBuf, CachedIndex>,
    clock: u64,
}

impl OutputCache {
    fn evict(&mut self, keep: &Path, budget: usize) {
        loop {
            let total: usize = self
                .entries
                .values()
                .map(|cached| cached.index.loaded_bytes())
                .sum();
            if total <= budget && self.entries.len() <= CACHE_SESSIONS {
                break;
            }
            let oldest = self
                .entries
                .iter()
                .filter(|(path, _)| path.as_path() != keep)
                .min_by_key(|(_, cached)| cached.touched)
                .map(|(path, _)| path.clone());
            let Some(oldest) = oldest else { break };
            self.entries.remove(&oldest);
        }
    }
}

fn load_index(outputs_dir: &Path) -> Result<Arc<SessionOutputIndex>, OutputStoreError> {
    let manifest_path = outputs_dir.join(MANIFEST_FILE);
    let stamp = match file_stamp(&manifest_path) {
        Ok(stamp) => stamp,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(Arc::new(SessionOutputIndex::default()));
        }
        Err(source) => return Err(io_error(&manifest_path, source)),
    };

    let mut cache = lock_or_recover(&OUTPUT_CACHE);
    cache.clock += 1;
    let clock = cache.clock;
    if let Some(cached) = cache.entries.get_mut(outputs_dir)
        && cached.stamp == stamp
    {
        cached.touched = clock;
        return Ok(Arc::clone(&cached.index));
    }
    let previous = cache
        .entries
        .get(outputs_dir)
        .map(|cached| Arc::clone(&cached.index));
    drop(cache);

    let index = Arc::new(SessionOutputIndex::build(
        outputs_dir,
        read_manifest(&manifest_path)?,
        previous.as_deref(),
    ));
    let mut cache = lock_or_recover(&OUTPUT_CACHE);
    cache.clock += 1;
    let touched = cache.clock;
    cache.entries.insert(
        outputs_dir.to_path_buf(),
        CachedIndex {
            stamp,
            index: Arc::clone(&index),
            touched,
        },
    );
    cache.evict(outputs_dir, CACHE_BYTES);
    Ok(index)
}

fn find<'a>(index: &'a SessionOutputIndex, id: &str) -> Result<&'a OutputSlot, OutputStoreError> {
    index
        .outputs
        .iter()
        .find(|slot| slot.entry.id == id)
        .ok_or_else(|| OutputStoreError::NotFound(id.to_string()))
}

fn selected<'a>(
    index: &'a SessionOutputIndex,
    target: Option<&str>,
) -> Result<&'a [OutputSlot], OutputStoreError> {
    match target {
        None => Ok(&index.outputs),
        Some(id) => Ok(slice::from_ref(find(index, id)?)),
    }
}

fn push_line(out: &mut String, line: &str) -> bool {
    let room = RESULT_BODY_BYTES.saturating_sub(out.len());
    if line.len() < room {
        out.push_str(line);
        out.push('\n');
        true
    } else if out.is_empty() {
        out.push_str(prefix_within(line, room - 1));
        out.push('\n');
        true
    } else {
        false
    }
}

fn push_numbered(out: &mut String, number: usize, line: &str, first: bool) -> bool {
    let prefix = format!("{number}: ");
    let room = RESULT_BODY_BYTES.saturating_sub(out.len() + prefix.len() + 1);
    if line.len() <= room && out.len() + prefix.len() < RESULT_BODY_BYTES {
        out.push_str(&prefix);
        out.push_str(line);
    } else if first && room > LINE_TRUNCATED.len() {
        out.push_str(&prefix);
        out.push_str(prefix_within(line, room - LINE_TRUNCATED.len()));
        out.push_str(LINE_TRUNCATED);
    } else {
        return false;
    }
    out.push('\n');
    true
}

fn finish(mut out: String, hint: Option<String>) -> String {
    if let Some(hint) = hint {
        out.push_str(&hint);
    }
    out.truncate(out.trim_end().len());
    out
}

fn list_outputs(index: &SessionOutputIndex) -> String {
    let mut out = String::new();
    let mut shown = 0;
    for output in &index.outputs {
        let entry = &output.entry;
        let row = format!(
            "{} | {} | {} | {} lines | {}",
            entry.id,
            entry.tool,
            human_bytes(entry.bytes),
            entry.lines,
            entry.kind.label()
        );
        if !push_line(&mut out, &row) {
            break;
        }
        shown += 1;
    }
    let omitted = index.outputs.len() - shown;
    finish(
        out,
        (omitted > 0).then(|| format!("[{omitted} more outputs not listed]")),
    )
}

fn windowed_read(
    index: &SessionOutputIndex,
    id: &str,
    query: &OutputQuery,
) -> Result<String, OutputStoreError> {
    let slot = find(index, id)?;
    let loaded = slot.load()?;
    let total = loaded.lines;
    let offset = query.offset.unwrap_or(1).max(1);
    let limit = query.limit.unwrap_or(DEFAULT_SEARCH_LIMIT).max(1);
    if offset > total {
        return Ok(format!(
            "No lines at offset {offset} ({total} lines total)."
        ));
    }
    let mut out = String::new();
    let mut shown = 0;
    for (number, line) in loaded.text.lines().enumerate().skip(offset - 1).take(limit) {
        if !push_numbered(&mut out, number + 1, line, shown == 0) {
            break;
        }
        shown += 1;
    }
    let next = offset + shown;
    let hint = (next <= total).then(|| {
        format!(
            "[{} more lines; continue with offset={next}]",
            total + 1 - next
        )
    });
    Ok(finish(out, hint))
}

struct SearchSource<'a> {
    slot: &'a OutputSlot,
    data: Arc<Loaded>,
}

fn bm25_search(
    index: &SessionOutputIndex,
    target: Option<&str>,
    text: &str,
    query: &OutputQuery,
) -> Result<String, OutputStoreError> {
    let mut terms = tokenize(text);
    terms.sort_unstable();
    terms.dedup();
    let mut sources: Vec<SearchSource> = Vec::new();
    let slots = selected(index, target)?;
    if terms.is_empty() {
        return Ok(NO_MATCHES.to_string());
    }
    for slot in slots {
        if let Some(data) = slot.search_data(target.is_some())? {
            sources.push(SearchSource { slot, data });
        }
    }
    let chunks: Vec<(usize, &Chunk)> = sources
        .iter()
        .enumerate()
        .flat_map(|(source, loaded)| {
            loaded
                .data
                .chunks
                .get_or_init(|| build_chunks(&loaded.data.text))
                .iter()
                .map(move |chunk| (source, chunk))
        })
        .collect();
    if chunks.is_empty() {
        return Ok(NO_MATCHES.to_string());
    }

    let total_chunks = chunks.len() as f64;
    let total_len: usize = chunks.iter().map(|(_, chunk)| chunk.len).sum();
    let avg_len = (total_len as f64 / total_chunks).max(1.0);
    let weights: Vec<f64> = terms
        .iter()
        .map(|term| {
            let df = chunks
                .iter()
                .filter(|(_, chunk)| chunk.terms.contains_key(term))
                .count() as f64;
            ((total_chunks - df + 0.5) / (df + 0.5) + 1.0).ln()
        })
        .collect();

    let mut scored: Vec<(f64, usize, &Chunk)> = chunks
        .iter()
        .filter_map(|&(source, chunk)| {
            let norm = BM25_K1 * (1.0 - BM25_B + BM25_B * chunk.len as f64 / avg_len);
            let score: f64 = terms
                .iter()
                .zip(weights.iter().copied())
                .map(|(term, idf)| {
                    let Some(&count) = chunk.terms.get(term) else {
                        return 0.0;
                    };
                    let tf = count as f64;
                    idf * tf * (BM25_K1 + 1.0) / (tf + norm)
                })
                .sum();
            (score > 0.0).then_some((score, source, chunk))
        })
        .collect();
    if scored.is_empty() {
        return Ok(NO_MATCHES.to_string());
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));

    let mut out = String::new();
    let mut lines_left = query.limit.unwrap_or(DEFAULT_SEARCH_LIMIT).max(1);
    let mut truncated = false;
    'hits: for (hit, (_, source, chunk)) in scored.iter().enumerate() {
        if lines_left == 0 {
            truncated = true;
            break;
        }
        let loaded = &sources[*source];
        let header = format!(
            "[{}:{}-{}] ({})",
            loaded.slot.entry.id, chunk.start, chunk.end, loaded.slot.entry.tool
        );
        if !push_line(&mut out, &header) {
            truncated = true;
            break;
        }
        let chunk_lines = loaded
            .data
            .text
            .lines()
            .enumerate()
            .skip(chunk.start - 1)
            .take(chunk.end + 1 - chunk.start);
        for (number, line) in chunk_lines {
            let first = hit == 0 && number + 1 == chunk.start;
            if lines_left == 0 || !push_numbered(&mut out, number + 1, line, first) {
                truncated = true;
                break 'hits;
            }
            lines_left -= 1;
        }
    }
    Ok(finish(out, truncated.then(|| TRUNCATED_HINT.to_string())))
}

struct HunkSink<'a> {
    out: &'a mut String,
    lines_left: usize,
    before: Vec<String>,
    separator: Option<String>,
    truncated: bool,
}

impl HunkSink<'_> {
    fn push(&mut self, line_no: Option<u64>, separator: char, bytes: &[u8]) -> bool {
        if self.lines_left == 0 {
            self.truncated = true;
            return false;
        }
        let text = String::from_utf8_lossy(bytes);
        let line = text.trim_end_matches(['\n', '\r']);
        let prefix = format!("{}{separator} ", line_no.unwrap_or_default());
        if separator == '-' && self.separator.is_some() {
            if line.len() + prefix.len() < RESULT_BODY_BYTES {
                self.before.push(format!("{prefix}{line}"));
            }
            return true;
        }
        if let Some(header) = self.separator.take() {
            if !push_line(self.out, &header) {
                self.truncated = true;
                return false;
            }
            for context in self.before.drain(..) {
                if self.lines_left > 1
                    && self.out.len() + context.len() + prefix.len() + line.len() + 2
                        <= RESULT_BODY_BYTES
                {
                    push_line(self.out, &context);
                    self.lines_left -= 1;
                }
            }
        }
        let room = RESULT_BODY_BYTES.saturating_sub(self.out.len() + prefix.len() + 1);
        if room == 0 || (separator == '-' && line.len() > room) {
            self.truncated = true;
            return false;
        }
        self.out.push_str(&prefix);
        self.out.push_str(prefix_within(line, room));
        self.out.push('\n');
        self.lines_left -= 1;
        self.truncated = line.len() > room;
        !self.truncated
    }
}

impl Sink for HunkSink<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        Ok(self.push(mat.line_number(), ':', mat.bytes()))
    }

    fn context(
        &mut self,
        _searcher: &Searcher,
        context: &SinkContext<'_>,
    ) -> Result<bool, io::Error> {
        Ok(self.push(context.line_number(), '-', context.bytes()))
    }

    fn context_break(&mut self, _searcher: &Searcher) -> Result<bool, io::Error> {
        self.separator = Some("--".into());
        Ok(true)
    }
}

fn regex_search(
    index: &SessionOutputIndex,
    target: Option<&str>,
    pattern: &str,
    query: &OutputQuery,
) -> Result<String, OutputStoreError> {
    let matcher = RegexMatcherBuilder::new()
        .build(pattern)
        .map_err(|source| OutputStoreError::InvalidRegex {
            pattern: pattern.to_string(),
            source,
        })?;
    let mut lines_left = query.limit.unwrap_or(DEFAULT_SEARCH_LIMIT).max(1);
    let mut searcher = SearcherBuilder::new()
        .before_context(CONTEXT_LINES.min(lines_left - 1))
        .after_context(CONTEXT_LINES)
        .line_number(true)
        .build();
    let mut out = String::new();
    for slot in selected(index, target)? {
        if lines_left == 0 {
            return Ok(finish(out, Some(TRUNCATED_HINT.into())));
        }
        let Some(data) = slot.search_data(target.is_some())? else {
            continue;
        };
        let mut sink = HunkSink {
            out: &mut out,
            lines_left,
            before: Vec::new(),
            separator: Some(format!("[{}] ({})", slot.entry.id, slot.entry.tool)),
            truncated: false,
        };
        searcher
            .search_slice(&matcher, data.text.as_bytes(), &mut sink)
            .map_err(|source| io_error(&slot.artifact, source))?;
        if sink.truncated {
            return Ok(finish(out, Some(TRUNCATED_HINT.into())));
        }
        lines_left = sink.lines_left;
    }
    if out.is_empty() {
        return Ok(NO_REGEX_MATCHES.to_string());
    }
    Ok(finish(out, None))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::thread;

    use test_case::test_case;

    use maki_config::{
        DEFAULT_SPILL_EXCLUDE_TOOLS, DEFAULT_SPILL_PREVIEW_BYTES, DEFAULT_SPILL_THRESHOLD_BYTES,
        DEFAULT_SPILL_THRESHOLD_LINES,
    };

    use super::*;

    const TOOL: &str = "bash";
    const CALL: &str = "call_1";
    const EXCLUDED_TOOL: &str = "read";
    const PREVIEW_BYTES: usize = 1536;
    const SMALL_PREVIEW_BYTES: usize = 256;
    const THREADS: usize = 8;
    const JSON_OBJECT: &str = r#"{"result":[1,2,3],"status":"ok"}"#;
    const JSON_ARRAY: &str = r#"[{"id":1,"name":"a"},{"id":2,"name":"b"}]"#;
    const MARKDOWN: &str = "# Title\nintro\n## Install\nsteps\n## Usage\n";
    const PROSE_MARKDOWN: &str = "# Title\n\nintro\n\n## Install\n\nsteps\n";
    const FENCED_COMMENTS: &str = "```sh\n# alpha\n# beta\n```\nconsole.log(1)\n";
    const SCRIPT_SHEBANG: &str = "#!/bin/sh";
    const SCRIPT_FAILURE: &str = "boom: command not found";
    const COMMENTED_SCRIPT_STEPS: usize = 20;
    const BATCH_TOOL: &str = "batch";
    const MISSING_ARTIFACT: &str = "/nonexistent/maki-output-store/run.log";
    const OUT_01: &str = "out_01";
    const OUT_02: &str = "out_02";
    const OUT_04: &str = "out_04";
    const STORED_OUTPUTS: usize = 3;
    const TINY_CACHE_BYTES: usize = 0;
    const SPILL_TEST_TEXT: &str = "abcdefghijklmnopq";
    const DIAGNOSTIC_ERROR: &str = "error[E0308]: mismatched types";
    const DIAGNOSTIC_FAILURE: &str = "test widget::works ... FAILED";

    fn store(outputs_dir: &Path, text: &str) -> SpillResult {
        store_output(outputs_dir, TOOL, CALL, text, false, PREVIEW_BYTES).unwrap()
    }

    fn query_text(outputs_dir: &Path, query: OutputQuery) -> String {
        query_outputs(outputs_dir, &query).unwrap()
    }

    fn take_artifact_reads(outputs_dir: &Path) -> Vec<PathBuf> {
        let mut reads = lock_or_recover(&ARTIFACT_READS);
        let (mine, others): (Vec<PathBuf>, Vec<PathBuf>) = std::mem::take(&mut *reads)
            .into_iter()
            .partition(|path| path.starts_with(outputs_dir));
        *reads = others;
        mine
    }

    fn artifact(outputs_dir: &Path, id: &str) -> PathBuf {
        outputs_dir.join(format!("{id}.{ARTIFACT_EXT}"))
    }

    #[test_case(0, 0, TOOL, "abcdef", false ; "disabled_when_threshold_bytes_zero")]
    #[test_case(3, 0, EXCLUDED_TOOL, "abcdef", false ; "excluded_tool_never_spills")]
    #[test_case(3, 0, TOOL, "abcdef", true ; "byte_threshold_triggers")]
    #[test_case(100, 2, TOOL, "a\nb\nc", true ; "line_threshold_triggers")]
    #[test_case(100, 3, TOOL, "a\nb\nc", false ; "below_both_thresholds")]
    fn should_spill_policy(
        threshold_bytes: usize,
        threshold_lines: usize,
        tool: &str,
        text: &str,
        expected: bool,
    ) {
        let exclude = vec![EXCLUDED_TOOL.to_string()];
        let policy = SpillPolicy {
            threshold_bytes,
            threshold_lines,
            preview_bytes: PREVIEW_BYTES,
            exclude_tools: &exclude,
        };
        assert_eq!(should_spill(tool, text, &policy), expected);
    }

    #[test_case(5, 0, None, TOOL, 1000, false ; "token_boundary")]
    #[test_case(4, 0, None, TOOL, 1000, true ; "token_limit")]
    #[test_case(0, 25, Some(20), TOOL, 1000, false ; "remaining_boundary")]
    #[test_case(0, 24, Some(20), TOOL, 1000, true ; "remaining_fraction")]
    #[test_case(0, 1, None, TOOL, 1000, false ; "unknown_context")]
    #[test_case(0, 1, Some(0), TOOL, 1000, true ; "exhausted_context")]
    #[test_case(1, 1, Some(0), EXCLUDED_TOOL, 1000, false ; "excluded")]
    #[test_case(1, 1, Some(0), TOOL, 0, false ; "spilling_disabled")]
    fn token_and_context_limits_preserve_policy(
        threshold_tokens: usize,
        remaining_context_percent: u32,
        remaining_context_tokens: Option<usize>,
        tool: &str,
        threshold_bytes: usize,
        expected: bool,
    ) {
        let exclude = vec![EXCLUDED_TOOL.to_string()];
        let policy = SpillPolicy {
            threshold_bytes,
            threshold_lines: 0,
            preview_bytes: PREVIEW_BYTES,
            exclude_tools: &exclude,
        };
        let limits = SpillLimits {
            threshold_tokens,
            remaining_context_percent,
            remaining_context_tokens,
        };
        assert_eq!(
            should_spill_with_limits(tool, SPILL_TEST_TEXT, &policy, &limits),
            expected
        );
    }

    #[test]
    fn default_policy_never_spills_batch_output() {
        let exclude_tools: Vec<String> = DEFAULT_SPILL_EXCLUDE_TOOLS
            .iter()
            .map(|tool| (*tool).to_owned())
            .collect();
        let policy = SpillPolicy {
            threshold_bytes: DEFAULT_SPILL_THRESHOLD_BYTES,
            threshold_lines: DEFAULT_SPILL_THRESHOLD_LINES,
            preview_bytes: DEFAULT_SPILL_PREVIEW_BYTES,
            exclude_tools: &exclude_tools,
        };
        let text = "## bash\npayload\n".repeat(DEFAULT_SPILL_THRESHOLD_LINES);

        assert!(should_spill(TOOL, &text, &policy));
        assert!(!should_spill(BATCH_TOOL, &text, &policy));
    }

    #[test]
    fn json_object_preview_lists_keys_and_array_sizes() {
        let value: Value = serde_json::from_str(JSON_OBJECT).unwrap();
        let preview = build_preview(OutputKind::Json, Some(&value), JSON_OBJECT, PREVIEW_BYTES);
        assert!(preview.contains("JSON object: keys=[result, status], result=3 items"));
    }

    #[test_case(0 ; "zero_budget")]
    #[test_case(SMALL_PREVIEW_BYTES ; "small_budget")]
    #[test_case(PREVIEW_BYTES ; "normal_budget")]
    fn oversized_json_metadata_cannot_bypass_preview_budget(budget: usize) {
        let key = "界".repeat(PREVIEW_BYTES);
        let object = serde_json::json!({key: []});
        for value in [object.clone(), Value::Array(vec![object])] {
            let content = value.to_string();
            let preview = build_preview(OutputKind::Json, Some(&value), &content, budget);
            assert_eq!(preview, prefix_within(&content, budget));
        }
    }

    #[test]
    fn json_array_preview_lists_item_keys() {
        let value: Value = serde_json::from_str(JSON_ARRAY).unwrap();
        let preview = build_preview(OutputKind::Json, Some(&value), JSON_ARRAY, PREVIEW_BYTES);
        assert!(preview.contains("JSON array: 2 items, item keys=[id, name]"));
    }

    #[test]
    fn markdown_preview_outlines_headings_with_line_numbers() {
        let preview = build_preview(OutputKind::Markdown, None, MARKDOWN, PREVIEW_BYTES);
        assert!(preview.contains("1: # Title"));
        assert!(preview.contains("3: ## Install"));
        assert!(preview.contains("5: ## Usage"));
    }

    fn commented_script() -> String {
        let mut script = format!("{SCRIPT_SHEBANG}\n");
        for step in 1..=COMMENTED_SCRIPT_STEPS {
            script.push_str(&format!("# build step {step}\nrun_step {step}\n"));
        }
        script.push_str(SCRIPT_FAILURE);
        script.push('\n');
        script
    }

    #[test]
    fn commented_script_log_is_plain_and_previews_head_and_tail() {
        let script = commented_script();
        let (kind, value) = detect_kind(&script, false);
        assert_eq!(kind, OutputKind::Plain);
        let preview = build_preview(kind, value.as_ref(), &script, PREVIEW_BYTES);
        assert!(preview.contains(SCRIPT_SHEBANG));
        assert!(preview.contains(SCRIPT_FAILURE));
        assert!(preview.contains("lines omitted"));
    }

    #[test_case(FENCED_COMMENTS ; "fenced_comments")]
    #[test_case("```\n# alpha\n~~~\n# beta\n```\n" ; "fence_ignores_the_other_marker")]
    fn headings_inside_fences_do_not_count(text: &str) {
        assert_eq!(detect_kind(text, false).0, OutputKind::Plain);
    }

    #[test]
    fn blank_line_separated_headings_are_markdown() {
        assert_eq!(detect_kind(PROSE_MARKDOWN, false).0, OutputKind::Markdown);
    }

    #[test]
    fn is_markdown_always_wins_and_previews_every_heading() {
        let (kind, value) = detect_kind(MARKDOWN, true);
        assert_eq!(kind, OutputKind::Markdown);
        let preview = build_preview(kind, value.as_ref(), MARKDOWN, PREVIEW_BYTES);
        assert!(preview.contains("1: # Title"));
        assert!(preview.contains("3: ## Install"));
        assert!(preview.contains("5: ## Usage"));
    }

    #[test]
    fn plain_preview_keeps_head_and_tail_within_budget_on_multibyte_text() {
        let text: String = (1..=100).map(|n| format!("línea {n} — ok\n")).collect();
        let preview = build_preview(OutputKind::Plain, None, &text, SMALL_PREVIEW_BYTES);
        assert!(preview.contains("(70 lines omitted)"));
        assert!(preview.len() <= SMALL_PREVIEW_BYTES);
    }

    #[test_case(DIAGNOSTIC_ERROR ; "build_error")]
    #[test_case(DIAGNOSTIC_FAILURE ; "failed_test")]
    fn preview_preserves_middle_diagnostics_and_full_output_is_retrievable(diagnostic: &str) {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let text = format!(
            "{}\n{diagnostic}\n{}",
            "build output\n".repeat(40),
            "progress\n".repeat(40)
        );
        let stored = store_output(&outputs, TOOL, CALL, &text, false, PREVIEW_BYTES).unwrap();
        assert!(stored.stub.contains(diagnostic));
        let retrieved = query_text(
            &outputs,
            OutputQuery {
                target: Some(stored.id),
                offset: Some(41),
                limit: Some(2),
                ..Default::default()
            },
        );
        assert!(retrieved.contains(diagnostic));
        for budget in 0..SMALL_PREVIEW_BYTES {
            assert!(plain_preview(&text, budget).len() <= budget);
        }
    }

    #[test]
    fn stored_minified_json_is_pretty_printed() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let items: Vec<String> = (0..300)
            .map(|i| format!(r#"{{"id":{i},"name":"item{i}"}}"#))
            .collect();
        let minified = format!(r#"{{"items":[{}]}}"#, items.join(","));
        let value: Value = serde_json::from_str(&minified).unwrap();
        let pretty = serde_json::to_string_pretty(&value).unwrap();

        let result = store(&outputs, &minified);

        assert_eq!(result.lines, pretty.lines().count());
        assert_eq!(result.bytes, pretty.len());
        assert_eq!(
            fs::read_to_string(outputs.join("out_01.txt")).unwrap(),
            pretty
        );
    }

    #[test]
    fn line_numbers_agree_across_windowed_bm25_and_regex() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let items: Vec<String> = (0..300)
            .map(|i| format!(r#"{{"id":{i},"name":"item{i}"}}"#))
            .collect();
        let minified = format!(r#"{{"items":[{}]}}"#, items.join(","));
        let value: Value = serde_json::from_str(&minified).unwrap();
        let pretty = serde_json::to_string_pretty(&value).unwrap();
        let expected_line = pretty
            .lines()
            .position(|line| line.contains("\"item299\""))
            .unwrap()
            + 1;
        store(&outputs, &minified);

        let windowed = query_text(
            &outputs,
            OutputQuery {
                target: Some("out_01".into()),
                offset: Some(expected_line),
                limit: Some(1),
                ..Default::default()
            },
        );
        let regex = query_text(
            &outputs,
            OutputQuery {
                query: Some(r#""item299""#.into()),
                regex: true,
                ..Default::default()
            },
        );
        let bm25 = query_text(
            &outputs,
            OutputQuery {
                query: Some("item299".into()),
                ..Default::default()
            },
        );

        assert!(windowed.starts_with(&format!("{expected_line}: ")));
        assert!(windowed.contains("\"item299\""));
        assert!(regex.contains(&format!("{expected_line}: ")));
        assert!(bm25.contains("item299"));
        assert!(bm25.contains("[out_01:"));
    }

    #[test]
    fn full_output_marker_links_existing_file_without_copying() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let log = dir.path().join("run.log");
        fs::write(&log, "line1\nline2\n").unwrap();
        let text = format!("head\nFull output: {}", log.display());

        let result = store(&outputs, &text);

        assert_eq!(result.lines, 2);
        assert_eq!(result.bytes, 12);
        assert!(!outputs.join("out_01.txt").exists());
        let manifest = read_manifest(&outputs.join(MANIFEST_FILE)).unwrap();
        assert_eq!(manifest[0].path, log.to_string_lossy());
    }

    #[test]
    fn full_output_marker_to_missing_file_writes_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let text = format!("head\nFull output: {MISSING_ARTIFACT}");

        store(&outputs, &text);

        assert!(outputs.join("out_01.txt").exists());
        let manifest = read_manifest(&outputs.join(MANIFEST_FILE)).unwrap();
        assert_eq!(manifest[0].path, "out_01.txt");
    }

    #[test]
    fn ids_continue_across_calls() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let ids: Vec<String> = (0..3).map(|_| store(&outputs, "payload").id).collect();
        assert_eq!(ids, ["out_01", "out_02", "out_03"]);
        assert_eq!(store(&outputs, "payload").id, "out_04");
    }

    #[test]
    fn concurrent_spills_allocate_unique_ids() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        thread::scope(|scope| {
            for i in 0..THREADS {
                let outputs = &outputs;
                scope.spawn(move || store(outputs, &format!("payload {i}")));
            }
        });
        let manifest = read_manifest(&outputs.join(MANIFEST_FILE)).unwrap();
        let ids: HashSet<&str> = manifest.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(manifest.len(), THREADS);
        assert_eq!(ids.len(), THREADS);
    }

    #[test]
    fn list_mode_shows_every_capture() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        store(&outputs, "first");
        store(&outputs, "second");
        let listing = query_text(&outputs, OutputQuery::default());
        assert!(listing.contains("out_01 | bash"));
        assert!(listing.contains("out_02 | bash"));
    }

    #[test]
    fn windowed_read_reports_continuation_offset() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let text: String = (1..=100).map(|n| format!("row {n}\n")).collect();
        store(&outputs, &text);
        let window = query_text(
            &outputs,
            OutputQuery {
                target: Some("out_01".into()),
                offset: Some(10),
                limit: Some(5),
                ..Default::default()
            },
        );
        assert!(window.starts_with("10: row 10\n"));
        assert!(window.contains("14: row 14"));
        assert!(!window.contains("15: "));
        assert!(window.contains("[86 more lines; continue with offset=15]"));
    }

    #[test]
    fn bm25_ranks_chunks_and_scopes_to_ref() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        store(&outputs, "fn loadConfig() {}\nunrelated filler\n");
        store(&outputs, "config config config\nmore config\n");

        let ranked = query_text(
            &outputs,
            OutputQuery {
                query: Some("config".into()),
                ..Default::default()
            },
        );
        let first_hit = ranked.find("[out_02:").unwrap();
        assert!(first_hit < ranked.find("[out_01:").unwrap());

        let scoped = query_text(
            &outputs,
            OutputQuery {
                target: Some("out_01".into()),
                query: Some("config".into()),
                ..Default::default()
            },
        );
        assert!(scoped.contains("[out_01:"));
        assert!(!scoped.contains("[out_02"));

        let identifier = query_text(
            &outputs,
            OutputQuery {
                query: Some("user".into()),
                ..Default::default()
            },
        );
        assert_eq!(identifier, NO_MATCHES);
        store(&outputs, "getUserById(id)");
        let identifier = query_text(
            &outputs,
            OutputQuery {
                query: Some("user".into()),
                ..Default::default()
            },
        );
        assert!(identifier.contains("[out_03:"));
    }

    #[test]
    fn regex_search_formats_context_and_line_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        store(&outputs, "a\nb\nTODO here\nc\nd\ne\nf");
        let result = query_text(
            &outputs,
            OutputQuery {
                query: Some("TODO".into()),
                regex: true,
                ..Default::default()
            },
        );
        assert!(result.contains("1- a"));
        assert!(result.contains("2- b"));
        assert!(result.contains("3: TODO here"));
        assert!(result.contains("4- c"));
        assert!(result.contains("5- d"));
        assert!(!result.contains("6-"));
    }

    #[test]
    fn regex_limit_preserves_match_and_skips_remaining_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path();
        let first = store(outputs, "before\ncontext\nneedle\nafter\n");
        store(outputs, "needle\n");
        let result = query_text(
            outputs,
            OutputQuery {
                query: Some("needle".into()),
                regex: true,
                limit: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(
            result,
            format!("[{OUT_01}] ({TOOL})\n3: needle\n{TRUNCATED_HINT}")
        );
        assert_eq!(take_artifact_reads(outputs), [first.path]);
    }

    #[test]
    fn regex_large_context_cannot_hide_match() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path();
        store(
            outputs,
            &format!("{}\nneedle\n", "界".repeat(RESULT_BODY_BYTES)),
        );
        let result = query_text(
            outputs,
            OutputQuery {
                query: Some("needle".into()),
                regex: true,
                ..Default::default()
            },
        );
        assert!(result.contains("2: needle"));
        assert!(result.len() <= MAX_SEARCH_RESULT_BYTES);
    }

    #[test]
    fn regex_search_reports_no_matches() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        store(&outputs, "alpha");
        let result = query_text(
            &outputs,
            OutputQuery {
                query: Some("zeta".into()),
                regex: true,
                ..Default::default()
            },
        );
        assert_eq!(result, NO_REGEX_MATCHES);
    }

    #[test]
    fn invalid_regex_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        store(&outputs, "alpha");
        let result = query_outputs(
            &outputs,
            &OutputQuery {
                query: Some("(".into()),
                regex: true,
                ..Default::default()
            },
        );
        assert!(matches!(result, Err(OutputStoreError::InvalidRegex { .. })));
    }

    #[test_case(None ; "read")]
    #[test_case(Some("needle") ; "bm25")]
    fn oversized_first_line_is_visible_and_marked(query: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        store(
            dir.path(),
            &format!("needle {}", "界".repeat(RESULT_BODY_BYTES)),
        );
        let result = query_text(
            dir.path(),
            OutputQuery {
                target: Some(OUT_01.into()),
                query: query.map(str::to_owned),
                ..Default::default()
            },
        );
        assert!(result.contains("1: needle"));
        assert!(result.ends_with(LINE_TRUNCATED));
        assert!(result.len() <= MAX_SEARCH_RESULT_BYTES);
    }

    #[test]
    fn results_are_capped_at_max_search_result_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let line = "x".repeat(100);
        let text: String = (0..1000).map(|_| format!("{line}\n")).collect();
        store(&outputs, &text);
        let result = query_text(
            &outputs,
            OutputQuery {
                target: Some("out_01".into()),
                limit: Some(1000),
                ..Default::default()
            },
        );
        assert!(result.len() <= MAX_SEARCH_RESULT_BYTES);
        assert!(result.contains("continue with offset="));
    }

    #[test]
    fn new_spill_invalidates_cached_index() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        store(&outputs, "alpha");
        assert_eq!(
            query_text(
                &outputs,
                OutputQuery {
                    query: Some("beta".into()),
                    ..Default::default()
                },
            ),
            NO_MATCHES
        );
        store(&outputs, "beta");
        let result = query_text(
            &outputs,
            OutputQuery {
                query: Some("beta".into()),
                ..Default::default()
            },
        );
        assert!(result.contains("[out_02:"));
    }

    fn stored_outputs(outputs_dir: &Path) -> Vec<PathBuf> {
        (1..=STORED_OUTPUTS)
            .map(|line| {
                store(
                    outputs_dir,
                    &format!("record {line} of the recorded payload\n"),
                );
                artifact(outputs_dir, &format!("{ID_PREFIX}{line:02}"))
            })
            .collect()
    }

    #[test]
    fn list_reads_no_artifacts_and_loads_no_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        stored_outputs(&outputs);

        let listing = query_text(&outputs, OutputQuery::default());

        assert!(listing.contains(&format!("{OUT_02} | {TOOL}")));
        assert!(take_artifact_reads(&outputs).is_empty());
        assert_eq!(load_index(&outputs).unwrap().loaded_bytes(), 0);
    }

    #[test]
    fn windowed_read_reads_only_the_requested_output() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        stored_outputs(&outputs);

        let window = query_text(
            &outputs,
            OutputQuery {
                target: Some(OUT_02.into()),
                ..Default::default()
            },
        );

        assert!(window.contains("1: record 2 of the recorded payload"));
        assert_eq!(
            take_artifact_reads(&outputs),
            vec![artifact(&outputs, OUT_02)]
        );
    }

    #[test]
    fn bm25_search_reuses_outputs_loaded_before_a_new_spill() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let stored = stored_outputs(&outputs);
        let search = || OutputQuery {
            query: Some("payload".into()),
            ..Default::default()
        };

        assert!(query_text(&outputs, search()).contains("[out_01:"));
        assert_eq!(take_artifact_reads(&outputs), stored);

        store(&outputs, "appended payload\n");
        let found = query_text(&outputs, search());

        assert!(found.contains(&format!("[{OUT_04}:")));
        assert_eq!(
            take_artifact_reads(&outputs),
            vec![artifact(&outputs, OUT_04)]
        );
    }

    #[test]
    fn loaded_bytes_account_for_text_and_token_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let body = "alpha beta gamma";
        store(&outputs, body);
        query_text(
            &outputs,
            OutputQuery {
                target: Some(OUT_01.into()),
                ..Default::default()
            },
        );
        let text_only = load_index(&outputs).unwrap().loaded_bytes();
        query_text(
            &outputs,
            OutputQuery {
                query: Some("alpha".into()),
                ..Default::default()
            },
        );

        assert_eq!(text_only, body.len());
        assert!(load_index(&outputs).unwrap().loaded_bytes() > text_only);
    }

    #[test]
    fn evict_drops_the_least_recently_used_session_and_keeps_the_current() {
        let dir = tempfile::tempdir().unwrap();
        let older = dir.path().join("older");
        let current = dir.path().join("current");
        for outputs in [&older, &current] {
            store(outputs, "payload");
            query_text(
                outputs,
                OutputQuery {
                    target: Some(OUT_01.into()),
                    ..Default::default()
                },
            );
        }

        let mut cache = lock_or_recover(&OUTPUT_CACHE);
        assert_eq!(cache.entries.len(), 2);
        cache.evict(&current, TINY_CACHE_BYTES);

        assert!(!cache.entries.contains_key(&older));
        assert!(cache.entries.contains_key(&current));
    }

    #[test]
    fn empty_store_reports_no_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let result = query_text(&dir.path().join("outputs"), OutputQuery::default());
        assert_eq!(result, NO_STORED_OUTPUTS);
    }

    const LINKED_LOG: &str = "run.log";
    const LINKED_BODY: &str = "line1\nline2\n";
    const NON_UTF8_BODY: &[u8] = b"alpha\nneedle \xff tail\n";
    const NON_UTF8_NEEDLE: &str = "needle";
    const MISSING_NAME: &str = "missing.log";
    const LARGE_LOG: &str = "large.log";
    const LARGE_HEAD: &str = "HEAD_MARKER";
    const LARGE_TAIL: &str = "TAIL_MARKER";
    const FILLER_LINE: &str = "filler line\n";
    const UNKNOWN_REF_TEXT: &str = "Full output: out_99 (use output_search with ref=\"out_99\")";
    const MANIFEST_ROWS: usize = 100;
    const STUB_FRAME_BYTES: usize = 512;

    #[test]
    fn store_linked_output_registers_file_without_copying() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let log = dir.path().join(LINKED_LOG);
        fs::write(&log, LINKED_BODY).unwrap();

        let result = store_linked_output(&outputs, TOOL, CALL, &log, false, PREVIEW_BYTES).unwrap();

        assert_eq!(result.id, "out_01");
        assert_eq!(result.path, log);
        assert_eq!(result.lines, 2);
        assert_eq!(result.bytes, LINKED_BODY.len());
        assert!(!outputs.join("out_01.txt").exists());
        let found = query_text(
            &outputs,
            OutputQuery {
                query: Some("line2".into()),
                ..Default::default()
            },
        );
        assert!(found.contains("[out_01:"));
    }

    #[test]
    fn store_linked_output_rejects_missing_and_non_regular_paths() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        for path in [dir.path().join(MISSING_NAME), dir.path().to_path_buf()] {
            let result = store_linked_output(&outputs, TOOL, CALL, &path, false, PREVIEW_BYTES);
            assert!(matches!(result, Err(OutputStoreError::Io { .. })));
        }
        assert!(!outputs.join(MANIFEST_FILE).exists());
    }

    #[test]
    fn store_linked_output_previews_head_and_tail_of_large_file() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let log = dir.path().join(LARGE_LOG);
        let filler_lines = MAX_LINKED_PREVIEW_BYTES / FILLER_LINE.len() + 1;
        let body = format!(
            "{LARGE_HEAD}\n{}{LARGE_TAIL}\n",
            FILLER_LINE.repeat(filler_lines)
        );
        fs::write(&log, &body).unwrap();

        let result = store_linked_output(&outputs, TOOL, CALL, &log, false, PREVIEW_BYTES).unwrap();

        assert_eq!(result.bytes, body.len());
        assert_eq!(result.lines, body.lines().count());
        assert!(result.stub.contains(LARGE_HEAD));
        assert!(result.stub.contains(LARGE_TAIL));
        assert!(result.stub.len() < PREVIEW_BYTES + STUB_FRAME_BYTES);
    }

    #[test]
    fn linked_changes_refresh_text_line_counts_and_search_chunks_together() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let log = dir.path().join(LINKED_LOG);
        fs::write(&log, LINKED_BODY).unwrap();
        let stored = store_linked_output(&outputs, TOOL, CALL, &log, false, PREVIEW_BYTES).unwrap();
        let query = OutputQuery {
            target: Some(stored.id),
            query: Some("needle".into()),
            ..Default::default()
        };
        assert_eq!(query_outputs(&outputs, &query).unwrap(), NO_MATCHES);
        fs::write(&log, format!("{LINKED_BODY}needle\n")).unwrap();
        let window = OutputQuery {
            offset: Some(3),
            query: None,
            ..query.clone()
        };
        assert_eq!(query_text(&outputs, window.clone()), "3: needle");
        assert!(
            query_outputs(&outputs, &query)
                .unwrap()
                .contains("3: needle")
        );
        fs::write(&log, "short\n").unwrap();
        assert!(query_text(&outputs, window).contains("1 lines total"));
        assert_eq!(query_outputs(&outputs, &query).unwrap(), NO_MATCHES);
    }

    #[test]
    fn store_linked_output_indexes_non_utf8_logs() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let log = dir.path().join(LINKED_LOG);
        fs::write(&log, NON_UTF8_BODY).unwrap();
        let stored = store_linked_output(&outputs, TOOL, CALL, &log, false, PREVIEW_BYTES).unwrap();

        let found = query_text(
            &outputs,
            OutputQuery {
                target: Some(stored.id),
                ..Default::default()
            },
        );

        assert!(found.contains(NON_UTF8_NEEDLE));
    }

    #[test_case("Full output: out_01 (use output_search with ref=\"out_01\")" ; "full_output_marker")]
    #[test_case("Page stored as out_01 (40000 bytes, 900 lines)\n# Title" ; "page_stored_marker")]
    #[test_case("[Output stored as out_01 (bash, 9 B, 1 lines)]\npayload" ; "stored_stub_marker")]
    fn store_output_reuses_existing_ref(text: &str) {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        store(&outputs, "payload");

        let result = store(&outputs, text);

        assert_eq!(result.id, "out_01");
        assert_eq!(result.path, outputs.join("out_01.txt"));
        assert!(result.stub.starts_with("[Output stored as out_01 (bash, "));
        assert!(!outputs.join("out_02.txt").exists());
        assert_eq!(
            read_manifest(&outputs.join(MANIFEST_FILE)).unwrap().len(),
            1
        );
    }

    #[test_case("intro\nPage stored as out_01 (40000 bytes, 900 lines)\npayload\n" ; "page_stored_marker_on_second_line")]
    #[test_case("intro\npayload line\nFull output: out_01 (use output_search with ref=\"out_01\")" ; "full_output_marker_on_last_line")]
    fn store_output_keeps_text_that_merely_mentions_a_ref(text: &str) {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        store(&outputs, "payload");

        let result = store(&outputs, text);

        assert_eq!(result.id, "out_02");
        assert_eq!(
            fs::read_to_string(outputs.join("out_02.txt")).unwrap(),
            text
        );
        assert_eq!(
            read_manifest(&outputs.join(MANIFEST_FILE)).unwrap().len(),
            2
        );
    }

    #[test]
    fn store_output_unknown_ref_falls_back_to_new_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");

        let result = store(&outputs, UNKNOWN_REF_TEXT);

        assert_eq!(result.id, "out_01");
        assert!(outputs.join("out_01.txt").exists());
    }

    #[test]
    fn compaction_manifest_is_none_without_stored_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        assert_eq!(format_compaction_manifest(&outputs), None);

        fs::create_dir_all(&outputs).unwrap();
        fs::write(outputs.join(MANIFEST_FILE), "").unwrap();
        assert_eq!(format_compaction_manifest(&outputs), None);
    }

    #[test]
    fn compaction_manifest_lists_stored_outputs_with_hint() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        store(&outputs, "first");
        store(&outputs, "second");

        let manifest = format_compaction_manifest(&outputs).unwrap();

        assert!(manifest.starts_with(COMPACTION_MANIFEST_HEADER));
        assert!(manifest.contains("- out_01 (bash, 5 B, 1 lines, plain)"));
        assert!(manifest.contains("- out_02 (bash, 6 B, 1 lines, plain)"));
        assert!(manifest.ends_with(COMPACTION_MANIFEST_FOOTER));
    }

    #[test]
    fn compaction_manifest_keeps_newest_outputs_within_budget() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        for _ in 0..MANIFEST_ROWS {
            store(&outputs, "payload");
        }

        let manifest = format_compaction_manifest(&outputs).unwrap();

        assert!(manifest.len() <= MAX_COMPACTION_MANIFEST_BYTES);
        assert!(manifest.contains(&format!("- out_{MANIFEST_ROWS} (")));
        assert!(!manifest.contains("- out_01 ("));
        assert!(manifest.contains("earlier stored outputs omitted"));
    }
}
