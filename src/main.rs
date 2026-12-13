// Sensei — a Rust UI-test runner for droidsim (apksim). Not Maestro.
//
// Authoring stays in Maestro-style YAML; execution talks to droidsim's control
// socket directly (no CLI spawn per action). Agent-first: JSON output, honest
// exit codes, per-test instance isolation, flake reporting.
//
// Usage:
//   sensei run <flow.yaml> [--apk PATH] [--instance NAME] [--repeat N]
//                          [--json OUT] [--fresh] [--timeout MS] [--shots DIR]
//   sensei suite <dir> [--apk PATH] [--repeat N] [--json OUT] [--shots DIR]
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(3);

// ---------------- socket transport ----------------
struct Sock {
    stream: UnixStream,
    buf: Vec<u8>,
    calls: u32,
    path: PathBuf,
}

impl Sock {
    fn connect(path: &Path) -> Result<Self, String> {
        let stream = UnixStream::connect(path).map_err(|e| format!("connect {}: {e}", path.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
        Ok(Sock { stream, buf: Vec::new(), calls: 0, path: path.to_path_buf() })
    }

    fn read_line(&mut self) -> Result<String, String> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                return Ok(String::from_utf8_lossy(&line[..line.len() - 1]).into_owned());
            }
            let mut chunk = [0u8; 65536];
            let n = self.stream.read(&mut chunk).map_err(|e| format!("read: {e}"))?;
            if n == 0 {
                return Err("socket closed".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn cmd(&mut self, text: &str) -> Result<Vec<u8>, String> {
        self.calls += 1;
        self.stream
            .write_all(format!("{text}\n").as_bytes())
            .map_err(|e| format!("write: {e}"))?;
        let head = self.read_line()?;
        if head.starts_with("ERR") {
            return Err(head);
        }
        let n: usize = head
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| format!("bad header: {head}"))?;
        while self.buf.len() < n {
            let mut chunk = [0u8; 65536];
            let got = self.stream.read(&mut chunk).map_err(|e| format!("read: {e}"))?;
            if got == 0 {
                break;
            }
            self.buf.extend_from_slice(&chunk[..got]);
        }
        let payload: Vec<u8> = self.buf.drain(..n.min(self.buf.len())).collect();
        Ok(payload)
    }

    fn tap(&mut self, x: i32, y: i32) -> Result<(), String> {
        self.cmd(&format!("input tap {x} {y}")).map(|_| ())
    }
    fn text(&mut self, s: &str) -> Result<(), String> {
        self.cmd(&format!("input text {s}")).map(|_| ())
    }
    fn key(&mut self, k: &str) -> Result<(), String> {
        self.cmd(&format!("input key {k}")).map(|_| ())
    }
    fn back(&mut self) -> Result<(), String> {
        self.cmd("back").map(|_| ())
    }
    fn reconnect(&mut self) -> Result<(), String> {
        let stream = UnixStream::connect(&self.path)
            .map_err(|e| format!("reconnect {}: {e}", self.path.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
        self.stream = stream;
        self.buf.clear();
        Ok(())
    }

    fn screenshot(&mut self, path: &str) -> Result<(), String> {
        // over the socket, `screenshot` returns the PNG bytes; the client writes them.
        // A busy compositor can drop the connection; retry once on a fresh one.
        let png = match self.cmd("screenshot") {
            Ok(p) => p,
            Err(first) => {
                self.reconnect()?;
                self.cmd("screenshot").map_err(|e| format!("{first}; retry: {e}"))?
            }
        };
        fs::write(path, png).map_err(|e| format!("write {path}: {e}"))
    }
    fn swipe(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, ms: u32) -> Result<(), String> {
        self.cmd(&format!("input swipe {x1} {y1} {x2} {y2} {ms}")).map(|_| ())
    }
    fn quit(&mut self) -> Result<(), String> {
        self.cmd("quit").map(|_| ())
    }
}

// ---------------- JSON (dump-views) ----------------
#[derive(Clone, Default)]
struct Node {
    text: String,
    id: String,
    bounds: Option<[i32; 4]>,
    clickable: bool,
    action: String,
    shown: bool,
    visibility: String,
}

struct Json<'a> {
    b: &'a [u8],
    i: usize,
    trace: bool,
}

impl<'a> Json<'a> {
    fn new(b: &'a [u8]) -> Self { Json { b, i: 0, trace: std::env::var("SENSEI_TRACE").is_ok() } }
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\n' | b'\r' | b'\t') {
            self.i += 1;
        }
    }
    fn string(&mut self) -> String {
        self.ws();
        if self.i >= self.b.len() || self.b[self.i] != b'"' {
            return String::new();
        }
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        while self.i < self.b.len() && self.b[self.i] != b'"' {
            if self.b[self.i] == b'\\' && self.i + 1 < self.b.len() {
                self.i += 1;
                match self.b[self.i] {
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    b'u' => {
                        if self.i + 4 < self.b.len() {
                            if let Ok(hex) = std::str::from_utf8(&self.b[self.i + 1..self.i + 5]) {
                                if let Ok(cp) = u32::from_str_radix(hex, 16) {
                                    if let Some(ch) = char::from_u32(cp) {
                                        let mut buf = [0u8; 4];
                                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                                    }
                                }
                            }
                            self.i += 4;
                        }
                    }
                    other => out.push(other),
                }
                self.i += 1;
                continue;
            }
            out.push(self.b[self.i]);
            self.i += 1;
        }
        if self.i < self.b.len() {
            self.i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn int(&mut self) -> i32 {
        self.ws();
        let start = self.i;
        if self.i < self.b.len() && (self.b[self.i] == b'-' || self.b[self.i].is_ascii_digit()) {
            self.i += 1;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() { self.i += 1 }
        }
        std::str::from_utf8(&self.b[start..self.i]).unwrap_or("0").parse().unwrap_or(0)
    }
    fn skip(&mut self) {
        self.ws();
        if self.i >= self.b.len() { return }
        match self.b[self.i] {
            b'"' => { self.string(); }
            b'{' | b'[' => {
                let open = self.b[self.i];
                let close = if open == b'{' { b'}' } else { b']' };
                let mut depth = 0i32;
                while self.i < self.b.len() {
                    match self.b[self.i] {
                        b'"' => { self.string(); continue }
                        c if c == open => depth += 1,
                        c if c == close => {
                            depth -= 1;
                            self.i += 1;
                            if depth == 0 { return }
                            continue
                        }
                        _ => {}
                    }
                    self.i += 1;
                }
            }
            _ => {
                while self.i < self.b.len()
                    && !matches!(self.b[self.i], b',' | b'}' | b']' | b' ' | b'\n')
                { self.i += 1 }
            }
        }
    }
    fn object(&mut self, out: &mut Vec<Node>) {
        let mut n = Node::default();
        self.ws();
        if self.i >= self.b.len() || self.b[self.i] != b'{' { self.skip(); return }
        self.i += 1;
        loop {
            self.ws();
            if self.i >= self.b.len() { break }
            match self.b[self.i] {
                b'}' => { self.i += 1; break }
                b',' => { self.i += 1; continue }
                b'"' => {}
                _ => { self.skip(); continue }
            }
            let key = self.string();
            if self.trace { eprintln!("  key={key:?} at {}", self.i); }
            self.ws();
            if self.i < self.b.len() && self.b[self.i] == b':' { self.i += 1 }
            match key.as_str() {
                "text" => n.text = self.string(),
                "id" => n.id = self.string(),
                "resourceId" => { let v = self.string(); if n.id.is_empty() { n.id = v } }
                "action" => n.action = self.string(),
                "visibility" => n.visibility = self.string(),
                "shown" => {
                    self.ws();
                    n.shown = self.i < self.b.len() && self.b[self.i] == b't';
                    self.skip();
                }
                "bounds" => {
                    self.ws();
                    if self.i < self.b.len() && self.b[self.i] == b'[' {
                        self.i += 1;
                        let mut arr = [0i32; 4];
                        for slot in arr.iter_mut() {
                            *slot = self.int();
                            self.ws();
                            if self.i < self.b.len() && self.b[self.i] == b',' { self.i += 1 }
                        }
                        self.ws();
                        if self.i < self.b.len() && self.b[self.i] == b']' { self.i += 1 }
                        n.bounds = Some(arr);
                    } else { self.skip() }
                }
                "clickable" => {
                    self.ws();
                    n.clickable = self.i < self.b.len() && self.b[self.i] == b't';
                    self.skip();
                }
                "children" => self.array(out),
                "windows" => self.array(out),
                "root" => self.object(out),
                _ => self.skip(),
            }
        }
        if n.visibility.is_empty() {
            n.visibility = "VISIBLE".into();
        }
        if !n.text.is_empty() || !n.id.is_empty() || n.clickable || !n.action.is_empty() {
            out.push(n);
        }
    }
    fn array(&mut self, out: &mut Vec<Node>) {
        self.ws();
        if self.i >= self.b.len() || self.b[self.i] != b'[' { self.skip(); return }
        self.i += 1;
        loop {
            self.ws();
            if self.i >= self.b.len() { return }
            match self.b[self.i] {
                b']' => { self.i += 1; return }
                b',' => { self.i += 1; continue }
                b'{' => self.object(out),
                _ => self.skip(),
            }
        }
    }
}

fn nodes_from_json(raw: &[u8]) -> Vec<Node> {
    let mut out = Vec::new();
    let mut p = Json::new(raw);
    while p.i < p.b.len() {
        match p.b[p.i] {
            b'{' => p.object(&mut out),
            b'[' => p.array(&mut out),
            _ => p.i += 1,
        }
    }
    out
}

// ---------------- screen helpers ----------------
fn dump(sock: &mut Sock) -> Result<Vec<Node>, String> {
    let raw = sock.cmd("dump-views")?;
    let text = String::from_utf8_lossy(&raw);
    let number_after = |key: &str| -> i32 {
        text.split(key).nth(1)
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).find(|s| !s.is_empty()))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let w = number_after("\"width\":");
    let h = number_after("\"height\":");
    let nodes = nodes_from_json(&raw);
    Ok(nodes.into_iter().filter(|n| {
        if n.visibility != "VISIBLE" || !n.shown {
            return false;
        }
        match n.bounds {
            // droidsim reports the full hierarchy; Maestro only sees the viewport
            Some(b) => w == 0 || h == 0 || (b[0] < w && b[1] < h && b[2] > 0 && b[3] > 0),
            None => true,
        }
    }).collect())
}

fn display_size(sock: &mut Sock) -> (i32, i32) {
    if let Ok(raw) = sock.cmd("display") {
        let text = String::from_utf8_lossy(&raw);
        let w = text.split("\"width\":").nth(1)
            .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).find(|s| !s.is_empty()))
            .and_then(|s| s.parse().ok())
            .unwrap_or(1080);
        let h = text.split("\"height\":").nth(1)
            .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).find(|s| !s.is_empty()))
            .and_then(|s| s.parse().ok())
            .unwrap_or(2400);
        (w, h)
    } else {
        (1080, 2400)
    }
}

/// Maestro matches text as a full-match regex. Sensei supports the `.*` wildcard:
/// with no wildcard the pattern must equal the whole text; with wildcards the parts
/// must appear in order, pinned to the start/end when the pattern is not open there.
fn matches_text(text: &str, pattern: &str) -> bool {
    let p = pattern.trim().trim_start_matches('^').trim_end_matches('$').to_lowercase();
    let t = text.to_lowercase();
    if !p.contains(".*") {
        return t == p;
    }
    let starts_wild = p.starts_with(".*");
    let ends_wild = p.ends_with(".*");
    let parts: Vec<&str> = p.split(".*").filter(|x| !x.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }
    let mut idx = 0usize;
    let mut pos = 0usize;
    if !starts_wild {
        let first = parts[0];
        if !t.starts_with(first) {
            return false;
        }
        pos = first.len();
        idx = 1;
    }
    let tail_pinned = !ends_wild;
    let middle_end = if tail_pinned { t.len() } else { t.len() };
    for (i, part) in parts.iter().enumerate().skip(idx) {
        if tail_pinned && i == parts.len() - 1 {
            return t[pos..].ends_with(part);
        }
        match t[pos..middle_end].find(part) {
            Some(k) => pos += k + part.len(),
            None => return false,
        }
    }
    true
}

fn find_nodes(nodes: &[Node], spec: &Spec) -> Vec<usize> {
    nodes.iter().enumerate()
        .filter(|(_, n)| match spec {
            Spec::Text(p) => !n.text.is_empty() && matches_text(&n.text, p),
            Spec::Id(id) => !n.id.is_empty() && (n.id == *id || n.id.ends_with(&format!("/{id}"))),
        })
        .map(|(i, _)| i)
        .collect()
}

#[derive(Clone)]
enum Spec {
    Text(String),
    Id(String),
}

impl Spec {
    fn describe(&self) -> String {
        match self {
            Spec::Text(t) => format!("text {t:?}"),
            Spec::Id(i) => format!("id {i:?}"),
        }
    }
}

fn wait_for(sock: &mut Sock, spec: &Spec, timeout_ms: u64, present: bool) -> Result<u64, String> {
    let start = Instant::now();
    loop {
        let nodes = dump(sock)?;
        let found = !find_nodes(&nodes, spec).is_empty();
        if found == present {
            return Ok(start.elapsed().as_millis() as u64);
        }
        if start.elapsed().as_millis() as u64 > timeout_ms {
            let seen: Vec<String> = nodes.iter().filter(|n| !n.text.is_empty())
                .take(8).map(|n| n.text.clone()).collect();
            return Err(format!("{} {} after {timeout_ms} ms; screen={seen:?}",
                               spec.describe(), if present { "not found" } else { "still visible" }));
        }
        std::thread::sleep(POLL);
    }
}

// ---------------- flow model ----------------
#[derive(Default)]
struct Flow {
    app_id: String,
    steps: Vec<Step>,
}

#[derive(Default, Clone)]
struct Step {
    cmd: String,
    arg: String,
    nested: HashMap<String, String>,
}

impl Step {
    fn spec(&self) -> Result<Spec, String> {
        if let Some(id) = self.nested.get("id") {
            return Ok(Spec::Id(id.clone()));
        }
        if let Some(t) = self.nested.get("text") {
            return Ok(Spec::Text(t.clone()));
        }
        if self.arg.is_empty() {
            return Err(format!("{} needs a selector", self.cmd));
        }
        Ok(Spec::Text(self.arg.clone()))
    }
    fn timeout_ms(&self, default_ms: u64) -> u64 {
        self.nested.get("timeout").and_then(|v| v.parse().ok()).unwrap_or(default_ms)
    }
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn parse_flow(text: &str) -> Flow {
    let mut flow = Flow::default();
    let mut in_steps = false;
    let mut cur: Option<Step> = None;
    for raw in text.lines() {
        let line = raw.trim_end();
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') { continue }
        if t == "---" { in_steps = true; continue }
        if !in_steps {
            if let Some(v) = t.strip_prefix("appId:") {
                flow.app_id = unquote(v);
            }
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if indented {
            if let Some((k, v)) = t.split_once(':') {
                if let Some(step) = cur.as_mut() {
                    step.nested.insert(k.trim().to_string(), unquote(v));
                }
            }
            continue;
        }
        if let Some(body) = t.strip_prefix("- ") {
            if let Some(step) = cur.take() { flow.steps.push(step) }
            let mut step = Step::default();
            match body.split_once(':') {
                Some((k, v)) => {
                    step.cmd = k.trim().to_string();
                    step.arg = unquote(v);
                }
                None => step.cmd = body.trim().to_string(),
            }
            cur = Some(step);
        }
    }
    if let Some(step) = cur.take() { flow.steps.push(step) }
    flow
}

// ---------------- app lifecycle ----------------
fn socket_path(instance: &str) -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| ".".into());
    Path::new(&home).join(".apksim/run").join(instance).join("control.sock")
}

fn alive(instance: &str) -> bool {
    let path = socket_path(instance);
    if !path.exists() { return false }
    match Sock::connect(&path) {
        Ok(mut s) => dump(&mut s).is_ok(),   // ping lies; a real dump proves it
        Err(_) => false,
    }
}

fn start_app(instance: &str, apk: &str, fresh: bool) -> Result<f64, String> {
    if fresh && alive(instance) {
        if let Ok(mut s) = Sock::connect(&socket_path(instance)) {
            let _ = s.quit();
        }
        let t = Instant::now();
        while t.elapsed().as_secs() < 15 && alive(instance) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    if alive(instance) { return Ok(0.0) }
    let t0 = Instant::now();
    let mut cmd = Command::new("android");
    cmd.args(["apksim", "--", apk, "--headless", "--instance", instance,
              "--timeout", "1800"]);
    if fresh { cmd.arg("--fresh"); }
    cmd.env("ANDROID_CLI_APKSIM", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn().map_err(|e| format!("spawn app: {e}"))?;
    while t0.elapsed().as_secs() < 90 {
        if alive(instance) { return Ok(t0.elapsed().as_millis() as f64) }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("instance {instance} did not become ready in 90 s"))
}

// ---------------- step execution ----------------
struct Runner {
    sock: Sock,
    shots: Option<PathBuf>,
    calls: u32,
}

impl Runner {
    fn point_from(&mut self, spec: &str) -> (i32, i32) {
        let (w, h) = display_size(&mut self.sock);
        match spec.split_once(',') {
            Some((xs, ys)) => {
                let x = xs.trim();
                let y = ys.trim();
                let px = if let Some(p) = x.strip_suffix('%') {
                    (w as f64 * p.trim().parse::<f64>().unwrap_or(50.0) / 100.0) as i32
                } else { x.parse().unwrap_or(w / 2) };
                let py = if let Some(p) = y.strip_suffix('%') {
                    (h as f64 * p.trim().parse::<f64>().unwrap_or(50.0) / 100.0) as i32
                } else { y.parse().unwrap_or(h / 2) };
                (px, py)
            }
            None => (w / 2, h / 2),
        }
    }

    fn step(&mut self, n: usize, s: &Step, default_timeout: u64) -> Result<String, String> {
        match s.cmd.as_str() {
            "launchApp" | "stopApp" | "killApp" => Ok("lifecycle handled by sensei".into()),
            "assertVisible" | "assertNotVisible" => {
                let spec = s.spec()?;
                let present = s.cmd == "assertVisible";
                let ms = wait_for(&mut self.sock, &spec, s.timeout_ms(default_timeout), present)?;
                let nodes = dump(&mut self.sock)?;
                let bounds = find_nodes(&nodes, &spec).first()
                    .and_then(|i| nodes[*i].bounds);
                Ok(format!("{} in {ms} ms bounds={bounds:?}",
                           if present { "found" } else { "absent" }))
            }
            "extendedWaitUntil" => {
                let visible = s.nested.get("visible").cloned()
                    .or_else(|| s.nested.get("notVisible").map(|v| format!("!{v}")));
                match visible {
                    Some(v) if v.starts_with('!') => {
                        let spec = Spec::Text(v[1..].to_string());
                        let ms = wait_for(&mut self.sock, &spec, s.timeout_ms(default_timeout), false)?;
                        Ok(format!("absent in {ms} ms"))
                    }
                    Some(v) => {
                        let spec = Spec::Text(v);
                        let ms = wait_for(&mut self.sock, &spec, s.timeout_ms(default_timeout), true)?;
                        Ok(format!("visible in {ms} ms"))
                    }
                    None => Err("extendedWaitUntil needs visible/notVisible".into()),
                }
            }
            "tapOn" | "longPressOn" | "doubleTapOn" => {
                let spec = s.spec()?;
                let t0 = Instant::now();
                loop {
                    let nodes = dump(&mut self.sock)?;
                    let hits = find_nodes(&nodes, &spec);
                    if let Some(i) = hits.first() {
                        let node = &nodes[*i];
                        let b = node.bounds.ok_or("node has no bounds")?;
                        let (x, y) = ((b[0] + b[2]) / 2, (b[1] + b[3]) / 2);
                        if s.cmd == "longPressOn" {
                            self.sock.cmd(&format!("input down {x} {y}"))?;
                            std::thread::sleep(Duration::from_millis(800));
                            self.sock.cmd(&format!("input up {x} {y}"))?;
                        } else {
                            self.sock.tap(x, y)?;
                            if s.cmd == "doubleTapOn" {
                                std::thread::sleep(Duration::from_millis(80));
                                self.sock.tap(x, y)?;
                            }
                        }
                        let label = if node.text.is_empty() { node.id.clone() } else { node.text.clone() };
                        return Ok(format!("tapped {label:?} at ({x},{y})"));
                    }
                    if t0.elapsed().as_millis() as u64 > s.timeout_ms(default_timeout) {
                        return Err(format!("{} not found", spec.describe()));
                    }
                    std::thread::sleep(POLL);
                }
            }
            "inputText" => {
                self.sock.text(&s.arg)?;
                Ok(format!("typed {:?}", s.arg))
            }
            "eraseText" => {
                let count: usize = s.arg.parse().unwrap_or(20);
                for _ in 0..count { self.sock.key("DEL")? }
                Ok(format!("erased up to {count}"))
            }
            "pressKey" | "key" => {
                let k = if s.arg.is_empty() { s.nested.get("key").cloned().unwrap_or_default() } else { s.arg.clone() };
                self.sock.key(&k)?;
                Ok(format!("key {k}"))
            }
            "back" => { self.sock.back()?; Ok("back".into()) }
            "swipe" => {
                let start = s.nested.get("start").cloned().unwrap_or_else(|| "50%,75%".into());
                let end = s.nested.get("end").cloned().unwrap_or_else(|| "50%,25%".into());
                let ms: u32 = s.nested.get("duration").and_then(|v| v.parse().ok()).unwrap_or(400);
                let (x1, y1) = self.point_from(&start);
                let (x2, y2) = self.point_from(&end);
                self.sock.swipe(x1, y1, x2, y2, ms)?;
                Ok(format!("swiped ({x1},{y1})->({x2},{y2}) {ms} ms"))
            }
            "scroll" | "scrollUntilVisible" => {
                let target = s.nested.get("element").cloned()
                    .or_else(|| s.nested.get("text").cloned());
                let spec = match &target {
                    Some(t) => Spec::Text(t.clone()),
                    None => s.spec()?,
                };
                let (w, h) = display_size(&mut self.sock);
                let x = w / 2;
                let (y1, y2) = (h * 7 / 10, h * 3 / 10);
                for attempt in 0..8 {
                    let nodes = dump(&mut self.sock)?;
                    if !find_nodes(&nodes, &spec).is_empty() {
                        return Ok(format!("visible after {attempt} scrolls"));
                    }
                    self.sock.swipe(x, y1, x, y2, 350)?;
                    std::thread::sleep(Duration::from_millis(60));
                }
                Err(format!("{} never became visible", spec.describe()))
            }
            "waitForAnimationToEnd" => {
                let mut prev: Vec<(String, String)> = Vec::new();
                let mut stable = 0;
                let start = Instant::now();
                while stable < 2 && start.elapsed().as_secs() < 20 {
                    let nodes = dump(&mut self.sock)?;
                    let cur: Vec<(String, String)> =
                        nodes.iter().map(|n| (n.text.clone(), n.id.clone())).collect();
                    stable = if cur == prev { stable + 1 } else { 1 };
                    prev = cur;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok("stable".into())
            }
            "takeScreenshot" => {
                let name = if s.arg.is_empty() { format!("shot-{n}") } else { s.arg.clone() };
                let dir = self.shots.clone().unwrap_or_else(|| PathBuf::from("."));
                fs::create_dir_all(&dir).ok();
                let path = dir.join(format!("{name}.png"));
                match self.sock.screenshot(path.to_string_lossy().as_ref()) {
                    Ok(()) => Ok(path.display().to_string()),
                    Err(e) => Ok(format!("WARN screenshot skipped: {e}")),
                }
            }
            other => Err(format!("command '{other}' is not supported by Sensei")),
        }
    }
}

// ---------------- results ----------------
#[derive(Default)]
struct StepResult {
    n: usize,
    cmd: String,
    ms: f64,
    ok: bool,
    detail: String,
}

struct FlowResult {
    flow: String,
    status: String,
    steps: Vec<StepResult>,
    total_ms: f64,
    launch_ms: f64,
    calls: u32,
    failure: Option<String>,
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', " ")
}

impl FlowResult {
    fn to_json(&self) -> String {
        let steps: Vec<String> = self.steps.iter().map(|s| {
            format!("{{\"n\":{},\"cmd\":\"{}\",\"ms\":{:.0},\"ok\":{},\"detail\":\"{}\"}}",
                    s.n, json_escape(&s.cmd), s.ms, s.ok, json_escape(&s.detail))
        }).collect();
        format!("{{\"flow\":\"{}\",\"status\":\"{}\",\"total_ms\":{:.0},\"launch_ms\":{:.0},\"calls\":{},\"failure\":{},\"steps\":[{}]}}",
                json_escape(&self.flow), self.status, self.total_ms, self.launch_ms, self.calls,
                self.failure.as_ref().map(|f| format!("\"{}\"", json_escape(f))).unwrap_or_else(|| "null".into()),
                steps.join(","))
    }
}

fn run_flow(path: &Path, apk: &str, instance: &str, fresh: bool,
            default_timeout: u64, shots: Option<PathBuf>, quiet: bool,
            record: Option<PathBuf>, t_suite: Instant) -> FlowResult {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            return FlowResult { flow: path.display().to_string(), status: "ERROR".into(),
                                steps: Vec::new(), total_ms: 0.0, launch_ms: 0.0, calls: 0,
                                failure: Some(format!("read: {e}")) }
        }
    };
    let flow = parse_flow(&text);
    let t_all = Instant::now();
    let mut result = FlowResult { flow: path.file_name().unwrap_or_default().to_string_lossy().into(),
                                  status: "PASS".into(), steps: Vec::new(), total_ms: 0.0,
                                  launch_ms: 0.0, calls: 0, failure: None };

    let launch_ms = match start_app(instance, apk, fresh) {
        Ok(ms) => ms,
        Err(e) => {
            result.status = "ERROR".into();
            result.failure = Some(e);
            result.total_ms = t_all.elapsed().as_millis() as f64;
            return result;
        }
    };
    result.launch_ms = launch_ms;

    let sock = match Sock::connect(&socket_path(instance)) {
        Ok(s) => s,
        Err(e) => {
            result.status = "ERROR".into();
            result.failure = Some(e);
            result.total_ms = t_all.elapsed().as_millis() as f64;
            return result;
        }
    };
    let mut runner = Runner { sock, shots, calls: 0 };

    for (i, step) in flow.steps.iter().enumerate() {
        let t0 = Instant::now();
        let outcome = runner.step(i + 1, step, default_timeout);
        let ms = t0.elapsed().as_millis() as f64;
        match outcome {
            Ok(detail) => {
                if !quiet {
                    println!("   {:>2} ok  {:<22} {:>7.0} ms  {}", i + 1, step.cmd, ms, detail);
                }
                if let Some(dir) = &record {
                    let name = format!("{}-{:02}.png", sanitize(&result.flow), i + 1);
                    let path = dir.join(&name);
                    if runner.sock.screenshot(path.to_string_lossy().as_ref()).is_ok() {
                        let line = format!(
                            "{{\"t\":{},\"file\":\"{}\",\"flow\":\"{}\",\"step\":{},\"cmd\":\"{}\"}}\n",
                            t_suite.elapsed().as_millis(), name, json_escape(&result.flow),
                            i + 1, json_escape(&step.cmd));
                        use std::io::Write as _;
                        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true)
                            .open(dir.join("frames.jsonl")) {
                            let _ = f.write_all(line.as_bytes());
                        }
                    }
                }
                result.steps.push(StepResult { n: i + 1, cmd: step.cmd.clone(), ms, ok: true, detail });
            }
            Err(e) => {
                result.steps.push(StepResult { n: i + 1, cmd: step.cmd.clone(), ms, ok: false, detail: e.clone() });
                result.status = "FAIL".into();
                result.failure = Some(format!("step {} {}: {e}", i + 1, step.cmd));
                if !quiet {
                    println!("   {:>2} ERR {:<22} {:>7.0} ms  {}", i + 1, step.cmd, ms, e);
                }
                break;
            }
        }
    }
    result.total_ms = t_all.elapsed().as_millis() as f64;
    result.calls = runner.sock.calls;
    result
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1).cloned())
}

fn sanitize(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect()
}

fn debug_dump(instance: &str) {
    let path = socket_path(instance);
    let mut sock = match Sock::connect(&path) {
        Ok(s) => s,
        Err(e) => { eprintln!("connect: {e}"); std::process::exit(2) }
    };
    let raw = match sock.cmd("dump-views") {
        Ok(r) => r,
        Err(e) => { eprintln!("dump: {e}"); std::process::exit(2) }
    };
    println!("payload bytes: {}", raw.len());
    let nodes = nodes_from_json(&raw);
    println!("nodes: {}", nodes.len());
    for n in nodes.iter().take(12) {
        println!("  text={:?} id={:?} bounds={:?}", n.text, n.id, n.bounds);
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() == 3 && args[1] == "dump" {
        debug_dump(&args[2]);
        return;
    }
    if args.len() < 3 {
        eprintln!("usage: sensei run <flow.yaml> | sensei suite <dir>  [--apk PATH] [--instance NAME]");
        eprintln!("       [--repeat N] [--json OUT] [--fresh] [--timeout MS] [--shots DIR]");
        std::process::exit(2);
    }
    let mode = args[1].as_str();
    let target = PathBuf::from(&args[2]);
    let apk = arg_value(&args, "--apk")
        .or_else(|| env::var("SENSEI_APK").ok())
        .unwrap_or_else(|| {
            eprintln!("sensei: --apk or SENSEI_APK is required");
            std::process::exit(2);
        });
    let repeat: usize = arg_value(&args, "--repeat").and_then(|v| v.parse().ok()).unwrap_or(1);
    let timeout: u64 = arg_value(&args, "--timeout").and_then(|v| v.parse().ok()).unwrap_or(15000);
    let shots = arg_value(&args, "--shots").map(PathBuf::from);
    let record = arg_value(&args, "--record").map(PathBuf::from);
    if let Some(dir) = &record {
        fs::create_dir_all(dir).ok();
        let _ = fs::remove_file(dir.join("frames.jsonl"));
    }
    let fresh = args.iter().any(|a| a == "--fresh");
    let json_out = arg_value(&args, "--json");

    let mut flows: Vec<(PathBuf, String)> = Vec::new();
    if mode == "run" {
        let inst = arg_value(&args, "--instance")
            .unwrap_or_else(|| format!("sensei-{}", sanitize(target.file_stem().unwrap_or_default().to_string_lossy().as_ref())));
        flows.push((target.clone(), inst));
    } else if mode == "suite" {
        let mut entries: Vec<PathBuf> = fs::read_dir(&target).map(|rd| {
            rd.filter_map(|e| e.ok()).map(|e| e.path())
                .filter(|p| p.extension().map(|x| x == "yaml" || x == "yml").unwrap_or(false))
                .collect()
        }).unwrap_or_else(|e| { eprintln!("sensei: {e}"); std::process::exit(2) });
        entries.sort();
        for p in entries {
            let inst = format!("sensei-{}", sanitize(p.file_stem().unwrap_or_default().to_string_lossy().as_ref()));
            flows.push((p, inst));
        }
    } else {
        eprintln!("sensei: unknown mode {mode}");
        std::process::exit(2);
    }

    let mut results: Vec<FlowResult> = Vec::new();
    let suite_start = Instant::now();
    for (path, instance) in &flows {
        println!("== {} (instance {})", path.file_name().unwrap_or_default().to_string_lossy(), instance);
        let mut passes = 0;
        for run in 0..repeat {
            if repeat > 1 { println!(" -- run {}/{}", run + 1, repeat) }
            let r = run_flow(path, &apk, instance, fresh, timeout, shots.clone(), repeat > 1, record.clone(), suite_start);
            if r.status == "PASS" { passes += 1 }
            if repeat > 1 {
                println!("    {} {:.0} ms{}", r.status, r.total_ms,
                         r.failure.as_ref().map(|f| format!("  ({f})")).unwrap_or_default());
            }
            if run + 1 == repeat {
                let mut final_r = r;
                if repeat > 1 {
                    final_r.status = if passes == repeat { "PASS".into() } else { "FLAKY".into() };
                    final_r.failure = if passes == repeat { None } else {
                        Some(format!("{passes}/{repeat} runs passed")) };
                    println!("    flake: {}/{} passed", passes, repeat);
                }
                println!("{} {} {:.0} ms ({} steps, {} calls)",
                         final_r.status, final_r.flow, final_r.total_ms,
                         final_r.steps.len(), final_r.calls);
                results.push(final_r);
            }
        }
    }

    let total: f64 = results.iter().map(|r| r.total_ms).sum();
    let passed = results.iter().filter(|r| r.status == "PASS").count();
    println!("\n== sensei suite: {passed}/{} flows passed, {:.1} s total (wall {:.1} s)",
             results.len(), total / 1000.0, suite_start.elapsed().as_millis() as f64 / 1000.0);

    if let Some(out) = json_out {
        let body = format!("{{\"flows\":[{}],\"passed\":{},\"total\":{},\"total_ms\":{:.0}}}",
                           results.iter().map(|r| r.to_json()).collect::<Vec<_>>().join(","),
                           passed, results.len(), total);
        if let Err(e) = fs::write(&out, body) {
            eprintln!("sensei: write {out}: {e}");
        }
    }

    let failed = results.iter().any(|r| r.status != "PASS");
    std::process::exit(if failed { 1 } else { 0 });
}