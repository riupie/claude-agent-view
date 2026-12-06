//! Kanban web UI for Claude Code sessions.
//!
//! Usage: claude-sessions-ui [port]                 foreground (default 8765, loopback only)
//!        claude-sessions-ui start [port] | stop | restart [port] | status
//! start runs it in the background; state (pid, port, token) in ~/.claude/sessions-ui.json, log in sessions-ui.log.
//! Every /api/ call needs the per-launch token printed at startup (sent as X-CSUI).
//! Live state: `claude agents --json --all`; history: ~/.claude/projects/*/*.jsonl.
//! Actions shell out to the claude CLI (--bg, stop, rm). Trash = move transcript to
//! ~/.claude/session-trash/<project>/ (restore by moving back).
//! Tags: ~/.claude/sessions-ui-tags.json, {sessionId: [tag, ...]}; transcripts are never written.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server};

static PAGE: &str = include_str!("index.html");
/// Model aliases accepted from the UI ("" = CLI default); keep in sync with the <select> in index.html.
const MODELS: [&str; 5] = ["", "fable", "opus", "sonnet", "haiku"];
/// Effort (thinking) levels accepted from the UI ("" = CLI default); keep in sync with index.html.
const EFFORTS: [&str; 6] = ["", "low", "medium", "high", "xhigh", "max"];
const MAX_TAGS: usize = 8;

struct App {
    home: PathBuf,
    port: u16,
    token: String,
    cache: Mutex<HashMap<PathBuf, (SystemTime, Value)>>,
    agents: Mutex<(Option<Instant>, Vec<Value>)>,
    tags_lock: Mutex<()>,
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.chars().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) { c == '-' } else { matches!(c, '0'..='9' | 'a'..='f') }
        })
}

fn is_short(s: &str) -> bool {
    s.len() == 8 && s.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

/// 128-bit random hex token, regenerated every launch.
fn new_token() -> String {
    let mut b = [0u8; 16];
    fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("cannot read /dev/urandom");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Constant-time compare, so the token can't be guessed byte by byte via timing.
fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Trimmed, lowercased, deduped tags; None if any is empty, over 32 chars, has whitespace/control chars, or > MAX_TAGS.
fn norm_tags(v: &Value) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for t in v.as_array()? {
        let t = t.as_str()?.trim().to_lowercase();
        if t.is_empty() || t.chars().count() > 32 || t.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        if !out.contains(&t) {
            out.push(t);
        }
    }
    (out.len() <= MAX_TAGS).then_some(out)
}

fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Tool calls and results are sent whole (the UI folds them to one line, expandable), up to this many chars.
const CAP: usize = 20_000;

fn cap(s: &str) -> String {
    if s.chars().count() > CAP { format!("{}\n… (cut at {CAP} chars)", trunc(s, CAP)) } else { s.to_owned() }
}

/// Tool input as `key: value` lines with strings raw, so an Edit's old/new text or a Bash command reads as written.
fn fields(input: &Value) -> String {
    match input {
        Value::Object(m) => m.iter().map(|(k, v)| format!("{k}: {}", v.as_str().map_or_else(|| v.to_string(), str::to_owned))).collect::<Vec<_>>().join("\n"),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}

/// Message content as typed parts: {"k": "text"|"tool"|"result", "t": ...}, blank parts dropped; a tool part
/// carries the tool name in "t" and its input in "x". Kept separate so the UI renders Markdown only for prose.
fn parts_of(content: &Value) -> Vec<Value> {
    let part = |k: &str, t: String| (!t.trim().is_empty()).then(|| json!({"k": k, "t": t}));
    match content {
        Value::String(s) => part("text", s.clone()).into_iter().collect(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| match b["type"].as_str()? {
                "text" => part("text", b["text"].as_str()?.to_owned()),
                "tool_use" => Some(json!({"k": "tool", "t": b["name"].as_str().unwrap_or("?"), "x": cap(&fields(&b["input"]))})),
                "tool_result" => {
                    let flat: Vec<String> = parts_of(&b["content"]).iter().filter_map(|p| p["t"].as_str().map(str::to_owned)).collect();
                    part("result", cap(&flat.join("\n")))
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_lines(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes).lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn records(path: &Path) -> Vec<Value> {
    parse_lines(&fs::read(path).unwrap_or_default())
}

/// Transcript messages from byte offset `from` (an offset this returned before) up to the last complete line,
/// plus the offset to ask for next, so an open drawer reads only what was appended since its last poll.
/// `from` past the end means the file was replaced: start over and report `reset`.
/// shortcut: assumes transcripts are append-only (true today); a rewrite longer than `from` would be misread
fn transcript(path: &Path, from: u64) -> (Vec<Value>, u64, bool) {
    let Ok(mut f) = fs::File::open(path) else { return (Vec::new(), 0, true) };
    let reset = from > f.metadata().map(|m| m.len()).unwrap_or(0);
    let from = if reset { 0 } else { from };
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(from)).and_then(|_| f.read_to_end(&mut buf)).is_err() {
        return (Vec::new(), from, reset);
    }
    let end = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1); // a half-written last line waits
    let msgs = parse_lines(&buf[..end])
        .iter()
        .filter(|r| is_main_msg(r))
        .filter_map(|r| {
            let parts = parts_of(&r["message"]["content"]);
            (!parts.is_empty()).then(|| json!({"role": r["type"], "ts": r["timestamp"], "parts": parts}))
        })
        .collect();
    (msgs, from + end as u64, reset)
}

/// Slash commands the CLI listed to the model: `skill_listing` attachments, the initial full list plus later
/// deltas, as `- name: description` lines. First description per name wins.
/// shortcut: undocumented transcript format; if it changes this returns [] and only the "/" menu goes empty
fn skills_of(recs: &[Value]) -> Vec<Value> {
    let mut seen = HashSet::new();
    recs.iter()
        .filter(|r| r["attachment"]["type"] == "skill_listing")
        .flat_map(|r| r["attachment"]["content"].as_str().unwrap_or("").lines().filter_map(|l| l.strip_prefix("- ")))
        .map(|l| l.split_once(": ").unwrap_or((l, "")))
        .filter(|(n, _)| !n.is_empty() && !n.contains(char::is_whitespace) && seen.insert(n.to_owned()))
        .map(|(n, d)| json!({"name": n, "description": d.trim()}))
        .collect()
}

fn secs(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn is_main_msg(r: &Value) -> bool {
    matches!(r["type"].as_str(), Some("user" | "assistant")) && !r["isSidechain"].as_bool().unwrap_or(false)
}

impl App {
    fn projects(&self) -> PathBuf {
        self.home.join("projects")
    }

    fn project_dirs(&self) -> Vec<PathBuf> {
        fs::read_dir(self.projects())
            .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect())
            .unwrap_or_default()
    }

    fn summarize(&self, path: &Path) -> Value {
        let Ok(meta) = fs::metadata(path) else { return json!({}) };
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if let Some((m, v)) = self.cache.lock().unwrap().get(path) {
            if *m == mtime {
                return v.clone();
            }
        }
        let (mut title, mut first, mut cwd, mut msgs) = (String::new(), String::new(), String::new(), 0u64);
        let (mut model, mut effort, mut ctx, mut out) = (String::new(), String::new(), 0u64, 0u64);
        let mut counted = HashSet::new();
        for r in records(path) {
            if r["type"] == "ai-title" {
                title = r["aiTitle"].as_str().unwrap_or("").to_owned();
            }
            if !is_main_msg(&r) {
                continue;
            }
            if cwd.is_empty() {
                cwd = r["cwd"].as_str().unwrap_or("").to_owned();
            }
            let m = &r["message"];
            // latest real model wins (a session can switch models mid-way; "<synthetic>" marks CLI-generated replies)
            if let Some(md) = m["model"].as_str().filter(|md| !md.is_empty() && !md.starts_with('<')) {
                model = md.to_owned();
            }
            if let Some(e) = r["effort"].as_str().filter(|e| !e.is_empty()) {
                effort = e.to_owned();
            }
            if r["type"] == "user" && r["origin"]["kind"].as_str().unwrap_or("human") == "human" {
                if let Some(c) = m["content"].as_str() {
                    msgs += 1;
                    if first.is_empty() && !c.trim_start().starts_with('<') {
                        // skip slash-command/caveat wrappers
                        first = trunc(c, 200);
                    }
                }
            }
            // context = what the latest turn sent (input incl. cache), i.e. how full the window is now;
            // one response is split over several records repeating the same usage, so count each id once
            let u = &m["usage"];
            let sent: u64 = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"].iter().map(|k| u[k].as_u64().unwrap_or(0)).sum();
            if sent > 0 {
                ctx = sent;
            }
            if m["id"].as_str().map_or(true, |id| counted.insert(id.to_owned())) {
                out += u["output_tokens"].as_u64().unwrap_or(0);
            }
        }
        let s = json!({
            "sessionId": path.file_stem().and_then(|s| s.to_str()).unwrap_or(""),
            "project": path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()).unwrap_or(""),
            "title": title, "first": first, "cwd": cwd, "msgs": msgs, "ctx": ctx, "out": out, "model": model, "effort": effort,
            "mtime": secs(mtime), "size": meta.len(),
        });
        self.cache.lock().unwrap().insert(path.to_owned(), (mtime, s.clone()));
        s
    }

    fn tags_path(&self) -> PathBuf {
        self.home.join("sessions-ui-tags.json")
    }

    /// Missing file = no tags. Unreadable or corrupt = Err, so set_tags never replaces a file it couldn't parse.
    fn read_tags(&self) -> Result<Map<String, Value>, String> {
        let p = self.tags_path();
        match fs::read(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(e) => Err(format!("{}: {e}", p.display())),
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{} is not a JSON object ({e}); fix or move it", p.display())),
        }
    }

    /// Replace one session's tags ([] removes the entry); temp file + rename so a crash never leaves half a file.
    fn set_tags(&self, sid: &str, tags: &[String]) -> Result<(), String> {
        let _g = self.tags_lock.lock().unwrap();
        let mut all = self.read_tags()?;
        if tags.is_empty() {
            all.remove(sid);
        } else {
            all.insert(sid.to_owned(), json!(tags));
        }
        let (p, tmp) = (self.tags_path(), self.home.join("sessions-ui-tags.json.tmp"));
        private_file(&tmp)
            .and_then(|mut f| f.write_all(Value::Object(all).to_string().as_bytes()).and_then(|_| f.sync_all()))
            .and_then(|_| fs::rename(&tmp, &p))
            .map_err(|e| e.to_string())
    }

    fn live_agents(&self) -> Vec<Value> {
        // lock held across the ~1s CLI call on purpose: concurrent pollers share one result
        let mut g = self.agents.lock().unwrap();
        if g.0.map_or(true, |t| t.elapsed() > Duration::from_secs(2)) {
            if let Ok(out) = Command::new("claude").args(["agents", "--json", "--all"]).output() {
                if let Ok(Value::Array(a)) = serde_json::from_slice(&out.stdout) {
                    g.1 = a;
                }
            }
            g.0 = Some(Instant::now());
        }
        g.1.clone()
    }

    fn job_state(&self, short: &str) -> Value {
        // shortcut: reads the CLI's internal job state for the one-line status and an open question (the
        // picker is not in the transcript until answered); drop if `agents --json` adds them
        fs::read(self.home.join("jobs").join(short).join("state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_default()
    }

    fn sessions(&self) -> Vec<Value> {
        let mut rows: HashMap<String, Map<String, Value>> = HashMap::new();
        for dir in self.project_dirs() {
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                let uuid_stem = p.file_stem().and_then(|s| s.to_str()).is_some_and(is_uuid);
                if uuid_stem && p.extension().is_some_and(|x| x == "jsonl") {
                    if let Value::Object(m) = self.summarize(&p) {
                        rows.insert(p.file_stem().unwrap().to_string_lossy().into_owned(), m);
                    }
                }
            }
        }
        for a in self.live_agents() {
            let sid = a["sessionId"].as_str().unwrap_or("").to_owned();
            let r = rows.entry(sid.clone()).or_insert_with(|| {
                let mut m = Map::new();
                m.insert("sessionId".into(), json!(sid));
                m.insert("mtime".into(), json!(a["startedAt"].as_f64().unwrap_or(0.0) / 1000.0));
                m
            });
            for k in ["id", "kind", "name", "status", "state", "pid"] {
                r.insert(k.into(), a[k].clone());
            }
            r.insert("live".into(), json!(true));
            if let Some(c) = a["cwd"].as_str().filter(|c| !c.is_empty()) {
                r.insert("cwd".into(), json!(c));
            }
            if let Some(id) = a["id"].as_str().filter(|s| is_short(s)) {
                let st = self.job_state(id);
                r.insert("detail".into(), json!(st["detail"].as_str().unwrap_or("")));
                // only while blocked, in case a stale `block` outlives the question
                if let Some(q) = st["block"]["questions"].as_array().filter(|q| !q.is_empty() && a["state"] == "blocked") {
                    r.insert("ask".into(), json!(q));
                }
            }
        }
        let tags = self.read_tags().unwrap_or_else(|e| {
            eprintln!("tags: {e}");
            Map::new()
        });
        for (sid, r) in rows.iter_mut() {
            if let Some(t) = tags.get(sid) {
                r.insert("tags".into(), t.clone());
            }
        }
        let mut v: Vec<Value> = rows.into_values().map(Value::Object).collect();
        v.sort_by(|a, b| b["mtime"].as_f64().unwrap_or(0.0).total_cmp(&a["mtime"].as_f64().unwrap_or(0.0)));
        v
    }

    fn session_path(&self, sid: &str) -> Option<PathBuf> {
        if !is_uuid(sid) {
            return None; // trust boundary: UUID only, so the path can't escape projects/
        }
        self.project_dirs().into_iter().map(|d| d.join(format!("{sid}.jsonl"))).find(|p| p.is_file())
    }

    /// Skills from the newest transcript in `cwd`, else the newest anywhere (sessions() is newest first).
    /// `cwd` is only compared, never used as a path.
    fn skills(&self, cwd: &str) -> Vec<Value> {
        let ss = self.sessions();
        let newest = ss.iter().filter(|s| s["cwd"] == cwd).chain(ss.iter()).find_map(|s| self.session_path(s["sessionId"].as_str()?));
        newest.map(|p| skills_of(&records(&p))).unwrap_or_default()
    }

    fn known_cwds(&self) -> HashSet<String> {
        self.sessions().iter().filter_map(|s| s["cwd"].as_str().filter(|c| !c.is_empty()).map(str::to_owned)).collect()
    }

    fn cli(&self, args: Vec<String>, cwd: Option<String>) -> (bool, String) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut c = Command::new("claude");
            c.args(&args);
            if let Some(d) = cwd {
                c.current_dir(d);
            }
            let _ = tx.send(c.output());
        });
        // shortcut: on timeout the child is left running, not killed; fine for --bg/stop/rm which return fast
        let res = match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Ok(o)) => {
                let out = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
                (o.status.success(), out.trim().to_owned())
            }
            Ok(Err(e)) => (false, e.to_string()),
            Err(_) => (false, "timed out after 60s".into()),
        };
        // force a refresh only now: a poll during the command would otherwise cache the pre-command state
        self.agents.lock().unwrap().0 = None;
        res
    }

    fn trash(&self, sid: &str) -> Result<String, (u16, String)> {
        let p = self.session_path(sid).ok_or((404, "not found".to_owned()))?;
        if self.live_agents().iter().any(|a| a["sessionId"] == sid && a["status"] == "busy") {
            return Err((409, "session is running; stop it first".into()));
        }
        let dest = self.home.join("session-trash").join(p.parent().unwrap().file_name().unwrap());
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let io = |e: std::io::Error| (500, e.to_string());
        fs::create_dir_all(&dest).map_err(io)?;
        fs::rename(&p, dest.join(format!("{sid}.{stamp}.jsonl"))).map_err(io)?;
        let side = p.with_extension(""); // subagent/tool-output dir sharing the session id
        if side.is_dir() {
            fs::rename(&side, dest.join(format!("{sid}.{stamp}"))).map_err(io)?;
        }
        self.cache.lock().unwrap().remove(&p);
        if self.read_tags().is_ok_and(|t| t.contains_key(sid)) {
            if let Err(e) = self.set_tags(sid, &[]) {
                eprintln!("tags: {e}"); // the transcript is already moved; a stale tag entry is harmless
            }
        }
        Ok(format!("moved to {}", dest.display()))
    }

    fn post(&self, act: &str, body: &Value) -> (u16, Value) {
        let s = |k: &str| body[k].as_str().unwrap_or("").trim().to_owned();
        let (sid, short, prompt) = (s("sessionId"), s("id"), s("prompt"));
        let bad = |m: &str| (400, json!({"error": m}));
        let (model, effort) = (s("model"), s("effort"));
        if !MODELS.contains(&model.as_str()) {
            return bad("unknown model");
        }
        if !EFFORTS.contains(&effort.as_str()) {
            return bad("unknown effort level");
        }
        // "--bg [--model <alias>] [--effort <level>]"; empty = CLI default
        let mut bg: Vec<String> = vec!["--bg".into()];
        if !model.is_empty() {
            bg.extend(["--model".into(), model]);
        }
        if !effort.is_empty() {
            bg.extend(["--effort".into(), effort]);
        }
        let (ok, out) = match act {
            "new" => {
                let cwd = s("cwd");
                if prompt.is_empty() || !self.known_cwds().contains(&cwd) {
                    return bad("prompt and a known cwd required");
                }
                bg.extend(["--".into(), prompt]);
                self.cli(bg, Some(cwd))
            }
            "reply" => {
                if prompt.is_empty() || !is_uuid(&sid) {
                    return bad("prompt and sessionId required");
                }
                let Some(cwd) = self
                    .session_path(&sid)
                    .and_then(|p| self.summarize(&p)["cwd"].as_str().map(str::to_owned))
                    .filter(|c| self.known_cwds().contains(c))
                else {
                    return bad("session not found or its cwd is unknown");
                };
                // `--bg --resume` only continues a session whose process has exited; on a live one it
                // silently starts a copy under a new id, so the reply never shows up in this session.
                let live = self.live_agents().into_iter().find(|a| a["sessionId"] == sid.as_str() && !a["status"].is_null());
                let mut note = "";
                if let Some(a) = live {
                    if a["kind"] != "background" {
                        return (409, json!({"error": "session is open in a terminal; reply there (resuming it here would start a copy)"}));
                    }
                    if a["status"] == "busy" {
                        return (409, json!({"error": "session is working; wait until it finishes, or stop it first"}));
                    }
                    let Some(short) = a["id"].as_str().filter(|s| is_short(s)).map(str::to_owned) else {
                        return (500, json!({"error": "background session has no id"}));
                    };
                    let (ok, out) = self.cli(vec!["stop".into(), short], None); // conversation is kept
                    if !ok {
                        return (500, json!({"ok": false, "output": out}));
                    }
                }
                let is_bg = self.live_agents().iter().any(|a| a["sessionId"] == sid.as_str() && a["kind"] == "background");
                if is_bg {
                    // a background session keeps its saved options; passing --model/--effort would start a copy
                    if bg.len() > 1 {
                        note = "\nnote: model/effort ignored, background sessions keep the options they were started with";
                    }
                    bg.truncate(1);
                }
                bg.extend(["--resume".into(), sid, "--".into(), prompt]);
                let (ok, out) = self.cli(bg, Some(cwd));
                (ok, format!("{out}{note}"))
            }
            "stop" | "rm" => {
                if !is_short(&short) {
                    return bad("background id required");
                }
                self.cli(vec![act.into(), short], None)
            }
            "tags" => {
                let Some(tags) = norm_tags(&body["tags"]).filter(|_| is_uuid(&sid)) else {
                    return bad("sessionId and up to 8 tags (1-32 chars, no spaces) required");
                };
                return match self.set_tags(&sid, &tags) {
                    Ok(()) => (200, json!({"ok": true, "tags": tags})),
                    Err(e) => (500, json!({"error": e})),
                };
            }
            "skills" => return (200, Value::from(self.skills(&s("cwd")))),
            "trash" => match self.trash(&sid) {
                Ok(m) => (true, m),
                Err((code, m)) => return (code, json!({"error": m})),
            },
            _ => return (404, json!({"error": "not found"})),
        };
        (if ok { 200 } else { 500 }, json!({"ok": ok, "output": out}))
    }

    fn handle(&self, mut req: Request) {
        let hdr = |name: &'static str| {
            req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str().to_owned()).unwrap_or_default()
        };
        // Host check blocks DNS rebinding; the X-CSUI token blocks other local users/processes and,
        // being a custom header, forces a CORS preflight we never allow
        let (host, csui, method) = (hdr("Host"), hdr("X-CSUI"), req.method().clone());
        let p = self.port;
        let (code, body, ctype) = if ![format!("127.0.0.1:{p}"), format!("localhost:{p}"), format!("[::1]:{p}")].contains(&host) {
            (403, json!({"error": "bad host"}).to_string(), "application/json")
        } else if req.url().starts_with("/api/") && !ct_eq(&csui, &self.token) {
            (403, json!({"error": "bad token: open the URL printed by claude-sessions-ui"}).to_string(), "application/json")
        } else {
            let url = req.url().to_owned();
            let (path, query) = url.split_once('?').unwrap_or((&url, ""));
            match (method, path) {
                (Method::Get, "/") => (200, PAGE.to_owned(), "text/html; charset=utf-8"),
                (Method::Get, "/api/sessions") => (200, Value::from(self.sessions()).to_string(), "application/json"),
                (Method::Get, "/api/session") => {
                    let q = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k)?.strip_prefix('=')).unwrap_or("");
                    let (msgs, next, reset) = self
                        .session_path(q("id"))
                        .map_or((Vec::new(), 0, true), |p| transcript(&p, q("from").parse().unwrap_or(0)));
                    (200, json!({"msgs": msgs, "next": next, "reset": reset}).to_string(), "application/json")
                }
                (Method::Post, p) if p.starts_with("/api/") => {
                    let mut raw = String::new();
                    let _ = req.as_reader().take(1 << 20).read_to_string(&mut raw);
                    match serde_json::from_str::<Value>(if raw.is_empty() { "{}" } else { &raw }) {
                        Ok(b) => {
                            let (c, v) = self.post(p.trim_start_matches("/api/"), &b);
                            (c, v.to_string(), "application/json")
                        }
                        Err(_) => (400, json!({"error": "bad json"}).to_string(), "application/json"),
                    }
                }
                _ => (404, json!({"error": "not found"}).to_string(), "application/json"),
            }
        };
        let mut resp = Response::from_string(body).with_status_code(code);
        for (k, v) in [
            ("Content-Type", ctype),
            // no framing (clickjacking); scripts may only talk to this server
            ("Content-Security-Policy", "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"),
            ("X-Frame-Options", "DENY"),
            ("X-Content-Type-Options", "nosniff"),
            ("Cache-Control", "no-store"),
            ("Referrer-Policy", "no-referrer"),
        ] {
            resp.add_header(Header::from_bytes(k, v).unwrap());
        }
        let _ = req.respond(resp);
    }
}

/// Create/truncate a file only the user can read: the state file and log both hold the token.
fn private_file(p: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(p)
}

fn url(st: &Value) -> String {
    format!("http://localhost:{}/#{}", st["port"], st["token"].as_str().unwrap_or(""))
}

/// The background server from the state file, if its pid is still a claude-sessions-ui process
/// (checked by name so a stale file after a reboot never makes `stop` kill a reused pid).
fn running(state: &Path) -> Option<Value> {
    let st: Value = serde_json::from_slice(&fs::read(state).ok()?).ok()?;
    let pid = st["pid"].as_u64()?.to_string();
    let out = Command::new("ps").args(["-p", &pid, "-o", "comm="]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).contains("claude-sessions").then_some(st)
}

fn start(home: &Path, port: u16) -> Result<String, String> {
    let (state, logp) = (home.join("sessions-ui.json"), home.join("sessions-ui.log"));
    if let Some(st) = running(&state) {
        return Ok(format!("already running (pid {}) → {}", st["pid"], url(&st)));
    }
    if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
        return Err(format!("port {port} is already in use (an instance not started with `start`?)"));
    }
    let token = new_token();
    let e = |e: std::io::Error| e.to_string();
    let log = private_file(&logp).map_err(e)?;
    let mut child = Command::new(std::env::current_exe().map_err(e)?)
        .arg(port.to_string())
        .env("CSUI_TOKEN", &token)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(e)?)
        .stderr(log)
        .process_group(0) // own process group: Ctrl+C or closing the terminal doesn't reach it
        .spawn()
        .map_err(e)?;
    let st = json!({"pid": child.id(), "port": port, "token": token});
    private_file(&state).and_then(|mut f| f.write_all(st.to_string().as_bytes())).map_err(e)?;
    for _ in 0..50 {
        if let Ok(Some(_)) = child.try_wait() {
            let _ = fs::remove_file(&state);
            return Err(format!("server exited during startup; see {}", logp.display()));
        }
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(format!("started (pid {}) → {}", child.id(), url(&st)));
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(format!("server not listening after 5s (pid {}); see {}", child.id(), logp.display()))
}

fn stop(home: &Path) -> Result<String, String> {
    let state = home.join("sessions-ui.json");
    let Some(st) = running(&state) else {
        let _ = fs::remove_file(&state);
        return Ok("not running".into());
    };
    let pid = st["pid"].to_string();
    Command::new("kill").arg(&pid).status().map_err(|e| e.to_string())?;
    for _ in 0..50 {
        if running(&state).is_none() {
            let _ = fs::remove_file(&state);
            return Ok(format!("stopped (pid {pid})"));
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(format!("pid {pid} still running after 5s"))
}

fn main() {
    let home = PathBuf::from(std::env::var("HOME").expect("HOME not set")).join(".claude");
    let args: Vec<String> = std::env::args().skip(1).collect();
    let port_at = |i: usize| -> u16 {
        args.get(i).map_or(8765, |a| {
            a.parse().unwrap_or_else(|_| {
                eprintln!("usage: claude-sessions-ui [port] | start [port] | stop | restart [port] | status");
                std::process::exit(2)
            })
        })
    };
    let ctl = match args.first().map(String::as_str) {
        Some("start") => Some(start(&home, port_at(1))),
        Some("stop") => Some(stop(&home)),
        Some("restart") => Some(stop(&home).and_then(|_| start(&home, port_at(1)))),
        Some("status") => Some(match running(&home.join("sessions-ui.json")) {
            Some(st) => Ok(format!("running (pid {}) → {}", st["pid"], url(&st))),
            None => Err("not running".into()),
        }),
        _ => None,
    };
    match ctl {
        Some(Ok(m)) => return println!("{m}"),
        Some(Err(m)) => {
            eprintln!("{m}");
            std::process::exit(1)
        }
        None => {}
    }
    let port = port_at(0);
    // token from `start` (via env so it never shows in `ps`); dropped so spawned claude agents don't inherit it
    let token = std::env::var("CSUI_TOKEN").ok().filter(|t| t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit()));
    std::env::remove_var("CSUI_TOKEN");
    let token = token.unwrap_or_else(new_token);
    let app = Arc::new(App { home, port, token: token.clone(), cache: Mutex::default(), agents: Mutex::new((None, Vec::new())), tags_lock: Mutex::default() });

    let v4 = Server::http(("127.0.0.1", port)).unwrap_or_else(|e| {
        eprintln!("cannot bind 127.0.0.1:{port}: {e}");
        std::process::exit(1)
    });
    // localhost resolves to ::1 first on Fedora; serve both loopbacks, never 0.0.0.0
    let mut servers = vec![v4];
    match Server::http(format!("[::1]:{port}")) {
        Ok(s) => servers.push(s),
        Err(e) => eprintln!("IPv6 loopback unavailable ({e}); use http://127.0.0.1:{port}"),
    }
    println!("Claude agents UI → http://localhost:{port}/#{token}");
    let handles: Vec<_> = servers
        .into_iter()
        .map(|srv| {
            let app = app.clone();
            thread::spawn(move || {
                for req in srv.incoming_requests() {
                    let app = app.clone();
                    thread::spawn(move || app.handle(req));
                }
            })
        })
        .collect();
    for h in handles {
        let _ = h.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validators() {
        assert!(is_uuid("b529ecfb-e29f-44be-a328-5615e157edfb"));
        assert!(!is_uuid("../../../../etc/passwd-aaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(!is_uuid("B529ECFB-E29F-44BE-A328-5615E157EDFB"));
        assert!(is_short("29659157") && !is_short("../x") && !is_short("2965915"));
    }

    #[test]
    fn token() {
        let (a, b) = (new_token(), new_token());
        assert!(a.len() == 32 && a.chars().all(|c| c.is_ascii_hexdigit()) && a != b);
        assert!(ct_eq(&a, &a.clone()) && !ct_eq(&a, &b) && !ct_eq(&a, "") && !ct_eq("", &a));
    }

    #[test]
    fn skill_listing() {
        let l = |c: &str| json!({"type":"attachment","attachment":{"type":"skill_listing","content":c}});
        let recs = [
            l("- init: Initialize CLAUDE.md\n- ponytail:ponytail: Lazy mode: small\n  continued line\n- bad name: x"),
            json!({"type":"user","message":{"content":"- fake: not a listing"}}),
            l("- init: duplicate\n- artifact-design: Design rules"),
        ];
        assert_eq!(
            Value::from(skills_of(&recs)),
            json!([{"name":"init","description":"Initialize CLAUDE.md"},
                   {"name":"ponytail:ponytail","description":"Lazy mode: small"},
                   {"name":"artifact-design","description":"Design rules"}])
        );
        assert!(skills_of(&[json!({"attachment":{"type":"skill_listing","content":42}})]).is_empty());
    }

    #[test]
    fn tag_rules() {
        assert_eq!(norm_tags(&json!([" Infra ", "infra", "wip"])), Some(vec!["infra".into(), "wip".into()]));
        assert_eq!(norm_tags(&json!([])), Some(vec![]));
        for bad in [json!(["a b"]), json!([""]), json!(["x".repeat(33)]), json!([1]), json!("infra"), json!(["a\u{7}"])] {
            assert_eq!(norm_tags(&bad), None, "{bad}");
        }
        assert!(norm_tags(&json!(["a", "b", "c", "d", "e", "f", "g", "h"])).is_some());
        assert!(norm_tags(&json!(["a", "b", "c", "d", "e", "f", "g", "h", "i"])).is_none());
    }

    #[test]
    fn tags_api() {
        let home = std::env::temp_dir().join(format!("csui-test-{}", new_token()));
        fs::create_dir_all(&home).unwrap();
        let app = App { home: home.clone(), port: 0, token: new_token(), cache: Mutex::default(), agents: Mutex::new((None, Vec::new())), tags_lock: Mutex::default() };
        let sid = "b529ecfb-e29f-44be-a328-5615e157edfb";
        assert_eq!(app.post("tags", &json!({"sessionId": "../x", "tags": ["a"]})).0, 400);
        assert_eq!(app.post("tags", &json!({"sessionId": sid, "tags": ["a b"]})).0, 400);
        assert_eq!(app.post("tags", &json!({"sessionId": sid, "tags": ["Infra", "wip"]})), (200, json!({"ok": true, "tags": ["infra", "wip"]})));
        assert_eq!(app.read_tags().unwrap(), json!({sid: ["infra", "wip"]}).as_object().unwrap().clone());
        assert_eq!(app.post("tags", &json!({"sessionId": sid, "tags": []})).0, 200);
        assert!(app.read_tags().unwrap().is_empty());
        fs::write(app.tags_path(), "{broken").unwrap();
        assert_eq!(app.post("tags", &json!({"sessionId": sid, "tags": ["a"]})).0, 500);
        assert_eq!(fs::read_to_string(app.tags_path()).unwrap(), "{broken"); // never overwritten
        // trash drops the session's tags with it
        fs::remove_file(app.tags_path()).unwrap();
        let proj = home.join("projects").join("-tmp-x");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join(format!("{sid}.jsonl")), "").unwrap();
        app.set_tags(sid, &["a".into()]).unwrap();
        *app.agents.lock().unwrap() = (Some(Instant::now()), Vec::new()); // no CLI call in the busy check
        assert!(app.trash(sid).is_ok());
        assert!(app.read_tags().unwrap().is_empty());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn text_blocks() {
        let c = json!([{"type":"text","text":"hi"},{"type":"tool_use","name":"Bash","input":{"c":1}},
                       {"type":"tool_result","content":[{"type":"text","text":"out"}]}]);
        assert_eq!(
            Value::from(parts_of(&c)),
            json!([{"k":"text","t":"hi"},{"k":"tool","t":"Bash","x":"c: 1"},{"k":"result","t":"out"}])
        );
        // strings stay raw (multi-line edits readable); long output is cut at CAP and says so
        let e = json!([{"type":"tool_use","name":"Edit","input":{"file_path":"/a","old_string":"x\ny"}},
                       {"type":"tool_result","content":"z".repeat(CAP + 5)}]);
        let p = parts_of(&e);
        assert_eq!(p[0]["x"], "file_path: /a\nold_string: x\ny");
        let r = p[1]["t"].as_str().unwrap();
        assert!(r.starts_with(&"z".repeat(CAP)) && r.ends_with(&format!("(cut at {CAP} chars)")) && !r.contains(&"z".repeat(CAP + 1)));
        assert_eq!(Value::from(parts_of(&json!("plain"))), json!([{"k":"text","t":"plain"}]));
        assert!(parts_of(&json!("  \n")).is_empty() && parts_of(&json!([{"type":"text","text":""}])).is_empty());
    }

    #[test]
    fn context_and_output_tokens() {
        let p = std::env::temp_dir().join(format!("csui-test-{}.jsonl", new_token()));
        let a = |id: &str, inp: u64, cache: u64, out: u64| {
            json!({"type":"assistant","message":{"id":id,"model":"claude-x","content":[],
                "usage":{"input_tokens":inp,"cache_read_input_tokens":cache,"cache_creation_input_tokens":1,"output_tokens":out}}})
            .to_string()
        };
        // msg_1 is split over two records repeating its usage; a synthetic reply with zero usage keeps the last context
        let syn = json!({"type":"assistant","message":{"model":"<synthetic>","content":[],"usage":{"input_tokens":0,"output_tokens":0}}});
        fs::write(&p, [a("msg_1", 10, 1000, 50), a("msg_1", 10, 1000, 50), a("msg_2", 5, 2000, 7), syn.to_string()].join("\n")).unwrap();
        let app = App { home: PathBuf::new(), port: 0, token: String::new(), cache: Mutex::default(), agents: Mutex::new((None, Vec::new())), tags_lock: Mutex::default() };
        let s = app.summarize(&p);
        assert_eq!((s["ctx"].as_u64(), s["out"].as_u64()), (Some(2006), Some(57)));
        fs::remove_file(&p).unwrap();
    }

    #[test]
    fn transcript_offsets() {
        let p = std::env::temp_dir().join(format!("csui-test-{}.jsonl", new_token()));
        let line = |t: &str| format!("{}\n", json!({"type":"user","message":{"content":t}}));
        let texts = |m: &[Value]| m.iter().map(|m| m["parts"][0]["t"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        fs::write(&p, line("a") + "{\"type\":\"attachment\"}\n" + &line("b")).unwrap();
        let (m, next, reset) = transcript(&p, 0);
        assert_eq!((texts(&m), next, reset), (vec!["a".into(), "b".into()], fs::metadata(&p).unwrap().len(), false));
        // a half-written line is not returned and not skipped
        let c = line("c");
        fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(&c.as_bytes()[..5]).unwrap();
        assert_eq!(transcript(&p, next), (vec![], next, false));
        fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(&c.as_bytes()[5..]).unwrap();
        let (m, next2, _) = transcript(&p, next);
        assert_eq!((texts(&m), next2), (vec!["c".to_owned()], next + c.len() as u64));
        // offset past the end: file was replaced, start over
        fs::write(&p, line("z")).unwrap();
        let (m, _, reset) = transcript(&p, next2);
        assert_eq!((texts(&m), reset), (vec!["z".to_owned()], true));
        fs::remove_file(&p).unwrap();
    }
}
