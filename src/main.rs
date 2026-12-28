#![windows_subsystem = "windows"]
//! Freecode Done -> Phone Notifier (Rust port of watcher.py v2)
//!
//! How "done" is detected:
//!   Freecode records every turn in its own SQLite database
//!   (~/.freecode/native/data/opencode/opencode.db). When a turn truly
//!   finishes, it writes a row in session_message with type='idle'
//!   (and an outcome like "succeeded"). That is watched directly,
//!   per-session (every chat), with a short confirm window + cooldown.
//!
//! Phone delivery uses PowerShell/.NET (Windows TLS), which avoids the
//! expired-certificate problem Python's bundled cert store had, and a
//! Windows toast is shown as a desk fallback.
//!
//! Usage:
//!   freecode-notify-done              # foreground watch
//!   freecode-notify-done --test       # test ping and exit
//!   freecode-notify-done --dry-run    # watch, log would-be pings only
//!   freecode-notify-done --show-topic # print subscribe URL
//!   freecode-notify-done --background # relaunch detached/hidden, exit

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Serialize log appends across threads so concurrent writers don't
/// fuse lines (observed: "Watcher started (tray).[2026-…").
static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Last-resort panic journal: watch-thread panics are otherwise silent.
/// Writes the panic message + location to watcher.log (best-effort, no
/// lock recursion risk worth guarding — uses a fresh fd directly).
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("PANIC: {info}");
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path()) {
            let _ = writeln!(f, "[{}] {msg}", now_stamp());
        }
    }));
}

#[cfg(windows)]
use std::os::windows::io::FromRawHandle;

// ---------------------------------------------------- single-instance lock
// A named Windows mutex. Only ONE watcher may hold it: a second copy
// (foreground, --background child, or double-clicked launcher) sees
// ERROR_ALREADY_EXISTS and exits without ever watching or pinging.
// The OS releases it automatically if the holder dies, so no stale lock.
#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;
    extern "system" {
        pub fn CreateMutexW(lpMutexAttributes: *mut c_void, bInitialOwner: i32, lpName: *const u16) -> *mut c_void;
        pub fn GetLastError() -> u32;
        pub fn CloseHandle(hObject: *mut c_void) -> i32;
        // Update-check UI: message box + open the release page in the browser.
        pub fn MessageBoxW(hwnd: *mut c_void, lpText: *const u16, lpCaption: *const u16, uType: u32) -> i32;
        pub fn ShellExecuteW(hwnd: *mut c_void, lpOperation: *const u16, lpFile: *const u16,
                             lpParameters: *const u16, lpDirectory: *const u16, nShowCmd: i32) -> *mut c_void;
    }
    pub const ERROR_ALREADY_EXISTS: u32 = 183;
}

struct InstanceLock {
    #[cfg(windows)]
    #[allow(dead_code)]
    handle: std::fs::File, // keeps the mutex handle alive (raw HANDLE wrapped)
}

#[cfg(windows)]
fn acquire_instance_lock() -> Result<InstanceLock, String> {
    // Fixed name per user session so copies collide regardless of cwd/exe path.
    let name = "Local\\FreecodeNotifyDoneWatcher";
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let h = unsafe { win32::CreateMutexW(std::ptr::null_mut(), 1, wide.as_ptr()) };
    if h.is_null() {
        return Err(format!("CreateMutex failed (GLE={})", unsafe { win32::GetLastError() }));
    }
    if unsafe { win32::GetLastError() } == win32::ERROR_ALREADY_EXISTS {
        unsafe { win32::CloseHandle(h) };
        return Err("already-running".into());
    }
    // Wrap so Drop closes it (File owns the HANDLE). SAFETY: h is a valid
    // mutex handle we just created; File will CloseHandle it on drop.
    let file = unsafe { std::fs::File::from_raw_handle(h as std::os::windows::io::RawHandle) };
    Ok(InstanceLock { handle: file })
}

#[cfg(not(windows))]
fn acquire_instance_lock() -> Result<InstanceLock, String> {
    Ok(InstanceLock {})
}

use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

// ---------------------------------------------------------------- config
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Config {
    topic: String,
    #[serde(default = "default_server")]
    server: String,
    #[serde(default = "default_db")]
    db_path: String,
    #[serde(default = "default_poll")]
    poll_seconds: f64,
    #[serde(default = "default_cooldown")]
    cooldown_seconds: f64,
    #[serde(default = "default_confirm")]
    confirm_seconds: f64,
    #[serde(default = "default_true")]
    require_busy_seen: bool,
    #[serde(default = "default_title")]
    title: String,
    #[serde(default = "default_message")]
    message: String,
    #[serde(default)]
    notify_on_start: bool,
    /// Name the chat + final-answer summary + importance in every ping.
    /// Default ON (existing configs without the key get it too).
    #[serde(default = "default_true")]
    include_summary: bool,
    /// Max chars of the final answer quoted in the phone ping.
    #[serde(default = "default_summary_chars")]
    summary_max_chars: usize,
    // Legacy keys kept for config compatibility (read, ignored in logic):
    #[serde(default)]
    min_user_age_seconds: f64,
    #[serde(default)]
    cpu_sanity_check: bool,
}

/// How urgently the user should come back, from the finished turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Urgency {
    /// Error / waiting-on-you / crashed: ntfy `urgent` (max, may bypass DND).
    NeedsYou,
    /// Normal finished answer: ntfy `high` (was the only level before).
    Done,
    /// Clean finish, nothing asked: ntfy `low` (silent, no buzz).
    Low,
}

impl Urgency {
    fn ntfy_priority(&self) -> &'static str {
        match self {
            Urgency::NeedsYou => "urgent",
            Urgency::Done => "high",
            Urgency::Low => "low",
        }
    }
    fn label(&self) -> &'static str {
        match self {
            Urgency::NeedsYou => "NEEDS YOU",
            Urgency::Done => "DONE",
            Urgency::Low => "LOW · no rush",
        }
    }
    fn tags(&self) -> &'static str {
        match self {
            Urgency::NeedsYou => "rotating_light,computer",
            Urgency::Done => "white_check_mark,computer",
            Urgency::Low => "bell,computer",
        }
    }
}

fn default_server() -> String { "https://ntfy.sh".into() }
fn default_db() -> String {
    default_db_path().to_string_lossy().replace('\\', "/")
}
fn default_poll() -> f64 { 2.0 }
fn default_cooldown() -> f64 { 20.0 }
fn default_confirm() -> f64 { 3.0 }
fn default_true() -> bool { true }
fn default_summary_chars() -> usize { 200 }
fn default_title() -> String { "Freecode is done ✅".into() }
fn default_message() -> String {
    "Freecode finished working and is waiting for you.".into()
}

fn exe_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Directory holding config.json / watcher.log / watcher.pid.
/// The release binary lives in target/release/, so prefer the exe's
/// parent's parent when that looks like a project dir, else an explicit
/// FRECODE_NOTIFY_DIR override, else the exe dir. In practice the
/// launcher .cmd files cd into the project folder and we run from there,
/// so current_dir is the reliable anchor. Order: env override >
/// current_dir (if it has config.json) > exe dir.
fn base_dir() -> PathBuf {
    if let Ok(d) = env::var("FRECODE_NOTIFY_DIR") {
        let p = PathBuf::from(d);
        if p.is_dir() { return p; }
    }
    if let Ok(cwd) = env::current_dir() {
        if cwd.join("config.json").exists() { return cwd; }
    }
    exe_dir()
}

fn default_db_path() -> PathBuf {
    let home = env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".freecode/native/data/opencode/opencode.db")
}

fn random_topic() -> String {
    // 6 random bytes -> 12 hex chars, like the Python version.
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e3779b97f4a7c15);
    seed ^= (std::process::id() as u64) << 32;
    let mut hex = String::new();
    for _ in 0..6 {
        // xorshift64*
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        let b = (seed.wrapping_mul(0x2545F4914F6CDD1D) >> 56) as u8;
        hex.push_str(&format!("{b:02x}"));
    }
    format!("fc-done-{hex}")
}

fn load_config() -> Config {
    let path = base_dir().join("config.json");
    let mut cfg: Config = if path.exists() {
        match fs::read_to_string(&path) {
            Ok(txt) => serde_json::from_str(&txt).unwrap_or_else(|e| {
                log(&format!("config.json parse failed ({e}); using defaults"));
                Config::default_for(topic_if_any(&txt))
            }),
            Err(_) => Config::default_for(None),
        }
    } else {
        Config::default_for(None)
    };
    if cfg.topic.trim().is_empty() {
        cfg.topic = random_topic();
    }
    // Persist back (preserves existing topic; fills any missing defaults).
    if let Ok(txt) = serde_json::to_string_pretty(&cfg) {
        let _ = fs::write(&path, txt);
    }
    cfg
}

fn topic_if_any(txt: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(txt).ok()
        .and_then(|v| v.get("topic")?.as_str().map(|s| s.to_string()))
        .filter(|s| !s.trim().is_empty())
}

impl Config {
    fn default_for(topic: Option<String>) -> Self {
        Config {
            topic: topic.unwrap_or_default(),
            server: default_server(),
            db_path: default_db(),
            poll_seconds: default_poll(),
            cooldown_seconds: default_cooldown(),
            confirm_seconds: default_confirm(),
            require_busy_seen: true,
            title: default_title(),
            message: default_message(),
            notify_on_start: false,
            include_summary: true,
            summary_max_chars: default_summary_chars(),
            min_user_age_seconds: 5.0,
            cpu_sanity_check: false,
        }
    }
}

// ---------------------------------------------------------------- logging
fn log_path() -> PathBuf { base_dir().join("watcher.log") }
fn pid_path() -> PathBuf { base_dir().join("watcher.pid") }

/// Local UTC offset in seconds (handles DST). On Windows compare
/// GetLocalTime vs GetSystemTime; elsewhere assume UTC. Computed per
/// call so a DST change mid-run is picked up. Previously stamps were
/// UTC while the file mtime was local, so a fresh log looked 8h stale
/// and the watcher appeared "not running".
fn local_offset_secs() -> i64 {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct SYSTEMTIME { year: u16, month: u16, day_of_week: u16, day: u16, hour: u16, minute: u16, second: u16, milliseconds: u16 }
        extern "system" {
            fn GetLocalTime(lp: *mut SYSTEMTIME);
            fn GetSystemTime(lp: *mut SYSTEMTIME);
        }
        let mut local = SYSTEMTIME::default();
        let mut utc = SYSTEMTIME::default();
        unsafe { GetLocalTime(&mut local); GetSystemTime(&mut utc); }
        let to_secs = |t: &SYSTEMTIME| -> i64 {
            days_from_civil(t.year as i64, t.month as u32, t.day as u32) * 86400
                + t.hour as i64 * 3600 + t.minute as i64 * 60 + t.second as i64
        };
        let off = to_secs(&local) - to_secs(&utc);
        if (-12 * 3600..=14 * 3600).contains(&off) { return off; }
    }
    0
}

/// Howard Hinnant days-from-civil (inverse of civil_from_days), for
/// epoch day 1970-01-01 == 0.
fn days_from_civil(y_in: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y_in - 1 } else { y_in };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u32;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

fn now_stamp() -> String {
    // Local time via SystemTime -> civil date conversion (no chrono dep).
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    civil(secs + local_offset_secs())
}

fn civil(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        tod / 3600, (tod % 3600) / 60, tod % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil-from-days algorithm.
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn ms_to_stamp(ms: i64) -> String {
    if ms <= 0 { return "None".into(); }
    // DB times are epoch; render in LOCAL time like now_stamp so both
    // clocks in a log line agree (was UTC — 8h apart-looking).
    civil(ms / 1000 + local_offset_secs())
}

fn short(s: &str) -> String {
    let mut out: String = s.chars().take(20).collect();
    if s.chars().count() > 20 { out.push_str("..."); }
    out
}

/// Print to stdout without ever panicking. A GUI-subsystem process
/// launched from PowerShell/a shortcut may have a closed or missing
/// stdout pipe; plain println!/eprintln! panic on a failed write
/// ("failed printing to stdout: os error 232" — observed in the log).
fn out_line(s: &str) {
    let mut so = std::io::stdout().lock();
    let _ = writeln!(so, "{s}");
    let _ = so.flush();
}

fn err_line(s: &str) {
    let mut se = std::io::stderr().lock();
    let _ = writeln!(se, "{s}");
    let _ = se.flush();
}

fn log(msg: &str) {
    let line = format!("[{}] {}", now_stamp(), msg);
    // File-first: a GUI-subsystem process may have no stdout handle, and
    // println! would panic on a broken pipe. Log to file, mirror best-effort.
    // Locked so lines from two threads never fuse mid-write.
    let _guard = match LOG_LOCK.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path()) {
        let _ = writeln!(f, "{line}");
    }
    out_line(&line);
}

// ---------------------------------------------------------------- DB layer
fn db_connect(path: &str) -> Result<Connection, String> {
    if !Path::new(path).exists() {
        return Err(format!("Freecode DB not found at {path}"));
    }
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())
}

#[derive(Debug, Clone)]
struct IdleRow {
    session_id: String,
    time_created: i64,
    outcome: Option<String>,
}

fn outcome_of(data: Option<String>) -> Option<String> {
    let txt = data?;
    serde_json::from_str::<serde_json::Value>(&txt)
        .ok()
        .and_then(|v| v.get("outcome")?.as_str().map(|s| s.to_string()))
}

fn latest_idle(con: &Connection) -> Result<Option<IdleRow>, String> {
    let mut stmt = con
        .prepare(
            "SELECT session_id, time_created, data FROM session_message \
             WHERE type='idle' ORDER BY time_created DESC LIMIT 1",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query([])
        .map_err(|e| e.to_string())?;
    match rows.next().map_err(|e| e.to_string())? {
        Some(r) => Ok(Some(IdleRow {
            session_id: r.get::<_, String>(0).map_err(|e| e.to_string())?,
            time_created: r.get::<_, i64>(1).map_err(|e| e.to_string())?,
            outcome: outcome_of(r.get::<_, Option<String>>(2).ok().flatten()),
        })),
        None => Ok(None),
    }
}

fn new_idles_since(con: &Connection, since_ms: i64) -> Result<Vec<IdleRow>, String> {
    let mut stmt = con
        .prepare(
            "SELECT session_id, time_created, data FROM session_message \
             WHERE type='idle' AND time_created > ? ORDER BY time_created ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![since_ms], |r| {
            Ok(IdleRow {
                session_id: r.get::<_, String>(0)?,
                time_created: r.get::<_, i64>(1)?,
                outcome: outcome_of(r.get::<_, Option<String>>(2).ok().flatten()),
            })
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

fn session_title_map(con: &Connection) -> HashMap<String, String> {
    let mut m = HashMap::new();
    if let Ok(mut stmt) = con.prepare("SELECT id, title FROM session_v2") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        }) {
            for row in rows.flatten() {
                let (sid, title) = row;
                let t = title.unwrap_or_default().trim().to_string();
                m.insert(
                    sid.clone(),
                    if t.is_empty() {
                        format!("{}...", sid.chars().take(16).collect::<String>())
                    } else {
                        t.chars().take(40).collect()
                    },
                );
            }
        }
    }
    m
}

/// Sessions whose newest user msg is within `fresh_ms` of now AND
/// newer than their newest idle. One grouped query for user times,
/// then one idle-max query per candidate session (few), instead of
/// per-session idle scans for EVERY session ever (the 400MB DB made
/// the old version crawl as history grew).
fn fresh_active_sessions(con: &Connection, fresh_ms: i64) -> HashMap<String, i64> {
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let mut out = HashMap::new();
    let mut stmt = match con.prepare(
        "SELECT session_id, MAX(time_created) FROM session_message \
         WHERE type='user' AND time_created > ? GROUP BY session_id",
    ) {
        Ok(s) => s,
        Err(_) => return out,
    };
    let rows = stmt.query_map(params![now_ms - fresh_ms], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
    });
    let users: Vec<(String, i64)> = match rows {
        Ok(rs) => rs.flatten().filter_map(|(s, t)| t.map(|t| (s, t))).collect(),
        Err(_) => Vec::new(),
    };
    for (sid, u_ms) in users {
        let i_ms: Option<i64> = con
            .query_row(
                "SELECT MAX(time_created) FROM session_message \
                 WHERE type='idle' AND session_id=?",
                params![sid],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten();
        if i_ms.is_none() || u_ms > i_ms.unwrap() {
            out.insert(sid, u_ms);
        }
    }
    out
}

fn latest_user_time(con: &Connection, session_id: &str) -> Option<i64> {
    con.query_row(
        "SELECT MAX(time_created) FROM session_message \
         WHERE type='user' AND session_id=?",
        params![session_id],
        |r| r.get::<_, Option<i64>>(0),
    )
    .ok()
    .flatten()
}

/// Last assistant `text` part of the turn that ended at `idle_ms`
/// (text after the turn's last user msg, at or before the idle).
/// That final text part is the answer's ending (“…committed locally”,
/// “Let me know which…”, or an error report) — the summary source.
/// Verified against the live DB: tool/reasoning parts carry no text.
fn last_answer_text(con: &Connection, session_id: &str, idle_ms: i64) -> Option<String> {
    let since = latest_user_time(con, session_id).unwrap_or(0);
    // Last few text parts joined: the closing summary is often spread
    // over the final part(s), and a lone trailing fragment ("Let me
    // know…") would lose the result it refers to.
    let mut stmt = con.prepare(
        "SELECT data FROM session_part \
         WHERE session_id=? AND type='text' AND time_created>? AND time_created<=? \
         ORDER BY time_created DESC LIMIT 4",
    ).ok()?;
    let rows = stmt.query_map(params![session_id, since, idle_ms + 2000], |r| r.get::<_, String>(0)).ok()?;
    let mut parts: Vec<String> = Vec::new();
    for row in rows.flatten() {
        if let Some(txt) = serde_json::from_str::<serde_json::Value>(&row)
            .ok()
            .and_then(|v| v.get("text")?.as_str().map(|s| s.to_string()))
        {
            let t = txt.trim().to_string();
            if !t.is_empty() { parts.push(t); }
        }
    }
    parts.reverse();
    let joined = parts.join("\n\n");
    if joined.is_empty() { None } else { Some(joined) }
}

/// Strip markdown/code so sentences read cleanly on a phone lock
/// screen: drop fenced blocks, unwrap links/code, kill heading,
/// list, quote and emphasis markers, collapse whitespace.
fn flatten_clean(s: &str) -> String {
    let mut no_fence = String::with_capacity(s.len());
    let mut in_fence = false;
    for line in s.lines() {
        if line.trim_start().starts_with("```") { in_fence = !in_fence; continue; }
        if !in_fence { no_fence.push_str(line); no_fence.push(' '); }
    }
    let mut out = no_fence;
    // [text](url) -> text
    while let Some(start) = out.find("](") {
        if let Some(bracket) = out[..start].rfind('[') {
            let text = out[bracket + 1..start].to_string();
            if let Some(end_rel) = out[start..].find(')') {
                let end = start + end_rel + 1;
                out.replace_range(bracket..end, &text);
                continue;
            }
        }
        break;
    }
    // Drop markdown punctuation but PRESERVE underscores inside words
    // (identifiers like my_func must not fuse) and '#' inside words.
    let chars: Vec<char> = out.chars().collect();
    let mut cleaned = String::with_capacity(out.len());
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '`' | '*' | '>' | '|' => {}
            '_' if i > 0 && chars[i - 1].is_alphanumeric()
                && i + 1 < chars.len() && chars[i + 1].is_alphanumeric() => cleaned.push(c),
            '_' => {}
            '#' if i > 0 && chars[i - 1].is_alphanumeric() => cleaned.push(c),
            '#' => {}
            _ => cleaned.push(c),
        }
    }
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Split flattened text into sentences (on ./!/? followed by space
/// or end). Deliberately simple — good enough for the closing
/// summary sentences of a coding answer.
fn split_sentences(flat: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = flat.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        cur.push(c);
        if matches!(c, '.' | '!' | '?') {
            let next_is_space_or_end = i + 1 >= chars.len() || chars[i + 1].is_whitespace();
            // Avoid splitting decimals ("3.5"), abbreviations
            // ("e.g. ", "i.e. ", "etc. ") and ellipses runs.
            let prev_is_digit = i > 0 && chars[i - 1].is_ascii_digit();
            let next_is_digit = i + 1 < chars.len() && chars[i + 1].is_ascii_digit();
            let word_so_far: String = cur.rsplit(|ch: char| ch == ' ' || ch == '\t')
                .next().unwrap_or("").to_string();
            let is_abbrev = matches!(word_so_far.to_lowercase().as_str(),
                "e.g." | "i.e." | "etc." | "vs." | "mr." | "mrs." | "dr." | "st.");
            // Next char uppercase (or digit/quote) => real boundary;
            // lowercase continuation => abbreviation/decimal.
            let next = chars.get(i + 1).copied();
            let next_starts_sentence = match next {
                None => true,
                Some(nc) => nc.is_whitespace() && chars.get(i + 2)
                    .map(|n2| n2.is_ascii_uppercase() || n2.is_ascii_digit() || *n2 == '"' || *n2 == '\'')
                    .unwrap_or(true),
            };
            if next_is_space_or_end && !is_abbrev
                && !(prev_is_digit && next_is_digit)
                && (c != '.' || next_starts_sentence)
            {
                let s = cur.trim().to_string();
                if !s.is_empty() { out.push(s); }
                cur = String::new();
            }
        }
    }
    let tail = cur.trim().to_string();
    if !tail.is_empty() { out.push(tail); }
    out
}

/// Truncate at a word boundary with an ellipsis (last-resort cap).
fn cap_words(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars { return s.to_string(); }
    let mut out = String::new();
    let mut n = 0usize;
    for w in s.split(' ') {
        let wl = w.chars().count();
        if n + wl + 1 > max_chars { break; }
        if n > 0 { out.push(' '); n += 1; }
        out.push_str(w);
        n += wl;
    }
    if out.is_empty() { out = s.chars().take(max_chars).collect(); }
    format!("{out}…")
}

const ASK_PHRASES: &[&str] = &[
    "let me know", "your call", "please confirm", "awaiting your",
    "waiting for your", "which option", "should i ", "do you want",
    "shall i ", "would you like", "i need your", "need your input",
    "your approval", "your decision", "i'm stuck", "i am stuck",
    "cannot proceed", "can't proceed", "blocked by", "stopped here",
    "stopping here",
];

/// Extractive 1–2 sentence summary for the phone ping — NOT a quote
/// of the whole ending. If the answer asks the user for something,
/// returns "Needs you: <that sentence>". Otherwise returns the
/// headline result sentence(s): preferring sentences that report an
/// outcome (built / fixed / verified / committed / tests pass…),
/// weighted toward the end of the answer where summaries live.
/// Falls back to the final sentence(s), capped at `max_chars`.
fn summarize_answer(final_text: &str, urgency: Urgency, max_chars: usize) -> String {
    let flat = flatten_clean(final_text);
    if flat.is_empty() { return String::new(); }
    let sentences = split_sentences(&flat);
    if sentences.is_empty() { return cap_words(&flat, max_chars); }

    // 1) Action needed: the asking sentence (or closing question).
    if urgency == Urgency::NeedsYou {
        let asking = sentences.iter().rev().find(|s| {
            let l = s.to_lowercase();
            s.trim_end().ends_with('?') || ASK_PHRASES.iter().any(|p| l.contains(p))
        });
        if let Some(s) = asking {
            return cap_words(&format!("Needs you: {s}"), max_chars.max(40));
        }
        // Errored/blocked with no asking sentence: quote the closer.
        if let Some(last) = sentences.last() {
            return cap_words(last, max_chars.max(40));
        }
    }

    // 2) Headline result: score sentences, prefer outcome language
    //    and later position; skip pure questions. Work-in-progress
    //    narration ("I'll…", "Next…", "Let me…") is penalized — the
    //    result sentence is what was DONE, not what comes next.
    const RESULT: &[&str] = &[
        "committed", "verified", "tests pass", "all tests", "build pass",
        "build succeeded", "built", "fixed", "done", "complete",
        "created", "added", "updated", "implemented", "passed",
        "green", "successfully", "no further", "ready",
    ];
    const NARRATION: &[&str] = &[
        "i'll ", "i will ", "let me ", "next,", "next step", "now i",
        "i'm picking", "i am picking", "i'm going to", "i am going to",
        "starting with", "first i",
    ];
    let n = sentences.len();
    // Only the closing stretch carries the result; earlier sentences
    // are mid-work narration. Restrict the pick to the last 6.
    let window_start = n.saturating_sub(6);
    let mut scored: Vec<(i32, usize, &String)> = Vec::new();
    for (i, s) in sentences.iter().enumerate() {
        if i < window_start { continue; }
        let l = s.to_lowercase();
        let len = s.chars().count();
        if len < 25 { continue; }
        if s.trim_end().ends_with('?') { continue; }
        let mut hits = 0i32;
        for kw in RESULT { if l.contains(kw) { hits += 1; } }
        let narrates = NARRATION.iter().any(|p| l.starts_with(p));
        // Outcome-reporting sentences dominate; narration loses even
        // if it happens to sit later in the answer.
        let mut score: i32 = hits * 10 - (n as i32) + (i as i32) * 2;
        if narrates { score -= 25; }
        if (60..=260).contains(&len) { score += 2; }
        scored.push((score, i, s));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut picked: Vec<&String> = Vec::new();
    let mut total = 0usize;
    for (_, _, s) in scored.iter().take(2) {
        let l = s.chars().count();
        if total + l + 1 > max_chars.max(40) && !picked.is_empty() { continue; }
        picked.push(s);
        total += l + 1;
    }
    picked.sort_by_key(|s| sentences.iter().position(|x| std::ptr::eq(x, *s)).unwrap_or(0));
    if !picked.is_empty() {
        return cap_words(&picked.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" "), max_chars.max(40));
    }

    // 3) Fallback: last sentence(s) within budget.
    let mut tail: Vec<&String> = Vec::new();
    let mut total = 0usize;
    for s in sentences.iter().rev() {
        let l = s.chars().count();
        if total + l + 1 > max_chars.max(40) && !tail.is_empty() { break; }
        tail.push(s);
        total += l + 1;
    }
    tail.reverse();
    cap_words(&tail.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" "), max_chars.max(40))
}

/// Classify a finished turn. Signals, strongest first:
///   NEEDS YOU — outcome error/failed, or the final answer asks the
///     user something / ends stopped/blocked (a genuine “come back”).
///   LOW — outcome succeeded AND the final answer reads like a clean
///     completion with nothing asked (“…built, verified and committed”).
///   DONE — everything else (the normal buzz, as before).
/// Question detection is deliberately narrow (final sentence ends in
/// `?`, or an explicit “let me know / your call / awaiting your…”)
/// so mid-answer rhetorical questions don't false-trigger.
fn classify_urgency(outcome: Option<&str>, final_text: Option<&str>) -> Urgency {
    let outcome = outcome.unwrap_or("");
    if matches!(outcome, "error" | "failed") {
        return Urgency::NeedsYou;
    }
    let Some(text) = final_text else { return Urgency::Done };
    let t = text.trim();
    if t.is_empty() { return Urgency::Done; }
    // Classify ONLY on the final sentences — the whole tail matches
    // ask-phrases mid-answer ("let me know…" narration) and produced
    // false NEEDS YOU pings on plain finished turns.
    let flat = flatten_clean(t);
    let sentences = split_sentences(&flat);
    let tail: Vec<String> = sentences.iter().rev().take(2).cloned().collect();
    let tail_text = tail.iter().rev().cloned().collect::<Vec<_>>().join(" ");
    let lower = tail_text.to_lowercase();
    let ends_question = tail_text.trim_end().ends_with('?')
        || tail_text.trim_end().ends_with("?\"")
        || tail_text.trim_end().ends_with("?'");
    if ends_question || ASK_PHRASES.iter().any(|p| lower.contains(p)) {
        return Urgency::NeedsYou;
    }
    // LOW: succeeded + clean-completion wording anywhere in the tail.
    // (interrupted/aborted fall through to DONE — "user stopped it" is
    // not an error needing attention.)
    let lower_all = t.to_lowercase();
    const CLEAN: &[&str] = &[
        "committed", "all tests pass", "tests pass", "verified",
        "build passes", "build succeeded", "done —", "is complete",
        "successfully", "fixed and committed", "no further",
    ];
    if outcome == "succeeded" && CLEAN.iter().any(|p| lower_all.contains(p)) {
        return Urgency::Low;
    }
    Urgency::Done
}

// ---------------------------------------------------------------- notify
/// Run a child to completion with a hard timeout, killing it if it
/// overruns. Replaces bare `cmd.output()` (which blocks forever if
/// PowerShell hangs — stalling the watch thread and tray Stop/Exit
/// joins). Both stdout and stderr are captured (bounded, small outputs).
#[cfg(windows)]
fn run_cmd_bounded(cmd: &mut Command, timeout: Duration) -> Result<std::process::Output, String> {
    use std::io::Read as _;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    // Drain both pipes on helper threads so a full pipe can't deadlock a
    // still-running child.
    let mut out_pipe = child.stdout.take();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = out_pipe.as_mut() { let _ = p.read_to_end(&mut buf); }
        buf
    });
    let mut err_pipe = child.stderr.take();
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = err_pipe.as_mut() { let _ = p.read_to_end(&mut buf); }
        buf
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = out_handle.join().unwrap_or_default();
                let err = err_handle.join().unwrap_or_default();
                return Ok(std::process::Output { status, stdout: out, stderr: err });
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join(); // pipes close on kill
                    let _ = err_handle.join();
                    return Err(format!("timed out after {}s", timeout.as_secs()));
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(e.to_string());
            }
        }
    }
}

#[cfg(not(windows))]
fn run_cmd_bounded(cmd: &mut Command, timeout: Duration) -> Result<std::process::Output, String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    match cmd.output() {
        Ok(o) => Ok(o),
        Err(e) => Err(e.to_string()),
    }
}

/// Title for the ntfy HTTP header. Windows PowerShell rejects non-ASCII
/// header values (an em dash fails with "Specified value has invalid
/// Control characters"), so keep this strictly printable ASCII: common
/// punctuation is mapped to '-', everything else non-ASCII is dropped.
/// Collapse whitespace and cap length.
fn safe_title(t: &str) -> String {
    let mapped: String = t.chars()
        .map(|c| match c {
            '\u{2014}' | '\u{2013}' | '\u{00B7}' | '\u{2022}' => '-', // — – · •
            _ => c,
        })
        .filter(|c| c.is_ascii() && !c.is_control())
        .collect();
    let s = mapped.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.is_empty() { "Freecode".into() } else { s.chars().take(80).collect() }
}

/// Send the ntfy push through Windows PowerShell/.NET.
///
/// All dynamic text is passed in ENVIRONMENT VARIABLES and the script is a
/// fixed ASCII string. Never splice the message into the script: answer
/// text contains typographic apostrophes (I’ll) that PowerShell treats as
/// quote delimiters, which broke every ping with a parse error.
fn notify_phone(cfg: &Config, title: &str, message: &str, urgency: Urgency) -> bool {
    let url = format!("{}/{}", cfg.server.trim_end_matches('/'), cfg.topic);
    let ps = "$ErrorActionPreference='Stop'; \
              $h = @{ Title = $env:FREECODE_NTFY_TITLE; Priority = $env:FREECODE_NTFY_PRIORITY; Tags = $env:FREECODE_NTFY_TAGS }; \
              Invoke-RestMethod -Uri $env:FREECODE_NTFY_URL -Method Post -Body $env:FREECODE_NTFY_BODY \
                -ContentType 'text/plain; charset=utf-8' -Headers $h | Out-Null";
    let mut cmd = Command::new("powershell");
    cmd.env("FREECODE_NTFY_URL", &url)
        .env("FREECODE_NTFY_BODY", message)
        .env("FREECODE_NTFY_TITLE", safe_title(title))
        .env("FREECODE_NTFY_PRIORITY", urgency.ntfy_priority())
        .env("FREECODE_NTFY_TAGS", urgency.tags())
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", ps]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW: never flash a console
    // Bounded: a hung PowerShell must not stall the watch loop (or tray
    // Stop/Exit joins waiting on this thread).
    match run_cmd_bounded(&mut cmd, Duration::from_secs(25)) {
        Ok(out) if out.status.success() => {
            log(&format!("phone notification sent via ntfy (PowerShell) -> {url}"));
            true
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            log(&format!("phone notification FAILED: {} -> {url}", err.trim().chars().take(300).collect::<String>()));
            false
        }
        Err(e) => {
            log(&format!("phone notification FAILED ({e}) -> {url}"));
            false
        }
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn notify_desktop(title: &str, message: &str) {
    let xml = format!(
        "<toast><visual><binding template=\"ToastGeneric\">\\
         <text>{}</text><text>{}</text></binding></visual></toast>",
        xml_escape(title), xml_escape(message)
    );
    // Register an AppUserModelID first: CreateToastNotifier with an
    // unregistered ID silently drops the toast on most Windows setups.
    // Failures are logged (bounded run) instead of swallowed.
    // Toast XML must be a Windows.Data.Xml.Dom.XmlDocument (there is no
    // Windows.UI.Notifications.ToastXmlDocument type — using it made
    // every toast fail; System.Xml.XmlDocument also won't convert).
    // The XML is passed in an environment variable so answer text with
    // typographic quotes can't break the PowerShell script (same fix as
    // notify_phone).
    let ps = "$ErrorActionPreference='Stop'; \
              Add-Type -AssemblyName System.Runtime.WindowsRuntime | Out-Null; \
              $null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]; \
              $null = [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom, ContentType = WindowsRuntime]; \
              $doc = [Windows.Data.Xml.Dom.XmlDocument]::new(); \
              $doc.LoadXml($env:FREECODE_TOAST_XML); \
              try { [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('FreecodeNotifyDone.Watcher').Show( \
              [Windows.UI.Notifications.ToastNotification]::new($doc)); } \
              catch { \
                $k = 'HKCU:\\Software\\Classes\\AppUserModelId\\FreecodeNotifyDone.Watcher'; \
                New-Item $k -Force | Out-Null; \
                Set-ItemProperty $k DisplayName 'Freecode Notifier'; \
                [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('FreecodeNotifyDone.Watcher').Show( \
                [Windows.UI.Notifications.ToastNotification]::new($doc)); }";
    let mut cmd = Command::new("powershell");
    cmd.env("FREECODE_TOAST_XML", &xml)
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", ps]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    match run_cmd_bounded(&mut cmd, Duration::from_secs(15)) {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            let err = err.trim().chars().take(300).collect::<String>();
            if !err.is_empty() { log(&format!("desktop toast FAILED: {err}")); }
        }
        Err(e) => log(&format!("desktop toast FAILED ({e})")),
    }
}

// ---------------------------------------------------------- update check
/// Public GitHub repo whose latest release is checked by "Check for updates".
const RELEASE_REPO: &str = "widewascoding/freecode-notify-done";
const RELEASES_PAGE: &str = "https://github.com/widewascoding/freecode-notify-done/releases/latest";

/// Split a version string ("v1.10.0", "1.2.0-beta.1") into numeric parts.
fn version_parts(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .take(3)
        .map(|s| s.parse().unwrap_or(0))
        .collect()
}

/// True when `latest` is a strictly newer version than `current`.
fn version_is_newer(latest: &str, current: &str) -> bool {
    let l = version_parts(latest);
    let c = version_parts(current);
    for i in 0..l.len().max(c.len()) {
        let a = l.get(i).copied().unwrap_or(0);
        let b = c.get(i).copied().unwrap_or(0);
        if a != b { return a > b; }
    }
    false
}

/// Ask GitHub for the latest release tag + page URL (unauthenticated REST
/// call via PowerShell; bounded so a hung network can't block the tray).
#[cfg(windows)]
fn check_latest_release() -> Result<(String, String), String> {
    let ps = format!(
        "$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'; \
         [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
         $r = Invoke-RestMethod -Uri 'https://api.github.com/repos/{RELEASE_REPO}/releases/latest' \
           -Headers @{{ 'User-Agent' = 'freecode-notify-done'; 'Accept' = 'application/vnd.github+json' }}; \
         Write-Output $r.tag_name; Write-Output $r.html_url"
    );
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", ps.as_str()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let out = run_cmd_bounded(&mut cmd, Duration::from_secs(20))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().chars().take(200).collect::<String>();
        return Err(if err.is_empty() { "GitHub request failed".into() } else { err });
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines().map(|l| l.trim()).filter(|l| !l.is_empty());
    let tag = lines.next().unwrap_or("").to_string();
    let url = lines.next().unwrap_or("").to_string();
    if tag.is_empty() {
        return Err("GitHub returned no release information".into());
    }
    // Only ever open GitHub over HTTPS; otherwise fall back to the
    // known releases page.
    let url = if url.starts_with("https://github.com/") { url } else { RELEASES_PAGE.to_string() };
    Ok((tag, url))
}

#[cfg(windows)]
fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Native message box (the app has no console window to print to).
#[cfg(windows)]
fn show_msg(text: &str, caption: &str, flags: u32) -> i32 {
    let t = wide_str(text);
    let c = wide_str(caption);
    unsafe { win32::MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), flags) }
}

#[cfg(windows)]
fn open_in_browser(url: &str) {
    if !url.starts_with("https://") { return; }
    let op = wide_str("open");
    let f = wide_str(url);
    unsafe {
        win32::ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), f.as_ptr(),
                             std::ptr::null(), std::ptr::null(), 1);
    }
}

/// Tray action: check GitHub, then tell the user and (if newer) offer to
/// open the release download page.
#[cfg(windows)]
fn run_update_check_ui() {
    const MB_OK: u32 = 0x0;
    const MB_YESNO: u32 = 0x4;
    const MB_ICONINFORMATION: u32 = 0x40;
    const MB_ICONWARNING: u32 = 0x30;
    const IDYES: i32 = 6;
    let cur = env!("CARGO_PKG_VERSION");
    match check_latest_release() {
        Ok((tag, url)) => {
            if version_is_newer(&tag, cur) {
                log(&format!("update check: new version {tag} available (current v{cur})"));
                let msg = format!(
                    "A new version is available: {tag}\nYou have v{cur}.\n\nOpen the download page?"
                );
                if show_msg(&msg, "Freecode Notifier — Update available",
                            MB_YESNO | MB_ICONINFORMATION) == IDYES {
                    open_in_browser(&url);
                }
            } else {
                log(&format!("update check: up to date (v{cur}; latest release {tag})"));
                show_msg(&format!("You're up to date (v{cur}).\nLatest release: {tag}"),
                         "Freecode Notifier — Up to date", MB_OK | MB_ICONINFORMATION);
            }
        }
        Err(e) => {
            log(&format!("update check FAILED: {e}"));
            show_msg(&format!("Couldn't check for updates.\n\n{e}"),
                     "Freecode Notifier — Update check failed", MB_OK | MB_ICONWARNING);
        }
    }
}

fn notify_all(cfg: &Config, title: &str, message: &str, dry_run: bool) -> bool {
    notify_all_u(cfg, title, message, Urgency::Done, dry_run)
}

/// Same as `notify_all` but with an explicit urgency (ntfy
/// Priority/Tags). Test/start pings pass `Done` (normal buzz).
fn notify_all_u(cfg: &Config, title: &str, message: &str, urgency: Urgency, dry_run: bool) -> bool {
    if dry_run {
        log(&format!("[DRY-RUN] would notify phone+toast ({:?}): {title:?} / {message:?}", urgency.label()));
        return true;
    }
    let ok = notify_phone(cfg, title, message, urgency);
    notify_desktop(title, message);
    ok
}

// ---------------------------------------------------------------- watch loop
struct Pending {
    idle_ms: i64,
    outcome: Option<String>,
    detected_at: Instant,
}

fn process_idle(
    con: &Connection,
    row: &IdleRow,
    labels: &HashMap<String, String>,
    busy: &mut HashSet<String>,
    pending: &mut HashMap<String, Pending>,
    require_busy: bool,
) {
    let lab = labels
        .get(&row.session_id)
        .cloned()
        .unwrap_or_else(|| format!("{}...", row.session_id.chars().take(20).collect::<String>()));
    let u_ms = latest_user_time(con, &row.session_id);
    // A turn that started and finished inside one poll window never got
    // tracked as busy (the busy pass runs before idles are processed,
    // and by the time we look, the user msg + idle are both in the DB).
    // Recover it from the DB: the user msg behind this idle proves the
    // turn ran. This was dropping real, long turns (e.g. 2873s).
    let age = match (u_ms, row.time_created) {
        (Some(u), i) if i > u => Some((i - u) as f64 / 1000.0),
        _ => None,
    };
    let saw_busy = busy.contains(&row.session_id)
        || matches!(u_ms, Some(u) if u < row.time_created);
    if saw_busy && !busy.contains(&row.session_id) {
        busy.insert(row.session_id.clone());
        log(&format!(
            "  -> busy recovered from DB for [{lab}] (turn started+finished within one poll)"
        ));
    }
    log(&format!(
        "new idle event [{lab}]: at {} (outcome={}, turn_age={}s, busy_seen={})",
        ms_to_stamp(row.time_created),
        row.outcome.as_deref().unwrap_or("None"),
        age.map(|a| format!("{a:.1}")).unwrap_or_else(|| "None".into()),
        saw_busy
    ));
    if let Some(a) = age {
        if a < 0.0 {
            log("  -> ignored (idle timestamp before user msg; clock anomaly)");
            return;
        }
    }
    if require_busy && !saw_busy {
        log("  -> ignored (no user msg behind this idle; require_busy_seen=on). \
             Set it false in config.json if you want every idle to ping.");
        return;
    }
    match row.outcome.as_deref() {
        None | Some("succeeded") | Some("error") | Some("failed") => {}
        Some(other) => log(&format!("  -> noted outcome={other:?}; still pinging (turn ended).")),
    }
    pending.insert(
        row.session_id.clone(),
        Pending { idle_ms: row.time_created, outcome: row.outcome.clone(), detected_at: Instant::now() },
    );
    log(&format!("  -> candidate done [{lab}]; confirming (a new msg in THIS chat cancels)..."));
    busy.remove(&row.session_id);
}

/// Stop flag shared with the watch thread (tray Start/Stop menu).
static WATCH_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Core watch loop. Runs on its own thread; polls the DB until
/// WATCH_RUNNING is cleared, then returns so the tray can restart it.
/// Caller owns the single-instance lock lifetime.
fn watch_loop(cfg: &Config, dry_run: bool) {
    WATCH_RUNNING.store(true, std::sync::atomic::Ordering::SeqCst);
    let pidfile = pid_path();
    let _ = fs::write(&pidfile, std::process::id().to_string());

    let poll = Duration::from_secs_f64(cfg.poll_seconds.max(0.2));
    let confirm = Duration::from_secs_f64(cfg.confirm_seconds.max(0.0));
    let cooldown = Duration::from_secs_f64(cfg.cooldown_seconds.max(0.0));

    log("============================================================");
    log(&format!(
        "Watcher v2 (Rust) started (pid {}){} Topic: {}",
        std::process::id(),
        if dry_run { " [DRY-RUN]" } else { "" },
        cfg.topic
    ));
    log(&format!("DB: {}", cfg.db_path));
    log(&format!(
        "Poll every {}s; confirm {}s; cooldown {}s; require_busy_seen={}",
        cfg.poll_seconds, cfg.confirm_seconds, cfg.cooldown_seconds, cfg.require_busy_seen
    ));

    let con = match db_connect(&cfg.db_path) {
        Ok(c) => c,
        Err(e) => {
            log(&format!("FATAL: cannot open Freecode DB ({e}). Is Freecode installed / has it run yet?"));
            let _ = fs::remove_file(&pidfile);
            return;
        }
    };

    // Heartbeat written at startup and every ~60s in the loop, so
    // "alive but idle" is answerable from the log file alone.
    log(&format!("heartbeat pid={} ts={}", std::process::id(), {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }));

    let (mut last_idle_ms, first_sid) = match latest_idle(&con) {
        Ok(Some(r)) => {
            log(&format!(
                "Baseline idle: session {}... at {} (outcome={}). Only NEW idle events after this will ping.",
                short(&r.session_id),
                ms_to_stamp(r.time_created),
                r.outcome.as_deref().unwrap_or("None")
            ));
            (r.time_created, Some(r.session_id))
        }
        Ok(None) => {
            log("No idle rows yet in DB; will watch for the first one.");
            (0, None)
        }
        Err(e) => {
            log(&format!("FATAL: cannot read Freecode DB ({e})."));
            let _ = fs::remove_file(&pidfile);
            return;
        }
    };
    let _ = first_sid;

    if cfg.notify_on_start {
        notify_all(cfg, "Freecode watcher started",
                   "Phone notifications are on. You'll be pinged when a turn finishes.", dry_run);
    }

    let mut busy: HashSet<String> = HashSet::new();
    // Seed only FRESH in-flight turns. A session untouched for days
    // (e.g. a test chat idle since Dec 23) is not "busy"; seeding it
    // would make its eventual idle event ping as a false "done".
    // Fresh-only seeding: sessions untouched for >30min don't count.
    let stale = fresh_active_sessions(&con, 24 * 60 * 60 * 1000);
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    for (sid, u) in &stale {
        if *u <= now_ms - 30 * 60 * 1000 {
            log(&format!(
                "Not busy (stale, last user msg {}): session {}...",
                ms_to_stamp(*u),
                short(sid)
            ));
        } else {
            log(&format!("Seeded busy: session {}... has an in-flight turn (user msg {}).", short(sid), ms_to_stamp(*u)));
            busy.insert(sid.clone());
        }
    }

    let mut pending: HashMap<String, Pending> = HashMap::new();
    let mut cooldown_until: Option<Instant> = None;
    let mut err_streak: u32 = 0;
    let mut heartbeat_at = Instant::now();
    // Cached session titles: full-table scan every 2s poll was wasteful
    // on a 400MB DB. Refresh at most once a minute (titles rarely change);
    // process_idle needs a map reference, so cache lives here.
    let mut labels_cache: HashMap<String, String> = session_title_map(&con);
    let mut labels_at = Instant::now();

    loop {
        // Interruptible sleep in 200ms slices so Stop reacts promptly.
        let slept_from = Instant::now();
        while slept_from.elapsed() < poll {
            if !WATCH_RUNNING.load(std::sync::atomic::Ordering::SeqCst) {
                log("Watcher stopped (tray).");
                WATCH_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
                return;
            }
            thread::sleep(Duration::from_millis(200));
        }
        if !WATCH_RUNNING.load(std::sync::atomic::Ordering::SeqCst) {
            log("Watcher stopped (tray).");
            return;
        }

        // Re-open each poll? Keep one read-only connection; WAL mode lets
        // us see new rows. On error, drop and reconnect next loop.
        // Periodic heartbeat (every ~60s of loop time) so "alive but
        // idle" is distinguishable from "hung/dead" in the log alone.
        if heartbeat_at.elapsed() >= Duration::from_secs(60) {
            heartbeat_at = Instant::now();
            log(&format!(
                "heartbeat pid={} ts={}",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
            ));
        }

        let new_idles = match new_idles_since(&con, last_idle_ms) {
            Ok(v) => { err_streak = 0; v }
            Err(e) => {
                err_streak += 1;
                log(&format!("DB read error ({e}); will retry (streak {err_streak})"));
                // Interruptible backoff (cap 30s) so tray Stop stays prompt.
                let backoff = Duration::from_secs((poll.as_secs() * err_streak as u64).min(30));
                let started = Instant::now();
                while started.elapsed() < backoff {
                    if !WATCH_RUNNING.load(std::sync::atomic::Ordering::SeqCst) {
                        log("Watcher stopped (tray).");
                        return;
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                continue;
            }
        };

        // Track busy starts for every active chat. Only a session whose
        // newest user msg is FRESH counts; a stale "active" (user newer
        // than idle but days old) must not seed busy (false-done risk).
        for (sid, u) in fresh_active_sessions(&con, 30 * 60 * 1000) {
            if !busy.contains(&sid) {
                busy.insert(sid.clone());
                log(&format!("busy seen: session {}... (user msg {})", short(&sid), ms_to_stamp(u)));
            }
        }

        if labels_at.elapsed() >= Duration::from_secs(60) || !new_idles.is_empty() {
            labels_at = Instant::now();
            labels_cache = session_title_map(&con);
        }
        let labels = &labels_cache;

        // Resolve confirms (per-session).
        let keys: Vec<String> = pending.keys().cloned().collect();
        for sid in keys {
            let p = match pending.get(&sid) {
                Some(p) if p.detected_at.elapsed() >= confirm => {
                    Pending { idle_ms: p.idle_ms, outcome: p.outcome.clone(), detected_at: p.detected_at }
                }
                _ => continue,
            };
            let lab = labels.get(&sid).cloned().unwrap_or_else(|| short(&sid));
            let mut cancelled = false;
            if let Some(nu) = latest_user_time(&con, &sid) {
                if nu > p.idle_ms {
                    log(&format!("CONFIRM cancelled [{lab}]: new user turn started at {}; no ping", ms_to_stamp(nu)));
                    cancelled = true;
                    busy.insert(sid.clone());
                }
            }
            if cancelled {
                pending.remove(&sid);
                continue;
            }
            if let Some(until) = cooldown_until {
                if Instant::now() < until {
                    continue; // keep pending; ping after cooldown
                }
            }
            let dur = match latest_user_time(&con, &sid) {
                Some(pu) => format!(" Turn took ~{}s.", (p.idle_ms - pu) / 1000),
                None => String::new(),
            };
            // Chat name + final-answer summary + importance level.
            let final_text = if cfg.include_summary {
                last_answer_text(&con, &sid, p.idle_ms)
            } else { None };
            let urgency = if cfg.include_summary {
                classify_urgency(p.outcome.as_deref(), final_text.as_deref())
            } else { Urgency::Done };
            let (title, message) = if cfg.include_summary {
                let snippet = final_text
                    .as_deref()
                    .map(|t| summarize_answer(t, urgency, cfg.summary_max_chars.max(40)));
                let mut msg = format!("Chat: {lab}.{dur}");
                if let Some(s) = &snippet {
                    if !s.is_empty() { msg = format!("{msg}\n{s}"); }
                }
                (format!("{} — {lab}", urgency.label()), msg)
            } else {
                (cfg.title.clone(), format!("{} Chat: {lab}.{dur}", cfg.message))
            };
            log(&format!(
                "DONE confirmed [{lab}]: idle at {} (outcome={}, urgency={}).{dur} Notifying...",
                ms_to_stamp(p.idle_ms),
                p.outcome.as_deref().unwrap_or("None"),
                urgency.label()
            ));
            notify_all_u(cfg, &title, &message, urgency, dry_run);
            cooldown_until = Some(Instant::now() + cooldown);
            pending.remove(&sid);
        }

        if new_idles.is_empty() {
            continue;
        }
        for row in &new_idles {
            process_idle(&con, row, labels, &mut busy, &mut pending, cfg.require_busy_seen);
            if row.time_created > last_idle_ms {
                last_idle_ms = row.time_created;
            }
        }
    }
}

// ---------------------------------------------------------------- main
fn launch_background(dry_run: bool) {
    let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from(env::args().next().unwrap_or_default()));
    let mut cmd = Command::new(&exe);
    if dry_run { cmd.arg("--dry-run"); }
    cmd.current_dir(base_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: survive the launcher.
        cmd.creation_flags(0x00000008 | 0x00000200);
    }
    match cmd.spawn() {
        Ok(child) => out_line(&format!("Background watcher launched (pid {}). Topic: {}", child.id(), load_config().topic)),
        Err(e) => out_line(&format!("Failed to launch background watcher: {e}")),
    }
}

fn watcher_already_running() -> Option<u32> {
    let pidfile = pid_path();
    let txt = fs::read_to_string(&pidfile).ok()?;
    let pid: u32 = txt.trim().parse().ok()?;
    if pid == 0 || pid == std::process::id() {
        return None;
    }
    // Alive? Opening a process handle succeeds only for a live pid.
    #[cfg(windows)]
    {
        extern "system" { fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: i32, dwProcessId: u32) -> *mut std::ffi::c_void; }
        extern "system" { fn CloseHandle(h: *mut std::ffi::c_void) -> i32; }
        let h = unsafe { OpenProcess(0x1000, 0, pid) }; // PROCESS_QUERY_LIMITED_INFORMATION
        if !h.is_null() {
            unsafe { CloseHandle(h) };
            return Some(pid);
        }
    }
    None
}

// ---------------------------------------------------------------- tray app
/// Runs the tray UI on the main thread. The watch loop runs on a worker
/// thread; this thread pumps the Win32 message loop (via muda/tray-icon)
/// and handles Start/Stop watcher, Send test, Exit.
#[cfg(windows)]
fn run_tray(cfg: Config) {
    use muda::{Menu, MenuItem, PredefinedMenuItem, CheckMenuItem};
    use std::sync::{Arc, Mutex};
    use tray_icon::TrayIconBuilder;

    // Tray icon: simple bell drawn programmatically (no .ico asset needed).
    let icon = make_bell_icon();

    let menu = Menu::new();
    let item_start = CheckMenuItem::new("Start watcher", true, false, None);
    let item_test = MenuItem::new("Send test notification", true, None);
    let item_update = MenuItem::new("Check for updates", true, None);
    let item_exit = MenuItem::new("Exit program", true, None);
    let _ = menu.append(&item_start);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&item_test);
    let _ = menu.append(&item_update);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&item_exit);

    let tray = match TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Freecode Phone Notifier")
        .with_icon(icon)
        .build()
    {
        Ok(t) => t,
        Err(e) => {
            // Do NOT call run_foreground here: the single-instance lock
            // is already held by THIS process, so the fallback would
            // instantly exit ("already running") and silently kill
            // watching. Watch directly on this thread instead.
            log(&format!(
                "Tray init failed ({e}); watching without a tray icon (run again later for the tray)."
            ));
            watch_loop(&cfg, false);
            return;
        }
    };

    // Worker handle so Stop can join promptly.
    let worker: Arc<Mutex<Option<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));

    // Auto-start watching (previous behavior) with the box checked.
    // Reflect what actually happened: maybe the worker died instantly
    // (DB gone), in which case an always-checked box would lie.
    spawn_watcher(&cfg, &worker, true);
    item_start.set_checked(WATCH_RUNNING.load(std::sync::atomic::Ordering::SeqCst));

    let test_cfg = cfg.clone();
    let event_receiver = muda::MenuEvent::receiver().clone();
    loop {
        // muda delivers events via a channel pumped by the OS loop;
        // poll with a short timeout so we stay responsive either way.
        match event_receiver.try_recv() {
            Ok(ev) => {
                if ev.id() == item_start.id() {
                    let now_checked = !WATCH_RUNNING.load(std::sync::atomic::Ordering::SeqCst);
                    item_start.set_checked(now_checked);
                    spawn_watcher(&cfg, &worker, now_checked);
                    let _ = tray.set_tooltip(Some(if now_checked {
                        "Freecode Phone Notifier (watching)"
                    } else {
                        "Freecode Phone Notifier (stopped)"
                    }));
                } else if ev.id() == item_test.id() {
                    let c = test_cfg.clone();
                    thread::spawn(move || {
                        notify_all(&c, "Test: Freecode watcher",
                                   "If you see this on your phone, notifications work. This was a test.",
                                   false);
                    });
                } else if ev.id() == item_update.id() {
                    // Background thread: the GitHub request + message box
                    // must not freeze the tray message loop.
                    thread::spawn(run_update_check_ui);
                } else if ev.id() == item_exit.id() {
                    WATCH_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
                    if let Ok(mut g) = worker.lock() {
                        if let Some(h) = g.take() { let _ = h.join(); }
                    }
                    log("Tray app exited.");
                    std::process::exit(0);
                }
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
                // Keep Win32 messages flowing for tray-icon.
                pump_win32_messages();
                // If the worker died on its own (e.g. DB unreadable),
                // WATCH_RUNNING is false but the checkbox still shows
                // checked — "not running" with no tray indication.
                // Clear the stale checked state so toggles stay honest.
                if !WATCH_RUNNING.load(std::sync::atomic::Ordering::SeqCst) {
                    if item_start.is_checked() {
                        item_start.set_checked(false);
                        let _ = tray.set_tooltip(Some("Freecode Phone Notifier (stopped)"));
                        log("Watcher thread ended; tray checkbox cleared (Start watcher to resume).");
                    }
                }
            }
        }
    }
}

#[cfg(windows)]
fn pump_win32_messages() {
    // PeekMessage loop: tray-icon relies on the thread message queue.
    #[repr(C)]
    struct MSG { hwnd: isize, message: u32, wparam: usize, lparam: isize, time: u32, pt_x: i32, pt_y: i32 }
    extern "system" {
        fn PeekMessageW(lpMsg: *mut MSG, hWnd: isize, wMsgFilterMin: u32, wMsgFilterMax: u32, wRemoveMsg: u32) -> i32;
        fn TranslateMessage(lpMsg: *const MSG) -> i32;
        fn DispatchMessageW(lpMsg: *const MSG) -> isize;
    }
    const PM_REMOVE: u32 = 1;
    let mut msg = MSG { hwnd: 0, message: 0, wparam: 0, lparam: 0, time: 0, pt_x: 0, pt_y: 0 };
    while unsafe { PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) } != 0 {
        unsafe { TranslateMessage(&msg); DispatchMessageW(&msg); }
    }
}

#[cfg(windows)]
fn spawn_watcher(
    cfg: &Config,
    worker: &std::sync::Arc<std::sync::Mutex<Option<thread::JoinHandle<()>>>>,
    start: bool,
) {
    use std::sync::atomic::Ordering;
    if start {
        if WATCH_RUNNING.load(Ordering::SeqCst) {
            return;
        }
        // Join a previous finished/stopping worker first.
        if let Ok(mut g) = worker.lock() {
            if let Some(h) = g.take() { let _ = h.join(); }
        }
        let c = cfg.clone();
        let h = thread::spawn(move || watch_loop(&c, false));
        if let Ok(mut g) = worker.lock() { *g = Some(h); }
        log("Watcher started (tray).");
    } else {
        WATCH_RUNNING.store(false, Ordering::SeqCst);
        if let Ok(mut g) = worker.lock() {
            if let Some(h) = g.take() { let _ = h.join(); }
        }
        log("Watcher stopped (tray).");
    }
}

/// Draws a simple bell icon so the tray doesn't need an asset file.
#[cfg(windows)]
fn make_bell_icon() -> tray_icon::Icon {
    // 32x32 RGBA: yellow bell dome + clapper on transparent bg.
    let size = 32u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let px = |x: i32, y: i32, rgba: &mut Vec<u8>| -> bool {
        if x < 0 || y < 0 || x as u32 >= size || y as u32 >= size { return false; }
        let i = ((y as u32 * size + x as u32) * 4) as usize;
        rgba[i] = 255; rgba[i + 1] = 200; rgba[i + 2] = 40; rgba[i + 3] = 255;
        true
    };
    for y in 6..24i32 {
        // dome narrows toward the top
        let half = 3 + ((y - 6) as f32 / 18.0 * 7.0).round() as i32;
        for x in (16 - half)..(16 + half) { px(x, y, &mut rgba); }
    }
    // top knob + bottom rim/clapper
    for y in 4..7i32 { for x in 14..18i32 { px(x, y, &mut rgba); } }
    for x in 7..25i32 { px(x, 24, &mut rgba); }
    for y in 25..28i32 { for x in 14..18i32 { px(x, y, &mut rgba); } }
    match tray_icon::Icon::from_rgba(rgba, size, size) {
        Ok(icon) => icon,
        Err(e) => {
            // Should never happen with fixed 32x32 data, but a panic
            // here would kill the tray silently. Retry with a 1x1
            // transparent icon (size-valid by construction); if even
            // that fails, leak a zeroed dummy via a thread-local is
            // overkill — TrayIconBuilder will surface the real error.
            log(&format!("bell icon build failed ({e}); using fallback icon"));
            match tray_icon::Icon::from_rgba(vec![0u8; 4], 1, 1) {
                Ok(icon) => icon,
                Err(_) => tray_icon::Icon::from_rgba(vec![0u8; 4], 1, 1)
                    .expect("1x1 icon construction is infallible for size"),
            }
        }
    }
}

fn run_foreground(cfg: &Config, dry_run: bool) {
    // Hard single-instance guard shared by tray + foreground modes.
    let _lock = match acquire_instance_lock() {
        Ok(l) => l,
        Err(e) if e == "already-running" => {
            log("Another watcher is already running; this copy is exiting (no pings from it).");
            err_line("Another Freecode watcher is already running; exiting.");
            return;
        }
        Err(e) => {
            log(&format!("WARNING: single-instance lock unavailable ({e}); continuing without it."));
            // Dummy handle (never released usefully). Opening "NUL"
            // cannot fail on Windows in practice; if it somehow does,
            // open our own exe (always exists while running).
            let handle = match std::fs::File::open("NUL") {
                Ok(f) => f,
                Err(_) => match std::env::current_exe().and_then(|p| std::fs::File::open(p)) {
                    Ok(f) => f,
                    Err(e2) => {
                        log(&format!("FATAL: cannot obtain any dummy lock handle ({e2}); exiting."));
                        std::process::exit(1);
                    }
                },
            };
            InstanceLock { #[cfg(windows)] handle }
        }
    };
    watch_loop(cfg, dry_run);
}

fn main() {
    install_panic_hook();
    let args: Vec<String> = env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let cfg = load_config();

    // --background must not spawn a duplicate: if a watcher is already
    // alive, say so and exit instead of launching another copy.
    if has("--background") {
        if let Some(pid) = watcher_already_running() {
            log(&format!("Watcher already running (pid {pid}); not starting another."));
            out_line(&format!("A watcher is already running (pid {pid}); not starting another."));
            return;
        }
    }

    if has("--show-topic") {
        out_line(&format!("{}/{}", cfg.server.trim_end_matches('/'), cfg.topic));
        return;
    }
    #[cfg(windows)]
    if has("--check-updates") {
        let cur = env!("CARGO_PKG_VERSION");
        match check_latest_release() {
            Ok((tag, url)) => {
                if version_is_newer(&tag, cur) {
                    out_line(&format!("UPDATE AVAILABLE: {tag} (you have v{cur}). {url}"));
                } else {
                    out_line(&format!("UP TO DATE: v{cur} (latest release {tag})."));
                }
            }
            Err(e) => out_line(&format!("UPDATE CHECK FAILED: {e}")),
        }
        return;
    }
    if has("--test") {
        let ok = notify_all(&cfg, "Test: Freecode watcher",
                            "If you see this on your phone, notifications work. This was a test.",
                            has("--dry-run"));
        out_line(if ok { "TEST SENT OK" } else { "TEST FAILED - see watcher.log" });
        return;
    }
    if has("--background") {
        launch_background(has("--dry-run"));
        return;
    }
    if has("--tray") || has("--foreground") {
        // --tray is the default UI; --foreground is the old console watch.
        if has("--foreground") {
            run_foreground(&cfg, has("--dry-run"));
        } else {
            // Single-instance lock for the tray app itself.
            match acquire_instance_lock() {
                Ok(_lock) => {
                    // Hold the lock for the tray's lifetime: leak into a
                    // static via Box::leak so it lives until process exit.
                    let _held: &'static mut InstanceLock = Box::leak(Box::new(_lock));
                    #[cfg(windows)]
                    run_tray(cfg);
                    #[cfg(not(windows))]
                    run_foreground(&cfg, has("--dry-run"));
                }
                Err(e) if e == "already-running" => {
                    err_line("Another Freecode watcher is already running; exiting.");
                    return;
                }
                Err(e) => {
                    log(&format!("WARNING: single-instance lock unavailable ({e}); continuing without it (duplicates possible)."));
                    #[cfg(windows)]
                    run_tray(cfg);
                    #[cfg(not(windows))]
                    run_foreground(&cfg, has("--dry-run"));
                }
            }
        }
        return;
    }
    // Default: tray app on Windows (no console window flash), foreground
    // watch elsewhere.
    #[cfg(windows)]
    {
        if !has("--dry-run") {
            match acquire_instance_lock() {
                Ok(_lock) => {
                    let _held: &'static mut InstanceLock = Box::leak(Box::new(_lock));
                    run_tray(cfg);
                }
                Err(e) if e == "already-running" => {
                    err_line("Another Freecode watcher is already running; exiting.");
                }
                Err(e) => {
                    log(&format!("WARNING: single-instance lock unavailable ({e}); continuing without it (duplicates possible)."));
                    run_tray(cfg)
                }
            }
            return;
        }
    }
    run_foreground(&cfg, has("--dry-run"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(version_is_newer("v1.2.0", "1.1.0"));
        assert!(version_is_newer("v1.10.0", "1.9.9"));
        assert!(version_is_newer("2.0", "1.9.9"));
        assert!(version_is_newer("v1.1.0", "1.0.9"));
        assert!(!version_is_newer("v1.1.0", "1.1.0"));
        assert!(!version_is_newer("v1.0.0", "1.1.0"));
        assert!(!version_is_newer("v1.1", "1.1.0"));
        assert!(version_is_newer("v1.2.0-beta.1", "1.1.0"));
    }

    #[test]
    fn title_header_is_ascii_safe() {
        let t = safe_title("LOW · no rush — New chat");
        assert_eq!(t, "LOW - no rush - New chat");
        assert!(safe_title("DONE — café ✅").is_ascii());
        assert_eq!(safe_title("   "), "Freecode");
    }
}
