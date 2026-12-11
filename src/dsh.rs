//! DeepSeek Harness (dsh) session evidence for dsh-TUI (`dst`) panes.
//!
//! dsh-TUI reports its lifecycle to Herdr as the custom agent `dsh-tui`, but
//! never a session id. The pane's session is recovered from evidence the TUI
//! writes itself:
//!
//! 1. Its processes inherit the pane's `HERDR_PANE_ID`. Only `comm` and that
//!    one environment entry are used to find them (plus the *presence* of the
//!    two names that would move DSH off the stored key or endpoint; their
//!    values are never kept).
//! 2. `~/.dsh-tui/inject/servers.json` maps each running TUI's pid to the
//!    session it is attached to. That is the attached session, not a guess.
//! 3. Failing that, the one root `session.lock` those processes hold open.
//!
//! The session log is `$DSH_HOME/sessions/<project>/<id>/session.v4.jsonl.zstd`
//! (or `.jsonl` when compression is off), read once, streaming, from the
//! highest canonical generation only. Older generations are DSH's to migrate;
//! reading them here would present a historical format as current.
//!
//! Credentials: the balance collector reads `DEEPSEEK_API_KEY` from
//! `$DSH_HOME/.credentials.yaml` `refs`, else `$DSH_HOME/.env` — the same
//! precedence DSH uses, minus the layers this plugin cannot see. When one of
//! those hidden layers could supply another key (the launch environment or the
//! project `.env`), the pane is not attributed to the stored key at all.

use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The model route DSH uses for an API key on the official endpoint.
pub const OFFICIAL_PROVIDER_ID: &str = "deepseek-official";
/// DSH's browser sign-in route. Billed to a platform account this plugin has
/// no least-privilege way to read, so it never resolves to the key's balance.
pub const ACCOUNT_PROVIDER_ID: &str = "deepseek-account";

const CURRENT_FORMAT: u32 = 4;
const API_KEY_NAME: &str = "DEEPSEEK_API_KEY";
const BASE_URL_NAME: &str = "DEEPSEEK_BASE_URL";
/// Compressed log size past which the log is not read. The token sum needs
/// every row, so there is no bounded tail to fall back to.
const MAX_LOG_BYTES: u64 = 256 * 1024 * 1024;
/// Decompressed bytes one read may stream before it gives up.
const MAX_DECODED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_SMALL_FILE_BYTES: u64 = 1024 * 1024;
const MAX_TOPIC_CHARS: usize = 200;
/// How often [`wait_for_turn_end`] stats the log.
const TURN_POLL: Duration = Duration::from_millis(40);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DshPaths {
    /// `$DSH_HOME`, else `~/.dsh`.
    pub home: PathBuf,
    /// dsh-TUI's own state directory, `~/.dsh-tui`.
    pub tui_home: PathBuf,
}

impl DshPaths {
    pub fn from_env() -> Option<Self> {
        let user_home = std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)?;
        let home = std::env::var_os("DSH_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| user_home.join(".dsh"));
        Some(Self {
            home,
            tui_home: user_home.join(".dsh-tui"),
        })
    }

    #[cfg(test)]
    pub fn at(home: PathBuf, tui_home: PathBuf) -> Self {
        Self { home, tui_home }
    }

    fn sessions(&self) -> PathBuf {
        self.home.join("sessions")
    }
}

// --- Which session a pane is attached to -----------------------------------

/// What the pane's own TUI processes say about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaneProcess {
    /// Session id of the attached session, when exactly one is proven.
    pub session_id: Option<String>,
    /// The session's directory, when the open lock named it directly.
    pub session_dir: Option<PathBuf>,
    /// Whether any of the pane's dsh processes was launched with a non-empty
    /// `DEEPSEEK_API_KEY` or `DEEPSEEK_BASE_URL`. DSH ranks the launch
    /// environment above both `.env` files, so the stored key is then not
    /// provably the one in use.
    pub launch_env_overrides: bool,
}

/// Recover the attached session for one pane from `/proc`. Without `/proc`
/// (macOS) nothing is found, and nothing is guessed.
pub fn pane_process(paths: &DshPaths, pane_id: &str) -> PaneProcess {
    pane_process_at(Path::new("/proc"), paths, pane_id)
}

fn pane_process_at(proc_root: &Path, paths: &DshPaths, pane_id: &str) -> PaneProcess {
    let mut pids = BTreeSet::new();
    let mut launch_env_overrides = false;
    // Node's process title for every dsh-TUI process (launcher, TUI, and the
    // in-process DSH host).
    for process in crate::process::processes_named(proc_root, "dsh-tui") {
        if crate::process::pane_id_from_environ(&process.environ) != Some(pane_id) {
            continue;
        }
        pids.insert(process.pid);
        launch_env_overrides |= process
            .environ
            .split(|byte| *byte == 0)
            .any(|entry| is_set(entry, API_KEY_NAME) || is_set(entry, BASE_URL_NAME));
    }
    if pids.is_empty() {
        return PaneProcess::default();
    }
    let mut result = PaneProcess {
        launch_env_overrides,
        ..PaneProcess::default()
    };
    if let Some(session_id) = attached_session(&paths.tui_home, &pids) {
        result.session_id = Some(session_id);
    } else if let Some((dir, id)) = locked_root_session(proc_root, &paths.sessions(), &pids) {
        result.session_id = Some(id);
        result.session_dir = Some(dir);
    }
    result
}

/// `NAME=<non-empty>` — presence only; the value is not returned.
fn is_set(entry: &[u8], name: &str) -> bool {
    entry
        .strip_prefix(name.as_bytes())
        .and_then(|rest| rest.strip_prefix(b"="))
        .is_some_and(|value| !value.iter().all(u8::is_ascii_whitespace))
}

#[derive(Deserialize)]
struct InjectServer {
    pid: u32,
    #[serde(rename = "sessionId")]
    session_id: String,
}

/// The session dsh-TUI's inject server says one of `pids` is attached to.
fn attached_session(tui_home: &Path, pids: &BTreeSet<u32>) -> Option<String> {
    let raw = read_small(&tui_home.join("inject").join("servers.json"))?;
    let servers: Vec<InjectServer> = serde_json::from_str(&raw).ok()?;
    let sessions = servers
        .into_iter()
        .filter(|server| pids.contains(&server.pid) && is_session_id(&server.session_id))
        .map(|server| server.session_id)
        .collect::<BTreeSet<_>>();
    // Two attached sessions for one pane is not one answer.
    single(sessions)
}

/// The one root (delegation depth 0) session whose lock `pids` hold open,
/// with the id its own header records. In-process subagents lock their own
/// child sessions; those never name the pane.
fn locked_root_session(
    proc_root: &Path,
    sessions_root: &Path,
    pids: &BTreeSet<u32>,
) -> Option<(PathBuf, String)> {
    let mut roots = BTreeSet::new();
    for pid in pids {
        let fd_dir = proc_root.join(pid.to_string()).join("fd");
        for entry in fs::read_dir(fd_dir).into_iter().flatten().flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if target.file_name().and_then(|name| name.to_str()) != Some("session.lock") {
                continue;
            }
            let Some(dir) = target.parent() else {
                continue;
            };
            if let Some(id) = root_session_id(dir, sessions_root) {
                roots.insert((dir.to_path_buf(), id));
            }
        }
    }
    single(roots)
}

/// The id of the root session stored in `dir`, when `dir` is a session
/// directory of this store and is the one DSH derives from that id — so a
/// copied or renamed log cannot answer for another session.
fn root_session_id(dir: &Path, sessions_root: &Path) -> Option<String> {
    let in_store = dir
        .parent()
        .and_then(Path::parent)
        .is_some_and(|root| root == sessions_root);
    if !in_store {
        return None;
    }
    let header = session_header(dir)?;
    let owned = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| encode_segment(&header.id).as_deref() == Some(name));
    (owned && header.delegation_depth.unwrap_or(0) == 0).then_some(header.id)
}

/// The only element of `set`, or nothing when there are none or several.
fn single<T>(set: BTreeSet<T>) -> Option<T> {
    if set.len() != 1 {
        return None;
    }
    set.into_iter().next()
}

/// DSH session ids are opaque strings (a UUID from dsh-TUI, `session-<uuid>`
/// from other front ends). Anything bounded and printable is accepted; the
/// path is always derived through [`encode_segment`].
fn is_session_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

/// DSH's `encodeSegment`: `[A-Za-z0-9._-]` pass through, every other UTF-16
/// code unit (including `~`) becomes `~XXXX`, and `.` / `..` are escaped.
fn encode_segment(raw: &str) -> Option<String> {
    use std::fmt::Write as _;
    match raw {
        "" => return None,
        "." => return Some("~002E".to_string()),
        ".." => return Some("~002E~002E".to_string()),
        _ => {}
    }
    let mut out = String::with_capacity(raw.len());
    for unit in raw.encode_utf16() {
        match char::from_u32(u32::from(unit)) {
            Some(c) if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') => out.push(c),
            _ => {
                let _ = write!(out, "~{unit:04X}");
            }
        }
    }
    Some(out)
}

/// Locate a session directory by id under any project directory.
fn session_dir(paths: &DshPaths, session_id: &str) -> Option<PathBuf> {
    if !is_session_id(session_id) {
        return None;
    }
    let segment = encode_segment(session_id)?;
    let found = fs::read_dir(paths.sessions())
        .into_iter()
        .flatten()
        .flatten()
        .map(|project| project.path().join(&segment))
        .filter(|candidate| candidate.is_dir())
        .collect::<BTreeSet<_>>();
    // A session id is owned by one project directory. Two is corrupt state,
    // not a choice to make by iteration order.
    single(found)
}

/// The pane's session directory and the id its log must name: Herdr's id when
/// it reports one, else the id the pane's own TUI processes prove.
fn attached_dir<'a>(
    paths: &DshPaths,
    herdr_session: Option<&'a str>,
    process: &'a PaneProcess,
) -> Option<(PathBuf, &'a str)> {
    match herdr_session.filter(|id| !id.is_empty()) {
        Some(id) => Some((session_dir(paths, id)?, id)),
        None => {
            let id = process.session_id.as_deref()?;
            let dir = match &process.session_dir {
                Some(dir) => dir.clone(),
                None => session_dir(paths, id)?,
            };
            Some((dir, id))
        }
    }
}

// --- The session log --------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct LogFile {
    path: PathBuf,
    compressed: bool,
}

/// The session's current log, when its highest generation is the format this
/// reader understands.
///
/// Mirrors DSH's own precedence: the highest canonical generation wins, and a
/// root that mixes raw and compressed files of that generation is refused, as
/// DSH refuses it.
fn current_log(dir: &Path) -> Option<LogFile> {
    let mut best: Option<(u32, Vec<LogFile>)> = None;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let Some((version, compressed)) = entry.file_name().to_str().and_then(parse_log_name)
        else {
            continue;
        };
        let file = LogFile {
            path: entry.path(),
            compressed,
        };
        match &mut best {
            Some((current, files)) if *current == version => files.push(file),
            Some((current, _)) if *current > version => {}
            _ => best = Some((version, vec![file])),
        }
    }
    let (version, mut files) = best?;
    (version == CURRENT_FORMAT && files.len() == 1)
        .then(|| files.pop())
        .flatten()
}

/// `session.jsonl[.zstd]` is generation 0; `session.vN.jsonl[.zstd]` is N.
fn parse_log_name(name: &str) -> Option<(u32, bool)> {
    let (stem, compressed) = match name.strip_suffix(".zstd") {
        Some(stem) => (stem, true),
        None => (name, false),
    };
    let stem = stem.strip_suffix(".jsonl")?;
    if stem == "session" {
        return Some((0, compressed));
    }
    let version = stem.strip_prefix("session.v")?;
    if version.is_empty() || !version.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((version.parse().ok()?, compressed))
}

fn open_lines(log: &LogFile) -> Option<Box<dyn BufRead>> {
    let file = fs::File::open(&log.path).ok()?;
    if log.compressed {
        // Concatenated independent frames, one per append batch. A torn final
        // frame ends the stream with an error; everything before it stands.
        let decoder = zstd::stream::read::Decoder::new(file).ok()?;
        Some(Box::new(BufReader::new(decoder.take(MAX_DECODED_BYTES))))
    } else {
        Some(Box::new(BufReader::new(file.take(MAX_DECODED_BYTES))))
    }
}

#[derive(Deserialize)]
struct SessionHeader {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    id: String,
    #[serde(default, rename = "delegationDepth")]
    delegation_depth: Option<u64>,
    #[serde(default)]
    cwd: Option<String>,
}

/// The header (first row) of the session's current log. Immutable once
/// written, so a prefix read is the whole answer.
fn session_header(dir: &Path) -> Option<SessionHeader> {
    let mut first = String::new();
    open_lines(&current_log(dir)?)?.read_line(&mut first).ok()?;
    let header: SessionHeader = serde_json::from_str(first.trim_end()).ok()?;
    (header.kind == "session" && is_session_id(&header.id)).then_some(header)
}

/// Everything the sidebar needs from one session log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionEvidence {
    pub session_id: Option<String>,
    /// The project directory the session was started in (DSH's invocation
    /// cwd, where its project `.env` lives).
    pub cwd: Option<String>,
    /// Model route of the newest model-bearing event.
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    /// Newest `session/title`.
    pub title: Option<String>,
    /// Newest prompt the user typed, for a session that has no title yet.
    pub last_prompt: Option<String>,
    /// Tokens the newest completed request occupied, unless a compaction
    /// has since replaced that context or the model has changed under it.
    pub context_tokens: Option<u64>,
    /// Window DSH sent for the current model (`request/context`).
    pub context_window: Option<u64>,
    /// Usage of the newest request that reported any.
    pub last_request: Option<TokenTotals>,
    /// Sum over every request in the log.
    pub totals: TokenTotals,
    /// A `turn/start` with no `turn/end` after it: DSH is still writing.
    pub turn_open: bool,
}

/// Per-request token counts as DSH records them. `input` is the uncached
/// part of the prompt; cache reads and writes are counted separately.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenTotals {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl TokenTotals {
    pub fn all(self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    fn add(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionLookup {
    Found(Box<SessionEvidence>),
    /// No pane process, no attached session, or no session directory yet.
    Missing,
    /// The log exists but its generation, size, or contents are unusable, or
    /// its header names another session.
    Unreadable,
}

/// The pane's session: the id Herdr reports when it has one, else the id the
/// pane's own TUI processes prove.
pub fn resolve_session(
    paths: &DshPaths,
    herdr_session: Option<&str>,
    process: &PaneProcess,
) -> SessionLookup {
    let Some((dir, expected)) = attached_dir(paths, herdr_session, process) else {
        return SessionLookup::Missing;
    };
    match read_session(&dir) {
        // The log's own header must name the session that was asked for.
        Some(evidence) if evidence.session_id.as_deref() == Some(expected) => {
            SessionLookup::Found(Box::new(evidence))
        }
        Some(_) | None => SessionLookup::Unreadable,
    }
}

/// Block until the pane's session log shows no open turn or `timeout`
/// passes. The log is re-read only when its mtime or size moves, so waiting
/// on an unchanged log costs a directory listing and a `stat` per poll.
pub fn wait_for_turn_end(
    paths: &DshPaths,
    herdr_session: Option<&str>,
    pane_id: &str,
    timeout: Duration,
) {
    let started = Instant::now();
    // Only the session id is needed here, so a Herdr-reported one saves the
    // `/proc` scan.
    let process = if herdr_session.is_some_and(|id| !id.is_empty()) {
        PaneProcess::default()
    } else {
        pane_process(paths, pane_id)
    };
    let Some((dir, _)) = attached_dir(paths, herdr_session, &process) else {
        return;
    };
    let mut seen = None;
    loop {
        let Some(log) = current_log(&dir) else {
            return;
        };
        let stamp = fs::metadata(&log.path)
            .ok()
            .map(|metadata| (metadata.modified().ok(), metadata.len()));
        if stamp != seen {
            seen = stamp;
            if !read_log(&log).is_some_and(|evidence| evidence.turn_open) {
                return;
            }
        }
        if started.elapsed() >= timeout {
            return;
        }
        std::thread::sleep(TURN_POLL);
    }
}

fn read_session(dir: &Path) -> Option<SessionEvidence> {
    read_log(&current_log(dir)?)
}

fn read_log(log: &LogFile) -> Option<SessionEvidence> {
    if fs::metadata(&log.path).ok()?.len() > MAX_LOG_BYTES {
        return None;
    }
    let mut lines = open_lines(log)?;
    let mut reader = LogReader::default();
    let mut line = String::new();
    loop {
        line.clear();
        match lines.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => reader.row(line.trim_end()),
            // A torn tail: keep everything already read.
            Err(_) => break,
        }
    }
    reader.finish()
}

/// A row's `data`, typed per row kind.
#[derive(Deserialize)]
struct Row<T> {
    data: Option<T>,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(default, rename = "inputTokens")]
    input: u64,
    #[serde(default, rename = "outputTokens")]
    output: u64,
    #[serde(default, rename = "cacheReadTokens")]
    cache_read: u64,
    #[serde(default, rename = "cacheWriteTokens")]
    cache_write: u64,
    #[serde(default, rename = "totalTokens")]
    total: Option<u64>,
}

impl Usage {
    fn tokens(&self) -> TokenTotals {
        TokenTotals {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
        }
    }
}

#[derive(Deserialize)]
struct AssistantData {
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default)]
    message: Option<AssistantMessage>,
}

#[derive(Deserialize)]
struct AssistantMessage {
    #[serde(default)]
    source: Option<ModelRef>,
}

#[derive(Deserialize)]
struct ModelRef {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, rename = "contextWindow")]
    context_window: Option<u64>,
}

#[derive(Deserialize)]
struct TitleData {
    #[serde(default)]
    title: Option<String>,
}

#[derive(Deserialize)]
struct UserData {
    #[serde(default)]
    content: Vec<serde_json::Value>,
    #[serde(default)]
    source: Option<UserSource>,
}

#[derive(Deserialize)]
struct UserSource {
    #[serde(default)]
    kind: String,
}

/// A model route: provider id and model id, either possibly absent.
type Route = (Option<String>, Option<String>);

/// Folds a session log, oldest row first, into [`SessionEvidence`].
#[derive(Default)]
struct LogReader {
    evidence: SessionEvidence,
    saw_header: bool,
    /// Tokens the newest request occupied, cleared when the context it
    /// measured is replaced (compaction) or re-routed (model switch).
    occupied: Option<u64>,
    /// The route the newest `request/context` window was sent for.
    window_route: Option<Route>,
}

impl LogReader {
    /// Every DSH row starts with `{"type":"<kind>"`. Rows of other kinds
    /// (tool results are the bulk of a log) are skipped on that prefix
    /// without deserializing. An incomplete final row is a torn write and
    /// fails to parse, so it is skipped too.
    fn row(&mut self, row: &str) {
        let Some(kind) = row_type(row) else {
            return;
        };
        match kind {
            "session" => self.header(row),
            "assistant/message" => {
                if let Some(data) = row_data::<AssistantData>(row) {
                    self.assistant(data);
                }
            }
            "model/selection" | "request/context" => {
                if let Some(data) = row_data::<ModelRef>(row) {
                    self.model(data, kind == "request/context");
                }
            }
            "session/title" => {
                if let Some(title) = row_data::<TitleData>(row)
                    .and_then(|data| data.title)
                    .map(|title| clean_text(&title))
                    .filter(|title| !title.is_empty())
                {
                    self.evidence.title = Some(title);
                }
            }
            // Only a prompt the user typed; reminders, time context, and
            // subagent reports are also `user/message` rows. The substring
            // check spares parsing every one of them.
            "user/message" if row.contains(r#""source":{"kind":"user""#) => {
                if let Some(prompt) = row_data::<UserData>(row).and_then(typed_prompt) {
                    self.evidence.last_prompt = Some(prompt);
                }
            }
            "compaction/end" => self.occupied = None,
            "turn/start" => self.evidence.turn_open = true,
            "turn/end" => self.evidence.turn_open = false,
            _ => {}
        }
    }

    fn header(&mut self, row: &str) {
        match serde_json::from_str::<SessionHeader>(row) {
            Ok(header) => {
                self.evidence.cwd = header.cwd.filter(|cwd| !cwd.is_empty());
                self.evidence.session_id = Some(header.id).filter(|id| is_session_id(id));
                self.saw_header = true;
            }
            // A complete header row whose fields are not the expected shape
            // still marks the log as a session log, just without an id.
            Err(_) => {
                self.saw_header |= serde_json::from_str::<serde::de::IgnoredAny>(row).is_ok();
            }
        }
    }

    fn assistant(&mut self, data: AssistantData) {
        if let Some(source) = data.message.and_then(|message| message.source) {
            self.switch_model(source.provider, source.model);
        }
        let Some(usage) = data.usage else {
            return;
        };
        let tokens = usage.tokens();
        self.evidence.totals.add(tokens);
        let occupied = usage.total.unwrap_or_else(|| tokens.all());
        if occupied > 0 {
            self.occupied = Some(occupied);
            self.evidence.last_request = Some(tokens);
        }
    }

    fn model(&mut self, data: ModelRef, is_request: bool) {
        let named = self.switch_model(data.provider, data.model);
        let window = data.context_window.filter(|window| *window > 0);
        if let (true, true, Some(window)) = (is_request, named, window) {
            self.evidence.context_window = Some(window);
            self.window_route = Some((
                self.evidence.provider_id.clone(),
                self.evidence.model_id.clone(),
            ));
        }
    }

    /// Record the newest model route, dropping the context reading when it
    /// changed. Returns whether the row named a route at all.
    fn switch_model(&mut self, provider: Option<String>, model: Option<String>) -> bool {
        let provider = provider.filter(|value| !value.is_empty());
        let model = model.filter(|value| !value.is_empty());
        if provider.is_none() && model.is_none() {
            return false;
        }
        let evidence = &mut self.evidence;
        let had_route = evidence.provider_id.is_some() || evidence.model_id.is_some();
        if had_route && (provider != evidence.provider_id || model != evidence.model_id) {
            self.occupied = None;
        }
        evidence.provider_id = provider;
        evidence.model_id = model;
        true
    }

    fn finish(mut self) -> Option<SessionEvidence> {
        if !self.saw_header {
            return None;
        }
        let evidence = &mut self.evidence;
        // The window is only this model's when the newest `request/context`
        // named the model the session runs now.
        let window_current = self.window_route.is_some_and(|(provider, model)| {
            provider == evidence.provider_id && model == evidence.model_id
        });
        if !window_current {
            evidence.context_window = None;
        }
        evidence.context_tokens = self.occupied;
        Some(self.evidence)
    }
}

/// `{"type":"<kind>",...` — every DSH row starts with its type.
fn row_type(row: &str) -> Option<&str> {
    let rest = row.strip_prefix(r#"{"type":""#)?;
    rest.split_once('"').map(|(kind, _)| kind)
}

fn row_data<T: serde::de::DeserializeOwned>(row: &str) -> Option<T> {
    serde_json::from_str::<Row<T>>(row).ok()?.data
}

/// The text blocks of a prompt whose source is the user.
fn typed_prompt(data: UserData) -> Option<String> {
    if data.source.is_none_or(|source| source.kind != "user") {
        return None;
    }
    let text = data
        .content
        .iter()
        .filter(|block| block.get("type").and_then(serde_json::Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let text = clean_text(&text);
    (!text.is_empty()).then_some(text)
}

/// Control characters become spaces, runs of whitespace collapse, and the
/// result is capped, so a title cannot smuggle terminal escapes into the
/// sidebar or hold an unbounded string.
fn clean_text(value: &str) -> String {
    let words = value
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    words.chars().take(MAX_TOPIC_CHARS).collect()
}

fn read_small(path: &Path) -> Option<String> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_SMALL_FILE_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

// --- Credentials -----------------------------------------------------------

/// One credential layer's answer for one name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer<'a> {
    Value(&'a str),
    Absent,
    /// Present but not in a shape this reader can parse; it may hold a value,
    /// so lower layers must not be consulted.
    Unreadable,
}

/// A credential file, read once.
enum LayerFile {
    Missing,
    Unreadable,
    Text(String),
}

impl LayerFile {
    fn read(path: &Path) -> Self {
        if !path.exists() {
            return Self::Missing;
        }
        match read_small(path) {
            Some(text) => Self::Text(text),
            None => Self::Unreadable,
        }
    }

    fn lookup<'a>(&'a self, name: &str, parse: fn(&'a str, &str) -> Layer<'a>) -> Layer<'a> {
        match self {
            Self::Missing => Layer::Absent,
            Self::Unreadable => Layer::Unreadable,
            Self::Text(text) => parse(text, name),
        }
    }
}

/// The two layers of DSH's key resolution this plugin can read.
struct Store {
    /// `$DSH_HOME/.credentials.yaml`, read for `refs.<name>`.
    credentials: LayerFile,
    /// `$DSH_HOME/.env`.
    home_env: LayerFile,
}

impl Store {
    fn read(paths: &DshPaths) -> Self {
        Self {
            credentials: LayerFile::read(&paths.home.join(".credentials.yaml")),
            home_env: LayerFile::read(&paths.home.join(".env")),
        }
    }

    fn stored(&self, name: &str) -> Layer<'_> {
        self.credentials.lookup(name, parse_stored_ref)
    }

    fn home_env(&self, name: &str) -> Layer<'_> {
        self.home_env.lookup(name, parse_dotenv)
    }

    /// Stored `refs` first; an unreadable stored entry never falls back.
    fn api_key(&self) -> Option<&str> {
        match self.stored(API_KEY_NAME) {
            Layer::Value(value) => Some(value),
            Layer::Unreadable => None,
            Layer::Absent => match self.home_env(API_KEY_NAME) {
                Layer::Value(value) => Some(value),
                Layer::Absent | Layer::Unreadable => None,
            },
        }
    }
}

/// The API key DSH would send on `deepseek-official`, from the layers this
/// plugin can read: stored `refs`, then `$DSH_HOME/.env`.
pub fn api_key(paths: &DshPaths) -> Option<String> {
    Store::read(paths).api_key().map(str::to_string)
}

/// Whether a pane in a session started in `session_cwd` provably spends the
/// stored API key on the official endpoint.
///
/// DSH resolves the key from the stored file, then the launch environment,
/// then the project `.env`, then the home `.env`; the endpoint comes from the
/// launch environment and both `.env` files (or a `baseURL` in the profile).
/// Anything that could move either off what [`api_key`] read is a reason to
/// show no balance.
pub fn official_key_in_use(
    paths: &DshPaths,
    session_cwd: Option<&str>,
    launch_env_overrides: bool,
) -> bool {
    let store = Store::read(paths);
    if store.api_key().is_none() {
        return false;
    }
    let project_env = match session_cwd.filter(|cwd| !cwd.is_empty()) {
        Some(cwd) => LayerFile::read(&Path::new(cwd).join(".env")),
        None => LayerFile::Missing,
    };
    let project_sets = |name: &str| project_env.lookup(name, parse_dotenv) != Layer::Absent;
    // The launch environment and a project `.env` both rank above the home
    // `.env`; only a stored key outranks them.
    let key_stored = matches!(store.stored(API_KEY_NAME), Layer::Value(_));
    let key_hidden = !key_stored && (launch_env_overrides || project_sets(API_KEY_NAME));
    let endpoint_moved = launch_env_overrides
        || project_sets(BASE_URL_NAME)
        || store.home_env(BASE_URL_NAME) != Layer::Absent
        || store.stored(BASE_URL_NAME) != Layer::Absent
        || profile_sets_base_url(paths);
    !key_hidden && !endpoint_moved
}

/// Any profile's `baseURL`. Profiles are not tied to a pane, so one that
/// moves the endpoint anywhere withholds the balance everywhere.
fn profile_sets_base_url(paths: &DshPaths) -> bool {
    fs::read_dir(paths.home.join("profiles"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|profile| {
            ["cordis.yml", "cordis.patch.yml"].iter().any(|name| {
                read_small(&profile.path().join(name)).is_some_and(|text| {
                    text.lines()
                        .any(|line| line.trim_start().starts_with("baseURL"))
                })
            })
        })
}

/// `refs.<name>` in `.credentials.yaml`. Only single-line scalars are read; a
/// block scalar is reported unreadable rather than guessed.
fn parse_stored_ref<'a>(text: &'a str, name: &str) -> Layer<'a> {
    let mut in_refs = false;
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if !indented {
            in_refs = line.trim_end() == "refs:";
            continue;
        }
        if !in_refs {
            continue;
        }
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        if unquote(key) != name {
            continue;
        }
        let value = value.trim();
        if value.is_empty() || value.starts_with('|') || value.starts_with('>') {
            return Layer::Unreadable;
        }
        return non_empty(unquote(strip_inline_comment(value)));
    }
    Layer::Absent
}

/// `NAME=value` in a dotenv file. The last assignment wins, as in dotenv.
fn parse_dotenv<'a>(text: &'a str, name: &str) -> Layer<'a> {
    let mut found = Layer::Absent;
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == name {
            found = non_empty(unquote(strip_inline_comment(value.trim())));
        }
    }
    found
}

fn non_empty(value: &str) -> Layer<'_> {
    if value.is_empty() {
        Layer::Absent
    } else {
        Layer::Value(value)
    }
}

fn strip_inline_comment(value: &str) -> &str {
    if value.starts_with('"') || value.starts_with('\'') {
        return value;
    }
    value.split(" #").next().unwrap_or(value).trim_end()
}

fn unquote(value: &str) -> &str {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    const ID: &str = "271e52ae-85b6-4965-a081-357c945d9ac4";

    fn header(id: &str, depth: u64) -> String {
        format!(
            r#"{{"type":"session","version":4,"id":"{id}","createdAt":1,"cwd":"/work/app","isSeeded":false,"delegationDepth":{depth}}}"#
        )
    }

    fn assistant(model: &str, input: u64, output: u64, read: u64, write: u64) -> String {
        format!(
            r#"{{"type":"assistant/message","seq":9,"time":2,"data":{{"turn":1,"step":1,"message":{{"role":"assistant","content":[],"source":{{"kind":"model","provider":"deepseek-official","model":"{model}"}}}},"usage":{{"inputTokens":{input},"outputTokens":{output},"cacheReadTokens":{read},"cacheWriteTokens":{write},"totalTokens":{}}},"stream":[]}}}}"#,
            input + output + read + write
        )
    }

    fn request_context(model: &str, window: u64) -> String {
        format!(
            r#"{{"type":"request/context","seq":3,"time":2,"data":{{"provider":"deepseek-official","model":"{model}","contextWindow":{window}}}}}"#
        )
    }

    fn user(text: &str, kind: &str) -> String {
        format!(
            r#"{{"type":"user/message","seq":5,"time":2,"data":{{"content":[{{"type":"text","text":"{text}"}}],"source":{{"kind":"{kind}"}},"role":"user"}},"surfaceOp":"append"}}"#
        )
    }

    fn title(text: &str) -> String {
        format!(r#"{{"type":"session/title","seq":7,"time":2,"data":{{"title":"{text}"}}}}"#)
    }

    fn write_session(
        root: &Path,
        project: &str,
        id: &str,
        rows: &[String],
        compressed: bool,
    ) -> PathBuf {
        let dir = root.join("sessions").join(project).join(id);
        fs::create_dir_all(&dir).unwrap();
        let body = rows.join("\n") + "\n";
        if compressed {
            let mut file = fs::File::create(dir.join("session.v4.jsonl.zstd")).unwrap();
            // Two frames, as DSH writes one per append batch.
            let split = rows[0].len() + 1;
            file.write_all(&zstd::encode_all(&body.as_bytes()[..split], 0).unwrap())
                .unwrap();
            file.write_all(&zstd::encode_all(&body.as_bytes()[split..], 0).unwrap())
                .unwrap();
        } else {
            fs::write(dir.join("session.v4.jsonl"), body).unwrap();
        }
        fs::write(dir.join("session.lock"), "").unwrap();
        dir
    }

    fn base_rows() -> Vec<String> {
        vec![
            header(ID, 0),
            r#"{"type":"model/selection","seq":1,"time":1,"data":{"provider":"deepseek-official","model":"deepseek-flash","reasoningEffort":"max"}}"#.to_string(),
            user("first prompt", "user"),
            request_context("deepseek-flash", 1_000_000),
            assistant("deepseek-flash", 100, 50, 1_000, 0),
            user("Time sampled while preparing turn 1", "time-context"),
            assistant("deepseek-flash", 200, 40, 10_000, 500),
            title("Fix the parser"),
        ]
    }

    #[test]
    fn reads_model_title_context_and_totals_from_a_compressed_log() {
        let dir = tempdir().unwrap();
        let session = write_session(dir.path(), "--work-app--", ID, &base_rows(), true);
        let evidence = read_session(&session).expect("evidence");
        assert_eq!(evidence.session_id.as_deref(), Some(ID));
        assert_eq!(evidence.cwd.as_deref(), Some("/work/app"));
        assert_eq!(evidence.provider_id.as_deref(), Some(OFFICIAL_PROVIDER_ID));
        assert_eq!(evidence.model_id.as_deref(), Some("deepseek-flash"));
        assert_eq!(evidence.title.as_deref(), Some("Fix the parser"));
        assert_eq!(evidence.last_prompt.as_deref(), Some("first prompt"));
        // Newest request: 200 + 40 + 10_000 + 500.
        assert_eq!(evidence.context_tokens, Some(10_740));
        assert_eq!(evidence.context_window, Some(1_000_000));
        assert_eq!(
            evidence.last_request,
            Some(TokenTotals {
                input: 200,
                output: 40,
                cache_read: 10_000,
                cache_write: 500,
            })
        );
        assert_eq!(
            evidence.totals,
            TokenTotals {
                input: 300,
                output: 90,
                cache_read: 11_000,
                cache_write: 500,
            }
        );
        assert_eq!(evidence.totals.all(), 11_890);
    }

    #[test]
    fn raw_log_reads_the_same_as_compressed() {
        let dir = tempdir().unwrap();
        let raw = write_session(dir.path(), "a", ID, &base_rows(), false);
        let other = tempdir().unwrap();
        let zst = write_session(other.path(), "a", ID, &base_rows(), true);
        assert_eq!(read_session(&raw), read_session(&zst));
    }

    #[test]
    fn compaction_after_the_last_request_drops_context_but_keeps_totals() {
        let mut rows = base_rows();
        rows.push(
            r#"{"type":"compaction/end","seq":20,"time":3,"data":{"compactionId":"c","turn":1}}"#
                .to_string(),
        );
        let dir = tempdir().unwrap();
        let evidence = read_session(&write_session(dir.path(), "a", ID, &rows, true)).unwrap();
        assert_eq!(evidence.context_tokens, None);
        assert_eq!(evidence.totals.all(), 11_890);
    }

    #[test]
    fn a_model_switch_drops_the_old_window_and_context() {
        let mut rows = base_rows();
        rows.push(r#"{"type":"model/selection","seq":21,"time":3,"data":{"provider":"deepseek-official","model":"deepseek-v4-pro"}}"#.to_string());
        let dir = tempdir().unwrap();
        let evidence = read_session(&write_session(dir.path(), "a", ID, &rows, false)).unwrap();
        assert_eq!(evidence.model_id.as_deref(), Some("deepseek-v4-pro"));
        assert_eq!(evidence.context_window, None);
        assert_eq!(evidence.context_tokens, None);
        // The next request re-establishes both for the new model.
        rows.push(request_context("deepseek-v4-pro", 500_000));
        rows.push(assistant("deepseek-v4-pro", 10, 10, 100, 0));
        let other = tempdir().unwrap();
        let evidence = read_session(&write_session(other.path(), "a", ID, &rows, false)).unwrap();
        assert_eq!(evidence.context_window, Some(500_000));
        assert_eq!(evidence.context_tokens, Some(120));
    }

    #[test]
    fn a_torn_final_line_keeps_every_complete_row() {
        let dir = tempdir().unwrap();
        let session = write_session(dir.path(), "a", ID, &base_rows(), false);
        let log = session.join("session.v4.jsonl");
        let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(br#"{"type":"assistant/message","seq":99,"data":{"usage":{"inputTok"#)
            .unwrap();
        let evidence = read_session(&session).unwrap();
        assert_eq!(evidence.context_tokens, Some(10_740));
    }

    #[test]
    fn a_torn_final_zstd_frame_keeps_earlier_frames() {
        let dir = tempdir().unwrap();
        let session = write_session(dir.path(), "a", ID, &base_rows(), true);
        let log = session.join("session.v4.jsonl.zstd");
        let tail = zstd::encode_all(
            &b"{\"type\":\"session/title\",\"data\":{\"title\":\"late\"}}\n"[..],
            0,
        )
        .unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(&tail[..tail.len() / 2]).unwrap();
        let evidence = read_session(&session).unwrap();
        assert_eq!(evidence.title.as_deref(), Some("Fix the parser"));
    }

    #[test]
    fn highest_generation_wins_and_only_v4_is_read() {
        let dir = tempdir().unwrap();
        let session = write_session(dir.path(), "a", ID, &base_rows(), true);
        // A retained historical generation never shadows the current one.
        fs::write(session.join("session.v3.jsonl.zstd"), b"junk").unwrap();
        assert!(read_session(&session).is_some());
        // A newer generation this reader does not know is not read as v4.
        fs::write(session.join("session.v5.jsonl.zstd"), b"junk").unwrap();
        assert_eq!(current_log(&session), None);
        assert_eq!(read_session(&session), None);
    }

    #[test]
    fn a_legacy_generation_is_shadowed_by_v4_and_never_read_alone() {
        let dir = tempdir().unwrap();
        let session = write_session(dir.path(), "a", ID, &base_rows(), false);
        // DSH keeps the pre-v4 log beside the migrated one for a while.
        fs::write(session.join("session.jsonl"), header(ID, 0) + "\n").unwrap();
        let current = current_log(&session).unwrap();
        assert_eq!(current.path, session.join("session.v4.jsonl"));
        assert!(!current.compressed);
        assert!(read_session(&session).is_some());
        // Once only the old generation is left, it is DSH's to migrate.
        fs::remove_file(session.join("session.v4.jsonl")).unwrap();
        assert_eq!(current_log(&session), None);
    }

    #[test]
    fn compression_switching_between_generations_follows_the_newest() {
        let dir = tempdir().unwrap();
        // A compressed v4 next to a raw historical v3: the v4 encoding decides.
        let session = write_session(dir.path(), "a", ID, &base_rows(), true);
        fs::write(session.join("session.v3.jsonl"), header(ID, 0) + "\n").unwrap();
        let current = current_log(&session).unwrap();
        assert!(current.compressed);
        assert_eq!(
            read_session(&session).unwrap().title.as_deref(),
            Some("Fix the parser")
        );
    }

    #[test]
    fn mixed_encodings_of_the_current_generation_are_refused() {
        let dir = tempdir().unwrap();
        let session = write_session(dir.path(), "a", ID, &base_rows(), true);
        fs::write(session.join("session.v4.jsonl"), base_rows().join("\n")).unwrap();
        assert_eq!(current_log(&session), None);
    }

    #[test]
    fn log_names_parse_by_generation() {
        assert_eq!(parse_log_name("session.jsonl.zstd"), Some((0, true)));
        assert_eq!(parse_log_name("session.v4.jsonl"), Some((4, false)));
        assert_eq!(parse_log_name("session.v12.jsonl.zstd"), Some((12, true)));
        assert_eq!(parse_log_name("session.lock"), None);
        assert_eq!(parse_log_name("session.vx.jsonl"), None);
        assert_eq!(parse_log_name("session.v4.jsonl.tmp"), None);
    }

    #[test]
    fn an_open_turn_is_reported_until_its_end_is_written() {
        let mut rows = base_rows();
        rows.push(r#"{"type":"turn/start","seq":30,"time":4,"data":{"turn":2}}"#.to_string());
        let dir = tempdir().unwrap();
        let session = write_session(dir.path(), "a", ID, &rows, false);
        assert!(read_session(&session).unwrap().turn_open);
        let paths = DshPaths::at(dir.path().to_path_buf(), dir.path().join("tui"));
        let started = std::time::Instant::now();
        wait_for_turn_end(
            &paths,
            Some(ID),
            "w1:p1",
            std::time::Duration::from_millis(120),
        );
        assert!(started.elapsed() >= std::time::Duration::from_millis(120));
        rows.push(r#"{"type":"turn/end","seq":31,"time":5,"data":{"turn":2}}"#.to_string());
        fs::write(session.join("session.v4.jsonl"), rows.join("\n") + "\n").unwrap();
        assert!(!read_session(&session).unwrap().turn_open);
        let started = std::time::Instant::now();
        wait_for_turn_end(&paths, Some(ID), "w1:p1", std::time::Duration::from_secs(5));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn a_torn_final_prompt_keeps_the_previous_one() {
        let dir = tempdir().unwrap();
        let session = write_session(
            dir.path(),
            "a",
            ID,
            &[header(ID, 0), user("first prompt", "user")],
            false,
        );
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(session.join("session.v4.jsonl"))
            .unwrap();
        file.write_all(br#"{"type":"user/message","data":{"content":[{"type":"text","text":"sec"#)
            .unwrap();
        let evidence = read_session(&session).unwrap();
        assert_eq!(evidence.last_prompt.as_deref(), Some("first prompt"));
    }

    #[test]
    fn only_a_row_whose_own_source_is_the_user_is_a_prompt() {
        // A system row that quotes a user-sourced block deeper inside is not
        // a typed prompt.
        let nested = r#"{"type":"user/message","seq":6,"data":{"content":[{"type":"text","text":"report","meta":{"source":{"kind":"user"}}}],"source":{"kind":"subagent"}}}"#;
        let rows = vec![header(ID, 0), user("typed", "user"), nested.to_string()];
        let dir = tempdir().unwrap();
        let evidence = read_session(&write_session(dir.path(), "a", ID, &rows, false)).unwrap();
        assert_eq!(evidence.last_prompt.as_deref(), Some("typed"));
    }

    #[test]
    fn compaction_then_a_new_request_reports_the_new_context() {
        let mut rows = base_rows();
        rows.push(r#"{"type":"compaction/end","seq":20,"time":3,"data":{}}"#.to_string());
        rows.push(assistant("deepseek-flash", 30, 20, 2_000, 0));
        let dir = tempdir().unwrap();
        let evidence = read_session(&write_session(dir.path(), "a", ID, &rows, true)).unwrap();
        assert_eq!(evidence.context_tokens, Some(2_050));
        assert_eq!(evidence.context_window, Some(1_000_000));
    }

    #[test]
    fn a_window_sent_for_another_model_is_not_the_current_one() {
        let mut rows = base_rows();
        // Switch away and back without a new `request/context`: the newest
        // window still belongs to the model now running.
        rows.push(r#"{"type":"model/selection","seq":21,"data":{"provider":"deepseek-official","model":"deepseek-v4-pro"}}"#.to_string());
        rows.push(request_context("deepseek-v4-pro", 500_000));
        rows.push(r#"{"type":"model/selection","seq":22,"data":{"provider":"deepseek-official","model":"deepseek-flash"}}"#.to_string());
        let dir = tempdir().unwrap();
        let evidence = read_session(&write_session(dir.path(), "a", ID, &rows, false)).unwrap();
        assert_eq!(evidence.model_id.as_deref(), Some("deepseek-flash"));
        assert_eq!(evidence.context_window, None, "500k was v4-pro's window");
        assert_eq!(evidence.context_tokens, None);
    }

    #[test]
    fn a_log_without_a_header_is_not_a_session() {
        let dir = tempdir().unwrap();
        let rows = vec![assistant("deepseek-flash", 1, 1, 1, 1)];
        let session = write_session(dir.path(), "a", ID, &rows, false);
        assert_eq!(read_session(&session), None);
    }

    #[test]
    fn untitled_session_falls_back_to_the_typed_prompt() {
        let rows = vec![
            header(ID, 0),
            user("hello there", "user"),
            user("<system-reminder> x", "system"),
        ];
        let dir = tempdir().unwrap();
        let evidence = read_session(&write_session(dir.path(), "a", ID, &rows, true)).unwrap();
        assert_eq!(evidence.title, None);
        assert_eq!(evidence.last_prompt.as_deref(), Some("hello there"));
        assert_eq!(evidence.context_tokens, None);
    }

    #[test]
    fn segment_encoding_matches_dsh() {
        assert_eq!(encode_segment(ID).as_deref(), Some(ID));
        assert_eq!(
            encode_segment("session-00757448-8a31").as_deref(),
            Some("session-00757448-8a31")
        );
        assert_eq!(encode_segment("a/b~c").as_deref(), Some("a~002Fb~007Ec"));
        assert_eq!(encode_segment("..").as_deref(), Some("~002E~002E"));
        assert_eq!(encode_segment("é").as_deref(), Some("~00E9"));
        // Outside the BMP: one escape per UTF-16 code unit, as in JS.
        assert_eq!(encode_segment("🐋").as_deref(), Some("~D83D~DC0B"));
        assert_eq!(encode_segment(""), None);
    }

    #[test]
    fn prefixed_ids_and_escaped_directories_resolve() {
        let dir = tempdir().unwrap();
        let paths = DshPaths::at(dir.path().to_path_buf(), dir.path().join("tui"));
        let id = "session-00757448-8a31-4447-870b-4b66300bec67";
        let session = write_session(dir.path(), "--x--", id, &[header(id, 0)], true);
        assert_eq!(session_dir(&paths, id), Some(session));
        let odd = "a/b";
        let session = write_session(dir.path(), "_no-cwd", "a~002Fb", &[header(odd, 0)], true);
        assert_eq!(session_dir(&paths, odd), Some(session));
    }

    #[test]
    fn a_log_whose_header_names_another_session_is_not_that_session() {
        let dir = tempdir().unwrap();
        let paths = DshPaths::at(dir.path().to_path_buf(), dir.path().join("tui"));
        let other = "11111111-2222-3333-4444-555555555555";
        // A log copied into the directory of `ID`.
        write_session(dir.path(), "--x--", ID, &[header(other, 0)], true);
        assert_eq!(
            resolve_session(&paths, Some(ID), &PaneProcess::default()),
            SessionLookup::Unreadable
        );
    }

    #[test]
    fn session_dir_finds_the_one_project_holding_the_id() {
        let dir = tempdir().unwrap();
        let paths = DshPaths::at(dir.path().to_path_buf(), dir.path().join("tui"));
        let session = write_session(dir.path(), "--work-app--", ID, &base_rows(), true);
        assert_eq!(session_dir(&paths, ID), Some(session));
        assert_eq!(
            session_dir(&paths, "../etc"),
            None,
            "escaped, never traversed"
        );
        // The same id in two projects is corrupt, not a choice.
        write_session(dir.path(), "--other--", ID, &base_rows(), true);
        assert_eq!(session_dir(&paths, ID), None);
    }

    fn fake_proc(root: &Path, pid: u32, comm: &str, environ: &[&str], fds: &[&Path]) {
        let dir = root.join(pid.to_string());
        fs::create_dir_all(dir.join("fd")).unwrap();
        fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
        let mut env = Vec::new();
        for item in environ {
            env.extend_from_slice(item.as_bytes());
            env.push(0);
        }
        fs::write(dir.join("environ"), env).unwrap();
        for (index, target) in fds.iter().enumerate() {
            std::os::unix::fs::symlink(target, dir.join("fd").join(index.to_string())).unwrap();
        }
    }

    #[test]
    fn inject_servers_name_the_attached_session_of_the_pane() {
        let dir = tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        let paths = DshPaths::at(dir.path().join("dsh"), dir.path().join("tui"));
        fake_proc(&proc_root, 10, "dsh-tui", &["HERDR_PANE_ID=w1:p1"], &[]);
        fake_proc(&proc_root, 11, "dsh-tui", &["HERDR_PANE_ID=w1:p2"], &[]);
        fake_proc(&proc_root, 12, "node", &["HERDR_PANE_ID=w1:p1"], &[]);
        fs::create_dir_all(paths.tui_home.join("inject")).unwrap();
        fs::write(
            paths.tui_home.join("inject/servers.json"),
            format!(
                r#"[{{"pid":11,"sessionId":"{}","cwd":"/x"}},{{"pid":10,"sessionId":"{ID}","cwd":"/y"}}]"#,
                "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
            ),
        )
        .unwrap();
        let process = pane_process_at(&proc_root, &paths, "w1:p1");
        assert_eq!(process.session_id.as_deref(), Some(ID));
        assert!(!process.launch_env_overrides);
        // A pane with no dsh process resolves nothing.
        assert_eq!(
            pane_process_at(&proc_root, &paths, "w1:p9"),
            PaneProcess::default()
        );
    }

    #[test]
    fn open_root_lock_is_the_fallback_and_subagent_locks_are_ignored() {
        let dir = tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        let home = dir.path().join("dsh");
        let paths = DshPaths::at(home.clone(), dir.path().join("tui"));
        let root = write_session(&home, "--work--", ID, &base_rows(), true);
        let child_id = "11111111-2222-3333-4444-555555555555";
        let child = write_session(&home, "--work--", child_id, &[header(child_id, 1)], true);
        fake_proc(
            &proc_root,
            20,
            "dsh-tui",
            &["HERDR_PANE_ID=w1:p1", "DEEPSEEK_API_KEY=sk-env"],
            &[&root.join("session.lock"), &child.join("session.lock")],
        );
        let process = pane_process_at(&proc_root, &paths, "w1:p1");
        assert_eq!(process.session_id.as_deref(), Some(ID));
        assert_eq!(process.session_dir.as_deref(), Some(root.as_path()));
        assert!(process.launch_env_overrides);
    }

    #[test]
    fn two_attached_sessions_in_one_pane_are_ambiguous() {
        let dir = tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        let paths = DshPaths::at(dir.path().join("dsh"), dir.path().join("tui"));
        fake_proc(&proc_root, 40, "dsh-tui", &["HERDR_PANE_ID=w1:p1"], &[]);
        fake_proc(&proc_root, 41, "dsh-tui", &["HERDR_PANE_ID=w1:p1"], &[]);
        fs::create_dir_all(paths.tui_home.join("inject")).unwrap();
        fs::write(
            paths.tui_home.join("inject/servers.json"),
            format!(
                r#"[{{"pid":40,"sessionId":"{ID}"}},{{"pid":41,"sessionId":"11111111-2222-3333-4444-555555555555"}}]"#
            ),
        )
        .unwrap();
        let process = pane_process_at(&proc_root, &paths, "w1:p1");
        assert_eq!(process.session_id, None);
        // Both processes naming the same session is still one answer.
        fs::write(
            paths.tui_home.join("inject/servers.json"),
            format!(r#"[{{"pid":40,"sessionId":"{ID}"}},{{"pid":41,"sessionId":"{ID}"}}]"#),
        )
        .unwrap();
        let process = pane_process_at(&proc_root, &paths, "w1:p1");
        assert_eq!(process.session_id.as_deref(), Some(ID));
    }

    #[test]
    fn a_lock_outside_the_store_or_in_a_misnamed_directory_is_ignored() {
        let dir = tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        let home = dir.path().join("dsh");
        let paths = DshPaths::at(home.clone(), dir.path().join("tui"));
        // Same log, but under another store and under the wrong directory name.
        let elsewhere = write_session(&dir.path().join("other"), "--a--", ID, &base_rows(), true);
        let renamed = write_session(&home, "--a--", "copy", &base_rows(), true);
        fake_proc(
            &proc_root,
            50,
            "dsh-tui",
            &["HERDR_PANE_ID=w1:p1"],
            &[
                &elsewhere.join("session.lock"),
                &renamed.join("session.lock"),
            ],
        );
        assert_eq!(
            pane_process_at(&proc_root, &paths, "w1:p1").session_id,
            None
        );
    }

    #[test]
    fn two_root_locks_in_one_pane_are_ambiguous() {
        let dir = tempdir().unwrap();
        let proc_root = dir.path().join("proc");
        let home = dir.path().join("dsh");
        let paths = DshPaths::at(home.clone(), dir.path().join("tui"));
        let first = write_session(&home, "--a--", ID, &base_rows(), true);
        let other_id = "11111111-2222-3333-4444-555555555555";
        let second = write_session(&home, "--a--", other_id, &[header(other_id, 0)], true);
        fake_proc(
            &proc_root,
            30,
            "dsh-tui",
            &["HERDR_PANE_ID=w1:p1"],
            &[&first.join("session.lock"), &second.join("session.lock")],
        );
        let process = pane_process_at(&proc_root, &paths, "w1:p1");
        assert_eq!(process.session_id, None);
        assert_eq!(process.session_dir, None);
    }

    #[test]
    fn stored_ref_outranks_home_env_and_block_scalars_are_unreadable() {
        let yaml = "version: 1\nrefs:\n  OTHER: x\n  DEEPSEEK_API_KEY: 'sk-stored'\nrecords:\n  DEEPSEEK_API_KEY: nope\n";
        assert_eq!(
            parse_stored_ref(yaml, API_KEY_NAME),
            Layer::Value("sk-stored")
        );
        assert_eq!(
            parse_stored_ref("refs:\n  DEEPSEEK_API_KEY: |\n    sk\n", API_KEY_NAME),
            Layer::Unreadable
        );
        assert_eq!(
            parse_stored_ref("version: 1\nrecords:\n  a: b\n", API_KEY_NAME),
            Layer::Absent
        );

        let dir = tempdir().unwrap();
        let paths = DshPaths::at(dir.path().to_path_buf(), dir.path().join("tui"));
        assert_eq!(api_key(&paths), None);
        fs::write(
            dir.path().join(".env"),
            "# c\nexport DEEPSEEK_API_KEY=\"sk-home\"\n",
        )
        .unwrap();
        assert_eq!(api_key(&paths).as_deref(), Some("sk-home"));
        fs::write(dir.path().join(".credentials.yaml"), yaml).unwrap();
        assert_eq!(api_key(&paths).as_deref(), Some("sk-stored"));
        fs::write(
            dir.path().join(".credentials.yaml"),
            "refs:\n  DEEPSEEK_API_KEY: >\n  x\n",
        )
        .unwrap();
        assert_eq!(
            api_key(&paths),
            None,
            "an unreadable stored key never falls back"
        );
    }

    #[test]
    fn hidden_layers_block_attribution_to_the_stored_key() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("dsh");
        fs::create_dir_all(&home).unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let paths = DshPaths::at(home.clone(), dir.path().join("tui"));
        let cwd = project.to_str();
        assert!(!official_key_in_use(&paths, cwd, false), "no key at all");

        fs::write(home.join(".env"), "DEEPSEEK_API_KEY=sk-home\n").unwrap();
        assert!(official_key_in_use(&paths, cwd, false));
        assert!(
            !official_key_in_use(&paths, cwd, true),
            "launch env outranks home .env"
        );
        fs::write(project.join(".env"), "DEEPSEEK_API_KEY=sk-project\n").unwrap();
        assert!(
            !official_key_in_use(&paths, cwd, false),
            "project .env outranks home .env"
        );

        // A stored key outranks every hidden key layer…
        fs::write(
            home.join(".credentials.yaml"),
            "refs:\n  DEEPSEEK_API_KEY: sk-stored\n",
        )
        .unwrap();
        assert!(official_key_in_use(&paths, cwd, false));
        // …but not a moved endpoint.
        fs::write(project.join(".env"), "DEEPSEEK_BASE_URL=https://proxy\n").unwrap();
        assert!(!official_key_in_use(&paths, cwd, false));
        fs::remove_file(project.join(".env")).unwrap();
        fs::write(home.join(".env"), "DEEPSEEK_BASE_URL=https://proxy\n").unwrap();
        assert!(!official_key_in_use(&paths, cwd, false));
        fs::write(home.join(".env"), "").unwrap();
        fs::create_dir_all(home.join("profiles/dsh-tui")).unwrap();
        fs::write(
            home.join("profiles/dsh-tui/cordis.yml"),
            "    baseURL: https://proxy\n",
        )
        .unwrap();
        assert!(!official_key_in_use(&paths, cwd, false));
    }
}
