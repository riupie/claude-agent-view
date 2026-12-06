//! Kanban web UI for Claude Code sessions.
//!
//! Usage: claude-sessions-ui [port]   (default 8765, loopback only)
//! Live state: `claude agents --json --all`; history: ~/.claude/projects/*/*.jsonl.
//! Actions shell out to the claude CLI (--bg, stop, rm). Trash = move transcript to
//! ~/.claude/session-trash/<project>/ (restore by moving back).

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server};

static PAGE: &str = include_str!("index.html");
/// Model aliases accepted from the UI ("" = CLI default); keep in sync with the <select> in index.html.
const MODELS: [&str; 5] = ["", "fable", "opus", "sonnet", "haiku"];
/// Effort (thinking) levels accepted from the UI ("" = CLI default); keep in sync with index.html.
const EFFORTS: [&str; 6] = ["", "low", "medium", "high", "xhigh", "max"];

struct App {
    home: PathBuf,
    port: u16,
    cache: Mutex<HashMap<PathBuf, (SystemTime, Value)>>,
    agents: Mutex<(Option<Instant>, Vec<Value>)>,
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

fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| match b["type"].as_str()? {
                "text" => b["text"].as_str().map(str::to_owned),
                "tool_use" => Some(format!("⏺ {} {}", b["name"].as_str().unwrap_or(""), trunc(&b["input"].to_string(), 300))),
                "tool_result" => Some(format!("  ⎿ {}", trunc(&text_of(&b["content"]), 500))),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn records(path: &Path) -> Vec<Value> {
    let bytes = fs::read(path).unwrap_or_default();
    String::from_utf8_lossy(&bytes).lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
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
        let (mut title, mut first, mut cwd, mut msgs, mut tokens) = (String::new(), String::new(), String::new(), 0u64, 0u64);
        let (mut model, mut effort) = (String::new(), String::new());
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
            let u = &m["usage"];
            tokens += ["input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"]
                .iter()
                .map(|k| u[k].as_u64().unwrap_or(0))
                .sum::<u64>();
        }
        let s = json!({
            "sessionId": path.file_stem().and_then(|s| s.to_str()).unwrap_or(""),
            "project": path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()).unwrap_or(""),
            "title": title, "first": first, "cwd": cwd, "msgs": msgs, "tokens": tokens, "model": model, "effort": effort,
            "mtime": secs(mtime), "size": meta.len(),
        });
        self.cache.lock().unwrap().insert(path.to_owned(), (mtime, s.clone()));
        s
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

    fn job_detail(&self, short: &str) -> String {
        // shortcut: reads the CLI's internal job state for the one-line status; drop if `agents --json` adds it
        fs::read(self.home.join("jobs").join(short).join("state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["detail"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    fn sessions(&self) -> Vec<Value> {
        let mut rows: HashMap<String, Map<String, Value>> = HashMap::new();
        for dir in self.project_dirs() {
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "jsonl") {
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
            if let Some(id) = a["id"].as_str().filter(|s| !s.is_empty()) {
                r.insert("detail".into(), json!(self.job_detail(id)));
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
        self.agents.lock().unwrap().0 = None; // force refresh
        // shortcut: on timeout the child is left running, not killed; fine for --bg/stop/rm which return fast
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Ok(o)) => {
                let out = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
                (o.status.success(), out.trim().to_owned())
            }
            Ok(Err(e)) => (false, e.to_string()),
            Err(_) => (false, "timed out after 60s".into()),
        }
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
                let cwd = self
                    .session_path(&sid)
                    .and_then(|p| self.summarize(&p)["cwd"].as_str().map(str::to_owned))
                    .filter(|c| self.known_cwds().contains(c));
                bg.extend(["--resume".into(), sid, "--".into(), prompt]);
                self.cli(bg, cwd)
            }
            "stop" | "rm" => {
                if !is_short(&short) {
                    return bad("background id required");
                }
                self.cli(vec![act.into(), short], None)
            }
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
        // blocks DNS-rebinding (Host); POSTs also need a custom header, which forces a CORS preflight we never allow
        let (host, csui, method) = (hdr("Host"), hdr("X-CSUI"), req.method().clone());
        let p = self.port;
        let (code, body, ctype) = if ![format!("127.0.0.1:{p}"), format!("localhost:{p}"), format!("[::1]:{p}")].contains(&host) {
            (403, json!({"error": "bad host"}).to_string(), "application/json")
        } else {
            let url = req.url().to_owned();
            let (path, query) = url.split_once('?').unwrap_or((&url, ""));
            match (method, path) {
                (Method::Get, "/") => (200, PAGE.to_owned(), "text/html; charset=utf-8"),
                (Method::Get, "/api/sessions") => (200, Value::from(self.sessions()).to_string(), "application/json"),
                (Method::Get, "/api/session") => {
                    let id = query.split('&').find_map(|kv| kv.strip_prefix("id=")).unwrap_or("");
                    let msgs: Vec<Value> = self
                        .session_path(id)
                        .map(|p| {
                            records(&p)
                                .iter()
                                .filter(|r| is_main_msg(r))
                                .filter_map(|r| {
                                    let t = text_of(&r["message"]["content"]);
                                    (!t.trim().is_empty()).then(|| json!({"role": r["type"], "ts": r["timestamp"], "text": t}))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    (200, Value::from(msgs).to_string(), "application/json")
                }
                (Method::Post, p) if p.starts_with("/api/") => {
                    if csui != "1" {
                        (403, json!({"error": "missing header"}).to_string(), "application/json")
                    } else {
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
                }
                _ => (404, json!({"error": "not found"}).to_string(), "application/json"),
            }
        };
        let h = Header::from_bytes("Content-Type", ctype).unwrap();
        let _ = req.respond(Response::from_string(body).with_status_code(code).with_header(h));
    }
}

fn main() {
    let port: u16 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(8765);
    let home = PathBuf::from(std::env::var("HOME").expect("HOME not set")).join(".claude");
    let app = Arc::new(App { home, port, cache: Mutex::default(), agents: Mutex::new((None, Vec::new())) });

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
    println!("Claude agents UI → http://localhost:{port}");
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
    fn text_blocks() {
        let c = json!([{"type":"text","text":"hi"},{"type":"tool_use","name":"Bash","input":{"c":1}},
                       {"type":"tool_result","content":[{"type":"text","text":"out"}]}]);
        assert_eq!(text_of(&c), "hi\n⏺ Bash {\"c\":1}\n  ⎿ out");
        assert_eq!(text_of(&json!("plain")), "plain");
    }
}
