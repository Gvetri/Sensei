// Sensei — a Rust UI-test runner for droidsim (apksim). Not Maestro.
//
// Maestro-style YAML in, droidsim's control socket out: no instrumentation,
// no emulator, no CLI spawn per action.
//
// Usage:
//   sensei run <flow.yaml> [--apk PATH] [--instance NAME] [--repeat N]
//                          [--json OUT] [--fresh] [--timeout MS] [--shots DIR]
//                          [--record DIR] [--env KEY=VALUE ...]
//   sensei suite <dir> ...same flags...
//   sensei dump <instance>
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
        let stream =
            UnixStream::connect(path).map_err(|e| format!("connect {}: {e}", path.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
        Ok(Sock {
            stream,
            buf: Vec::new(),
            calls: 0,
            path: path.to_path_buf(),
        })
    }

    fn read_line(&mut self) -> Result<String, String> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                return Ok(String::from_utf8_lossy(&line[..line.len() - 1]).into_owned());
            }
            let mut chunk = [0u8; 65536];
            let n = self
                .stream
                .read(&mut chunk)
                .map_err(|e| format!("read: {e}"))?;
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
            let got = self
                .stream
                .read(&mut chunk)
                .map_err(|e| format!("read: {e}"))?;
            if got == 0 {
                break;
            }
            self.buf.extend_from_slice(&chunk[..got]);
        }
        Ok(self.buf.drain(..n.min(self.buf.len())).collect())
    }

    fn reconnect(&mut self) -> Result<(), String> {
        let stream = UnixStream::connect(&self.path)
            .map_err(|e| format!("reconnect {}: {e}", self.path.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
        self.stream = stream;
        self.buf.clear();
        Ok(())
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
    fn swipe(&mut self, x1: i32, y1: i32, x2: i32, y2: i32, ms: u32) -> Result<(), String> {
        // droidsim's `input swipe` emits no intermediate move events, so Compose never sees a
        // drag: pull-to-refresh and list scrolling both ignore it. Emit the gesture by hand, with
        // a step cadence that matches what a real finger produces (~70 ms per move); a finer
        // cadence is swallowed by the nested-scroll chain.
        let steps = ((ms as i64 / 70).clamp(6, 16)) as i32;
        let gap = (ms / steps as u32).max(20);
        self.cmd(&format!("input down {x1} {y1}"))?;
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let x = x1 + ((x2 - x1) as f64 * t) as i32;
            let y = y1 + ((y2 - y1) as f64 * t) as i32;
            std::thread::sleep(Duration::from_millis(gap as u64));
            self.cmd(&format!("input move {x} {y}"))?;
        }
        self.cmd(&format!("input up {x2} {y2}")).map(|_| ())
    }
    fn quit(&mut self) -> Result<(), String> {
        self.cmd("quit").map(|_| ())
    }

    fn screenshot(&mut self, path: &str) -> Result<(), String> {
        let png = match self.cmd("screenshot") {
            Ok(p) => p,
            Err(first) => {
                self.reconnect()?;
                self.cmd("screenshot")
                    .map_err(|e| format!("{first}; retry: {e}"))?
            }
        };
        fs::write(path, png).map_err(|e| format!("write {path}: {e}"))
    }
}

// ---------------- JSON (dump-views) ----------------
#[derive(Clone, Default)]
struct Node {
    text: String,
    desc: String,
    id: String,
    class: String,
    bounds: Option<[i32; 4]>,
    clickable: bool,
    enabled: bool,
    focused: bool,
    shown: bool,
    visibility: String,
    /// Index of the window this node belongs to; higher means further to the front.
    window: usize,
}

struct Json<'a> {
    b: &'a [u8],
    i: usize,
    trace: bool,
}

impl<'a> Json<'a> {
    fn new(b: &'a [u8]) -> Self {
        Json {
            b,
            i: 0,
            trace: env::var("SENSEI_TRACE").is_ok(),
        }
    }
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
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
        }
        std::str::from_utf8(&self.b[start..self.i])
            .unwrap_or("0")
            .parse()
            .unwrap_or(0)
    }
    fn skip(&mut self) {
        self.ws();
        if self.i >= self.b.len() {
            return;
        }
        match self.b[self.i] {
            b'"' => {
                self.string();
            }
            b'{' | b'[' => {
                let open = self.b[self.i];
                let close = if open == b'{' { b'}' } else { b']' };
                let mut depth = 0i32;
                while self.i < self.b.len() {
                    match self.b[self.i] {
                        b'"' => {
                            self.string();
                            continue;
                        }
                        c if c == open => depth += 1,
                        c if c == close => {
                            depth -= 1;
                            self.i += 1;
                            if depth == 0 {
                                return;
                            }
                            continue;
                        }
                        _ => {}
                    }
                    self.i += 1;
                }
            }
            _ => {
                while self.i < self.b.len()
                    && !matches!(self.b[self.i], b',' | b'}' | b']' | b' ' | b'\n')
                {
                    self.i += 1;
                }
            }
        }
    }
    fn object(&mut self, out: &mut Vec<Node>) {
        let child_start = out.len();
        let mut n = Node {
            shown: true,
            enabled: true,
            ..Default::default()
        };
        self.ws();
        if self.i >= self.b.len() || self.b[self.i] != b'{' {
            self.skip();
            return;
        }
        self.i += 1;
        loop {
            self.ws();
            if self.i >= self.b.len() {
                break;
            }
            match self.b[self.i] {
                b'}' => {
                    self.i += 1;
                    break;
                }
                b',' => {
                    self.i += 1;
                    continue;
                }
                b'"' => {}
                _ => {
                    self.skip();
                    continue;
                }
            }
            let key = self.string();
            if self.trace {
                eprintln!("  key={key:?} at {}", self.i);
            }
            self.ws();
            if self.i < self.b.len() && self.b[self.i] == b':' {
                self.i += 1;
            }
            match key.as_str() {
                "text" => n.text = self.string(),
                "class" => n.class = self.string(),
                "desc" => n.desc = self.string(),
                "id" => n.id = self.string(),
                "resourceId" => {
                    let v = self.string();
                    if n.id.is_empty() {
                        n.id = v;
                    }
                }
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
                            if self.i < self.b.len() && self.b[self.i] == b',' {
                                self.i += 1;
                            }
                        }
                        self.ws();
                        if self.i < self.b.len() && self.b[self.i] == b']' {
                            self.i += 1;
                        }
                        n.bounds = Some(arr);
                    } else {
                        self.skip()
                    }
                }
                "clickable" => {
                    self.ws();
                    n.clickable = self.i < self.b.len() && self.b[self.i] == b't';
                    self.skip();
                }
                "enabled" => {
                    self.ws();
                    n.enabled = self.i < self.b.len() && self.b[self.i] == b't';
                    self.skip();
                }
                "focused" => {
                    self.ws();
                    n.focused = self.i < self.b.len() && self.b[self.i] == b't';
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
        if !n.enabled {
            for child in &mut out[child_start..] {
                child.enabled = false;
            }
        }
        if !n.text.is_empty() || !n.id.is_empty() || n.clickable {
            out.push(n);
        }
    }
    fn array(&mut self, out: &mut Vec<Node>) {
        self.ws();
        if self.i >= self.b.len() || self.b[self.i] != b'[' {
            self.skip();
            return;
        }
        self.i += 1;
        loop {
            self.ws();
            if self.i >= self.b.len() {
                return;
            }
            match self.b[self.i] {
                b']' => {
                    self.i += 1;
                    return;
                }
                b',' => {
                    self.i += 1;
                    continue;
                }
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
/// Collect nodes grouped by window so a match can prefer the front-most window.
///
/// A pop-up that is animating out still reports its nodes for a few frames; without the window
/// order a selector picks the dying pop-up instead of the dialog that replaced it.
fn nodes_with_windows(raw: &[u8]) -> Vec<Node> {
    let text = String::from_utf8_lossy(raw);
    let Some(key) = text.find("\"windows\"") else {
        return nodes_from_json(raw);
    };
    let mut i = key + "\"windows\"".len();
    while i < raw.len() && raw[i] != b'[' {
        i += 1;
    }
    i += 1;
    let mut out: Vec<Node> = Vec::new();
    let mut window_index = 0usize;
    loop {
        while i < raw.len() && matches!(raw[i], b' ' | b'\n' | b'\r' | b'\t' | b',') {
            i += 1;
        }
        if i >= raw.len() || raw[i] != b'{' {
            break;
        }
        let start = i;
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        while i < raw.len() {
            let c = raw[i];
            if in_string {
                if escaped {
                    escaped = false;
                } else if c == b'\\' {
                    escaped = true;
                } else if c == b'"' {
                    in_string = false;
                }
            } else {
                match c {
                    b'"' => in_string = true,
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        let mut nodes = nodes_from_json(&raw[start..i]);
        for node in nodes.iter_mut() {
            node.window = window_index;
        }
        out.extend(nodes);
        window_index += 1;
    }
    if out.is_empty() {
        nodes_from_json(raw)
    } else {
        out
    }
}

fn dump(sock: &mut Sock) -> Result<Vec<Node>, String> {
    let raw = sock.cmd("dump-views")?;
    let text = String::from_utf8_lossy(&raw);
    let number_after = |key: &str| -> i32 {
        text.split(key)
            .nth(1)
            .and_then(|rest| {
                rest.split(|c: char| !c.is_ascii_digit())
                    .find(|s| !s.is_empty())
            })
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let w = number_after("\"width\":");
    let h = number_after("\"height\":");
    Ok(nodes_with_windows(&raw)
        .into_iter()
        .filter(|n| {
            if n.visibility != "VISIBLE" || !n.shown {
                return false;
            }
            match n.bounds {
                Some(b) => w == 0 || h == 0 || (b[0] < w && b[1] < h && b[2] > 0 && b[3] > 0),
                None => true,
            }
        })
        .collect())
}

fn display_size(sock: &mut Sock) -> (i32, i32) {
    if let Ok(raw) = sock.cmd("display") {
        let text = String::from_utf8_lossy(&raw);
        let pick = |key: &str| -> Option<i32> {
            text.split(key)
                .nth(1)
                .and_then(|rest| {
                    rest.split(|c: char| !c.is_ascii_digit())
                        .find(|s| !s.is_empty())
                })
                .and_then(|s| s.parse().ok())
        };
        (
            pick("\"width\":").unwrap_or(1080),
            pick("\"height\":").unwrap_or(2400),
        )
    } else {
        (1080, 2400)
    }
}

/// Maestro matches text as a full-match Java regex. Sensei implements the subset the
/// journeys use: literals, `.`, `*`, `+`, `?`, character classes (with ranges and
/// negation), groups, alternation, anchors, and backslash escapes.
#[derive(Clone, Debug)]
enum Re {
    Char(char),
    Any,
    Class(Vec<(char, char)>, bool),
    Star(Box<Re>, bool),
    Opt(Box<Re>),
    Seq(Vec<Re>),
    Alt(Vec<Re>),
    Start,
    End,
}

struct ReParser {
    p: Vec<char>,
    i: usize,
}

impl ReParser {
    fn new(s: &str) -> Self {
        ReParser {
            p: s.chars().collect(),
            i: 0,
        }
    }
    fn peek(&self) -> Option<char> {
        self.p.get(self.i).copied()
    }
    fn parse(&mut self) -> Re {
        self.alternation()
    }
    fn alternation(&mut self) -> Re {
        let mut branches = vec![self.sequence()];
        while self.peek() == Some('|') {
            self.i += 1;
            branches.push(self.sequence());
        }
        if branches.len() == 1 {
            branches.pop().unwrap()
        } else {
            Re::Alt(branches)
        }
    }
    fn sequence(&mut self) -> Re {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.atom();
            let atom = match self.peek() {
                Some('*') => {
                    self.i += 1;
                    Re::Star(Box::new(atom), false)
                }
                Some('+') => {
                    self.i += 1;
                    Re::Star(Box::new(atom), true)
                }
                Some('?') => {
                    self.i += 1;
                    Re::Opt(Box::new(atom))
                }
                _ => atom,
            };
            items.push(atom);
        }
        if items.len() == 1 {
            items.pop().unwrap()
        } else {
            Re::Seq(items)
        }
    }
    fn atom(&mut self) -> Re {
        match self.peek() {
            Some('^') => {
                self.i += 1;
                Re::Start
            }
            Some('$') => {
                self.i += 1;
                Re::End
            }
            Some('.') => {
                self.i += 1;
                Re::Any
            }
            Some('\\') => {
                self.i += 1;
                let c = self.peek().unwrap_or('\\');
                self.i += 1;
                Re::Char(c)
            }
            Some('[') => {
                self.i += 1;
                let mut neg = false;
                if self.peek() == Some('^') {
                    neg = true;
                    self.i += 1;
                }
                let mut ranges = Vec::new();
                let mut first = true;
                while let Some(c) = self.peek() {
                    if c == ']' && !first {
                        self.i += 1;
                        break;
                    }
                    first = false;
                    let lo = if c == '\\' {
                        self.i += 1;
                        self.peek().unwrap_or('\\')
                    } else {
                        c
                    };
                    self.i += 1;
                    if self.peek() == Some('-') && self.p.get(self.i + 1).copied() != Some(']') {
                        self.i += 1;
                        let hi = self.peek().unwrap_or(lo);
                        self.i += 1;
                        ranges.push((lo, hi));
                    } else {
                        ranges.push((lo, lo));
                    }
                }
                Re::Class(ranges, neg)
            }
            Some('(') => {
                self.i += 1;
                let inner = self.alternation();
                if self.peek() == Some(')') {
                    self.i += 1;
                }
                inner
            }
            Some(c) => {
                self.i += 1;
                Re::Char(c)
            }
            None => Re::Seq(Vec::new()),
        }
    }
}

fn re_match(node: &Re, s: &[char], pos: usize) -> Vec<usize> {
    match node {
        Re::Char(c) => {
            if pos < s.len() && s[pos] == *c {
                vec![pos + 1]
            } else {
                vec![]
            }
        }
        Re::Any => {
            if pos < s.len() {
                vec![pos + 1]
            } else {
                vec![]
            }
        }
        Re::Class(ranges, neg) => {
            if pos >= s.len() {
                return vec![];
            }
            let c = s[pos];
            let inside = ranges.iter().any(|(a, b)| c >= *a && c <= *b);
            if inside != *neg {
                vec![pos + 1]
            } else {
                vec![]
            }
        }
        Re::Start => {
            if pos == 0 {
                vec![pos]
            } else {
                vec![]
            }
        }
        Re::End => {
            if pos == s.len() {
                vec![pos]
            } else {
                vec![]
            }
        }
        Re::Seq(items) => {
            let mut positions = vec![pos];
            for item in items {
                let mut next = Vec::new();
                for p in positions {
                    next.extend(re_match(item, s, p));
                }
                next.sort_unstable();
                next.dedup();
                if next.is_empty() {
                    return vec![];
                }
                positions = next;
            }
            positions
        }
        Re::Alt(branches) => {
            let mut out = Vec::new();
            for b in branches {
                out.extend(re_match(b, s, pos));
            }
            out
        }
        Re::Opt(inner) => {
            let mut out = vec![pos];
            out.extend(re_match(inner, s, pos));
            out
        }
        Re::Star(inner, plus) => {
            let mut out = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut frontier = vec![pos];
            if !plus {
                out.push(pos);
            }
            while let Some(p) = frontier.pop() {
                for q in re_match(inner, s, p) {
                    if q > p && seen.insert(q) {
                        out.push(q);
                        frontier.push(q);
                    }
                }
            }
            out
        }
    }
}

fn matches_text(text: &str, pattern: &str) -> bool {
    // fast path: plain text, no metacharacters
    let meta = ['\\', '.', '*', '+', '?', '[', '(', '|', '^', '$'];
    if !pattern.chars().any(|c| meta.contains(&c)) {
        return text.to_lowercase() == pattern.trim().to_lowercase();
    }
    let lower_pat = pattern.trim().to_lowercase();
    let lower_txt = text.to_lowercase();
    let mut parser = ReParser::new(&lower_pat);
    let re = parser.parse();
    let chars: Vec<char> = lower_txt.chars().collect();
    re_match(&re, &chars, 0).contains(&chars.len())
}

// ---------------- flow model (YAML subset) ----------------
#[derive(Debug, Clone)]
enum Yaml {
    Scalar(String),
    Seq(Vec<Yaml>),
    Map(Vec<(String, Yaml)>),
}

impl Yaml {
    fn get(&self, key: &str) -> Option<&Yaml> {
        match self {
            Yaml::Map(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Yaml::Scalar(s) => Some(s.as_str()),
            _ => None,
        }
    }
    fn as_seq(&self) -> Option<&[Yaml]> {
        match self {
            Yaml::Seq(v) => Some(v.as_slice()),
            _ => None,
        }
    }
    fn as_i64(&self) -> Option<i64> {
        self.as_str().and_then(|s| s.trim().parse().ok())
    }
}

fn split_kv(s: &str) -> Option<(String, String)> {
    let mut in_s = false;
    let mut in_d = false;
    for (i, c) in s.char_indices() {
        match c {
            '\'' if !in_d => in_s = !in_s,
            '"' if !in_s => in_d = !in_d,
            ':' if !in_s && !in_d => {
                let (k, v) = s.split_at(i);
                return Some((k.trim().to_string(), v[1..].trim().to_string()));
            }
            _ => {}
        }
    }
    None
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        let inner = &t[1..t.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => out.push(other),
                    None => {}
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    // YAML single quotes are literal: only '' is an escape
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        return t[1..t.len() - 1].replace("''", "'");
    }
    t.to_string()
}

struct YamlParser<'a> {
    lines: Vec<(usize, &'a str)>,
    i: usize,
}

impl<'a> YamlParser<'a> {
    fn new(text: &'a str) -> Self {
        let mut lines = Vec::new();
        for raw in text.lines() {
            let no_nl = raw.trim_end();
            if no_nl.trim().is_empty() {
                continue;
            }
            let trimmed = no_nl.trim_start();
            if trimmed.starts_with('#') {
                continue;
            }
            let indent = no_nl.len() - trimmed.len();
            lines.push((indent, trimmed));
        }
        YamlParser { lines, i: 0 }
    }
    fn peek(&self) -> Option<(usize, &'a str)> {
        self.lines.get(self.i).copied()
    }
    fn parse_node(&mut self, indent: usize) -> Yaml {
        match self.peek() {
            Some((ind, content)) if ind == indent && content.starts_with("- ") => {
                self.parse_seq(indent)
            }
            Some((ind, _)) if ind == indent => self.parse_map(indent),
            _ => Yaml::Scalar(String::new()),
        }
    }
    fn parse_seq(&mut self, indent: usize) -> Yaml {
        let mut items = Vec::new();
        while let Some((ind, content)) = self.peek() {
            if ind != indent || !content.starts_with("- ") {
                break;
            }
            let rest = content[2..].trim().to_string();
            self.i += 1;
            if rest.is_empty() {
                if let Some((ni, _)) = self.peek() {
                    if ni > indent {
                        items.push(self.parse_node(ni));
                        continue;
                    }
                }
                items.push(Yaml::Scalar(String::new()));
                continue;
            }
            match split_kv(&rest) {
                Some((key, value)) => {
                    let mut entries: Vec<(String, Yaml)> = Vec::new();
                    if value.is_empty() {
                        if let Some((ni, _)) = self.peek() {
                            if ni > indent {
                                let child = self.parse_node(ni);
                                entries.push((key.clone(), child));
                            } else {
                                entries.push((key.clone(), Yaml::Scalar(String::new())));
                            }
                        } else {
                            entries.push((key.clone(), Yaml::Scalar(String::new())));
                        }
                    } else {
                        entries.push((key.clone(), Yaml::Scalar(unquote(&value))));
                    }
                    while let Some((ind2, c2)) = self.peek() {
                        if ind2 <= indent || c2.starts_with("- ") {
                            break;
                        }
                        let (k2, v2) = match split_kv(c2) {
                            Some(x) => x,
                            None => break,
                        };
                        self.i += 1;
                        if v2.is_empty() {
                            if let Some((ni, _)) = self.peek() {
                                if ni > ind2 {
                                    let ch = self.parse_node(ni);
                                    entries.push((k2, ch));
                                    continue;
                                }
                            }
                            entries.push((k2, Yaml::Scalar(String::new())));
                        } else {
                            entries.push((k2, Yaml::Scalar(unquote(&v2))));
                        }
                    }
                    items.push(Yaml::Map(entries));
                }
                None => items.push(Yaml::Scalar(unquote(&rest))),
            }
        }
        Yaml::Seq(items)
    }
    fn parse_map(&mut self, indent: usize) -> Yaml {
        let mut entries: Vec<(String, Yaml)> = Vec::new();
        while let Some((ind, content)) = self.peek() {
            if ind != indent || content.starts_with("- ") {
                break;
            }
            let (key, value) = match split_kv(content) {
                Some(x) => x,
                None => break,
            };
            self.i += 1;
            if value.is_empty() {
                if let Some((ni, _)) = self.peek() {
                    if ni > indent {
                        let child = self.parse_node(ni);
                        entries.push((key, child));
                        continue;
                    }
                }
                entries.push((key, Yaml::Scalar(String::new())));
            } else {
                entries.push((key, Yaml::Scalar(unquote(&value))));
            }
        }
        Yaml::Map(entries)
    }
}

struct Flow {
    app_id: String,
    steps: Vec<Yaml>,
}

fn parse_flow(text: &str) -> Flow {
    let mut header = String::new();
    let mut body = String::new();
    let mut in_body = false;
    for line in text.lines() {
        if !in_body && line.trim() == "---" {
            in_body = true;
            continue;
        }
        if in_body {
            body.push_str(line);
            body.push('\n');
        } else {
            header.push_str(line);
            header.push('\n');
        }
    }
    let mut hp = YamlParser::new(&header);
    let head = hp.parse_node(0);
    let mut bp = YamlParser::new(&body);
    let steps = match bp.parse_node(0) {
        Yaml::Seq(items) => items,
        _ => Vec::new(),
    };
    Flow {
        app_id: head
            .get("appId")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        steps,
    }
}

fn expand(s: &str, env: &HashMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start..].find('}') {
            let key = &rest[start + 2..start + end];
            if let Some(v) = env.get(key) {
                out.push_str(v);
            }
            rest = &rest[start + end + 1..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

#[derive(Clone)]
enum Spec {
    Text(String),
    Id(String),
    Point(i32, i32),
    PointPct(f64, f64),
}

struct Target {
    spec: Spec,
    below: Option<String>,
    index: usize,
    /// Relative tap offset inside the matched node, in percent (Maestro's `point: "90%,50%"`).
    rel: Option<(f64, f64)>,
}

impl Target {
    fn describe(&self) -> String {
        match &self.spec {
            Spec::Text(t) => format!("text {t:?}"),
            Spec::Id(i) => format!("id {i:?}"),
            Spec::Point(x, y) => format!("point ({x},{y})"),
            Spec::PointPct(x, y) => format!("point ({x}%,{y}%)"),
        }
    }
}

fn relative_point(node: &Yaml, env: &HashMap<String, String>) -> Option<(f64, f64)> {
    let raw = node.get("point")?.as_str()?;
    let raw = expand(raw, env);
    let (xs, ys) = raw.split_once(',')?;
    let x = xs.trim().strip_suffix('%')?.trim().parse::<f64>().ok()?;
    let y = ys.trim().strip_suffix('%')?.trim().parse::<f64>().ok()?;
    Some((x, y))
}

fn target_from(node: &Yaml, env: &HashMap<String, String>) -> Result<Target, String> {
    let index = node
        .get("index")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0) as usize;
    let below = node
        .get("below")
        .and_then(|v| v.as_str())
        .map(|s| expand(s, env));
    let rel = relative_point(node, env);
    if let Some(id) = node.get("id").and_then(|v| v.as_str()) {
        return Ok(Target {
            spec: Spec::Id(expand(id, env)),
            below,
            index,
            rel,
        });
    }
    if let Some(t) = node.get("text").and_then(|v| v.as_str()) {
        return Ok(Target {
            spec: Spec::Text(expand(t, env)),
            below,
            index,
            rel,
        });
    }
    if let Some(p) = node.get("point").and_then(|v| v.as_str()) {
        let p = expand(p, env);
        if let Some((xs, ys)) = p.split_once(',') {
            let (xs, ys) = (xs.trim(), ys.trim());
            if let (Some(xp), Some(yp)) = (xs.strip_suffix('%'), ys.strip_suffix('%')) {
                if let (Ok(x), Ok(y)) = (xp.trim().parse::<f64>(), yp.trim().parse::<f64>()) {
                    return Ok(Target {
                        spec: Spec::PointPct(x, y),
                        below,
                        index,
                        rel: None,
                    });
                }
            }
            if let (Ok(x), Ok(y)) = (xs.parse::<i32>(), ys.parse::<i32>()) {
                return Ok(Target {
                    spec: Spec::Point(x, y),
                    below,
                    index,
                    rel: None,
                });
            }
        }
        return Err(format!("bad point {p:?}"));
    }
    match node {
        Yaml::Scalar(s) => Ok(Target {
            spec: Spec::Text(expand(s, env)),
            below: None,
            index: 0,
            rel: None,
        }),
        _ => Err("step needs a selector".into()),
    }
}

// ---------------- app lifecycle ----------------
fn socket_path(instance: &str) -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| ".".into());
    Path::new(&home)
        .join(".apksim/run")
        .join(instance)
        .join("control.sock")
}

/// Remove the app's private storage so a `clearState: true` launch starts from nothing.
///
/// The installed package lives under `data/app`, which must stay; `data/data` and
/// `data/user_de/0` hold preferences, files and databases.
fn clear_app_data(instance: &str, app: &str) {
    let home = env::var("HOME").unwrap_or_else(|_| ".".into());
    let run = Path::new(&home).join(".apksim/run").join(instance);
    for rel in [format!("data/data/{app}"), format!("data/user_de/0/{app}")] {
        let path = run.join(rel);
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn alive(instance: &str) -> bool {
    let path = socket_path(instance);
    if !path.exists() {
        return false;
    }
    match Sock::connect(&path) {
        Ok(mut s) => dump(&mut s).is_ok(),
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
    if alive(instance) {
        return Ok(0.0);
    }
    let t0 = Instant::now();
    let mut cmd = Command::new("android");
    cmd.args([
        "apksim",
        "--",
        apk,
        "--headless",
        "--instance",
        instance,
        "--timeout",
        "1800",
    ]);
    if fresh {
        cmd.arg("--fresh");
    }
    cmd.env("ANDROID_CLI_APKSIM", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn().map_err(|e| format!("spawn app: {e}"))?;
    while t0.elapsed().as_secs() < 90 {
        if alive(instance) {
            return Ok(t0.elapsed().as_millis() as f64);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("instance {instance} did not become ready in 90 s"))
}

// ---------------- step execution ----------------
#[derive(Clone)]
struct Ctx {
    env: HashMap<String, String>,
    base: PathBuf,
    timeout: u64,
    shots: Option<PathBuf>,
    instance: String,
    apk: String,
    app_id: String,
    depth: usize,
}

struct Runner {
    sock: Sock,
    /// True when the last command that matched a target saw a pop-up window. Recorded for the
    /// debug trace only: it is not a reliable signal for BACK, because a menu can be gone by the
    /// time the press happens and a later BACK may legitimately leave the screen.
    popup_seen_last_match: bool,
}

impl Runner {
    fn display(&mut self) -> (i32, i32) {
        display_size(&mut self.sock)
    }

    /// Press and hold at (x, y) for Maestro's default long-press duration.
    fn hold(&mut self, x: i32, y: i32) -> Result<(), String> {
        self.sock.cmd(&format!("input down {x} {y}"))?;
        std::thread::sleep(Duration::from_millis(800));
        self.sock.cmd(&format!("input up {x} {y}")).map(|_| ())
    }

    fn find_in(&self, nodes: &[Node], target: &Target) -> Vec<usize> {
        let mut hits: Vec<usize> = nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| match &target.spec {
                Spec::Text(p) => {
                    (!n.text.is_empty() && matches_text(&n.text, p))
                        || (!n.desc.is_empty() && matches_text(&n.desc, p))
                }
                Spec::Id(id) => {
                    !n.id.is_empty() && (n.id == *id || n.id.ends_with(&format!("/{id}")))
                }
                _ => false,
            })
            .map(|(i, _)| i)
            .collect();
        // Front-most window first: a pop-up that is animating out must not shadow the dialog
        // that replaced it. Stable, so document order still decides inside one window.
        hits.sort_by(|a, b| nodes[*b].window.cmp(&nodes[*a].window));
        hits
    }

    fn matches(&mut self, target: &Target) -> Result<(Vec<Node>, Vec<usize>), String> {
        let nodes = dump(&mut self.sock)?;
        self.popup_seen_last_match = nodes.iter().any(|node| node.window > 0);
        let anchor = match &target.below {
            Some(b) => {
                let at = Target {
                    spec: Spec::Text(b.clone()),
                    below: None,
                    index: 0,
                    rel: None,
                };
                self.find_in(&nodes, &at)
                    .first()
                    .and_then(|i| nodes[*i].bounds)
            }
            None => None,
        };
        let mut hits = self.find_in(&nodes, target);
        if let Some(a) = anchor {
            hits.retain(|i| nodes[*i].bounds.map(|b| b[1] >= a[3] - 8).unwrap_or(false));
        }
        Ok((nodes, hits))
    }

    fn find_target(&mut self, target: &Target) -> Result<Vec<usize>, String> {
        Ok(self.matches(target)?.1)
    }

    fn wait_target(
        &mut self,
        target: &Target,
        present: bool,
        timeout_ms: u64,
    ) -> Result<u64, String> {
        let start = Instant::now();
        loop {
            let hits = self.find_target(target)?;
            if !hits.is_empty() == present {
                return Ok(start.elapsed().as_millis() as u64);
            }
            if start.elapsed().as_millis() as u64 > timeout_ms {
                let nodes = dump(&mut self.sock)?;
                let seen: Vec<String> = nodes
                    .iter()
                    .filter(|n| !n.text.is_empty())
                    .take(10)
                    .map(|n| n.text.clone())
                    .collect();
                return Err(format!(
                    "{} {} after {timeout_ms} ms; screen={seen:?}",
                    target.describe(),
                    if present {
                        "not found"
                    } else {
                        "still visible"
                    }
                ));
            }
            std::thread::sleep(POLL);
        }
    }

    fn condition(&mut self, cond: &Yaml, env: &HashMap<String, String>) -> Result<bool, String> {
        let nodes = dump(&mut self.sock)?;
        if let Some(v) = cond.get("visible") {
            let t = target_from(v, env)?;
            return Ok(!self.find_in(&nodes, &t).is_empty());
        }
        if let Some(v) = cond.get("notVisible") {
            let t = target_from(v, env)?;
            return Ok(self.find_in(&nodes, &t).is_empty());
        }
        Err("condition needs visible/notVisible".into())
    }

    fn point_or_node(
        &mut self,
        node: &Yaml,
        env: &HashMap<String, String>,
    ) -> Result<(i32, i32), String> {
        if let Some(s) = node.as_str() {
            let s = expand(s, env);
            if let Some((xs, ys)) = s.split_once(',') {
                let (xs, ys) = (xs.trim(), ys.trim());
                let (w, h) = self.display();
                let x = match xs.strip_suffix('%') {
                    Some(p) => (w as f64 * p.trim().parse::<f64>().unwrap_or(50.0) / 100.0) as i32,
                    None => xs.parse().unwrap_or(w / 2),
                };
                let y = match ys.strip_suffix('%') {
                    Some(p) => (h as f64 * p.trim().parse::<f64>().unwrap_or(50.0) / 100.0) as i32,
                    None => ys.parse().unwrap_or(h / 2),
                };
                return Ok((x, y));
            }
            return Err(format!("bad point {s:?}"));
        }
        let t = target_from(node, env)?;
        let hits = self.find_target(&t)?;
        match hits.first() {
            Some(i) => {
                let nodes = dump(&mut self.sock)?;
                let b = nodes[*i].bounds.ok_or("anchor has no bounds")?;
                Ok(((b[0] + b[2]) / 2, (b[1] + b[3]) / 2))
            }
            None => Err(format!("anchor {} not found", t.describe())),
        }
    }

    fn execute(&mut self, step: &Yaml, ctx: &Ctx) -> Result<String, String> {
        if ctx.depth > 12 {
            return Err("step nesting too deep".into());
        }
        let expanded;
        let (cmd, arg): (&str, Option<&Yaml>) = match step {
            Yaml::Scalar(s) => {
                expanded = expand(s, &ctx.env);
                (expanded.as_str(), None)
            }
            Yaml::Map(entries) if entries.len() == 1 => {
                (entries[0].0.as_str(), Some(&entries[0].1))
            }
            _ => return Err("malformed step".into()),
        };
        let had_popup_after_tap = self.popup_seen_last_match;
        match cmd {
            "launchApp" | "stopApp" | "killApp" => {
                // droidsim serves one app per instance, and `am force-stop` tears the instance
                // down. A relaunch is therefore an instance restart on the same data directory:
                // app state survives, which is what a flow tests with a mid-flow launchApp
                // (Maestro stops and starts the process as well).
                let instance = ctx.instance.clone();
                let apk = ctx.apk.clone();
                let app = ctx.app_id.clone();
                let clear = arg
                    .and_then(|v| v.get("clearState"))
                    .and_then(|v| v.as_str())
                    .map(|v| v == "true")
                    .unwrap_or(false);
                let _ = self.sock.cmd("quit");
                let t = Instant::now();
                while t.elapsed().as_secs() < 15 && alive(&instance) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                if cmd != "launchApp" {
                    return Ok(format!("stopped {instance}"));
                }
                if clear && !app.is_empty() {
                    clear_app_data(&instance, &app);
                }
                start_app(&instance, &apk, false)?;
                self.sock = Sock::connect(&socket_path(&instance))?;
                settle(&mut self.sock, 5_000);
                Ok(format!("launched {instance}"))
            }
            "assertVisible" | "assertNotVisible" => {
                let node = arg.ok_or("assert needs a selector")?;
                let target = target_from(node, &ctx.env)?;
                let present = cmd == "assertVisible";
                let ms = self.wait_target(&target, present, ctx.timeout)?;
                Ok(format!(
                    "{} in {ms} ms",
                    if present { "found" } else { "absent" }
                ))
            }
            "extendedWaitUntil" => {
                let node = arg.ok_or("extendedWaitUntil needs a body")?;
                let timeout = node
                    .get("timeout")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(ctx.timeout as i64) as u64;
                if let Some(v) = node.get("visible") {
                    let t = target_from(v, &ctx.env)?;
                    let ms = self.wait_target(&t, true, timeout)?;
                    return Ok(format!("visible in {ms} ms"));
                }
                if let Some(v) = node.get("notVisible") {
                    let t = target_from(v, &ctx.env)?;
                    let ms = self.wait_target(&t, false, timeout)?;
                    return Ok(format!("absent in {ms} ms"));
                }
                Err("extendedWaitUntil needs visible/notVisible".into())
            }
            "tapOn" | "longPressOn" | "doubleTapOn" => {
                let node = arg.ok_or("tap needs a selector")?;
                let target = target_from(node, &ctx.env)?;
                let index = target.index;
                let mut popup_target = false;
                let (x, y) = match &target.spec {
                    Spec::Point(x, y) => (*x, *y),
                    Spec::PointPct(px, py) => {
                        let (w, h) = self.display();
                        (
                            (w as f64 * px / 100.0) as i32,
                            (h as f64 * py / 100.0) as i32,
                        )
                    }
                    _ => {
                        let start = Instant::now();
                        let mut first_seen: Option<Instant> = None;
                        loop {
                            let (nodes, hits) = self.matches(&target)?;
                            if let Some(i) = hits.get(index) {
                                let node = &nodes[*i];
                                if !node.enabled {
                                    let seen = *first_seen.get_or_insert_with(Instant::now);
                                    if seen.elapsed().as_millis() < 500
                                        && start.elapsed().as_millis() as u64 <= ctx.timeout
                                    {
                                        std::thread::sleep(POLL);
                                        continue;
                                    }
                                }
                                let b = node.bounds.ok_or("node has no bounds")?;
                                let mut cx = (b[0] + b[2]) / 2;
                                let mut cy = (b[1] + b[3]) / 2;
                                // a label used as a tap target: aim at the editable field
                                // that contains it, otherwise focus never moves
                                if !node.class.ends_with("EditText") && !node.clickable {
                                    if let Some(f) = nodes.iter().find(|n| {
                                        n.class.ends_with("EditText")
                                            && n.bounds
                                                .map(|fb| {
                                                    cx >= fb[0]
                                                        && cx <= fb[2]
                                                        && cy >= fb[1]
                                                        && cy <= fb[3]
                                                })
                                                .unwrap_or(false)
                                    }) {
                                        if let Some(fb) = f.bounds {
                                            cx = (fb[0] + fb[2]) / 2;
                                            cy = (fb[1] + fb[3]) / 2;
                                        }
                                    }
                                }
                                if let Some((px, py)) = target.rel {
                                    cx = b[0] + (((b[2] - b[0]) as f64) * px / 100.0) as i32;
                                    cy = b[1] + (((b[3] - b[1]) as f64) * py / 100.0) as i32;
                                }
                                popup_target = node.window > 0;
                                break (cx, cy);
                            }
                            if start.elapsed().as_millis() as u64 > ctx.timeout {
                                let labels: Vec<String> = nodes
                                    .iter()
                                    .filter(|n| !n.text.is_empty() || !n.desc.is_empty())
                                    .map(|n| {
                                        format!(
                                            "{:?}{}",
                                            n.text,
                                            if n.desc.is_empty() {
                                                String::new()
                                            } else {
                                                format!(" desc={:?}", n.desc)
                                            }
                                        )
                                    })
                                    .collect();
                                return Err(format!(
                                    "{} not found; screen={:?}",
                                    target.describe(),
                                    labels
                                ));
                            }
                            std::thread::sleep(POLL);
                        }
                    }
                };
                match cmd {
                    "longPressOn" => {
                        // droidsim drops a held touch when the window under it changes (a dialog
                        // closing right before). Settle and press once more on a stable screen.
                        if let Err(first) = self.hold(x, y) {
                            settle(&mut self.sock, 1_200);
                            self.hold(x, y)
                                .map_err(|e| format!("{first}; retry: {e}"))?;
                        }
                    }
                    "doubleTapOn" => {
                        self.sock.tap(x, y)?;
                        std::thread::sleep(Duration::from_millis(80));
                        self.sock.tap(x, y)?;
                    }
                    _ => {
                        // Tapping a row while a drop-down is still open only dismisses that menu;
                        // the row never receives the tap. When the target sits in the main window
                        // and a pop-up is open, tap again after the dismissal.
                        let popup_open = dump(&mut self.sock)
                            .map(|nodes| nodes.iter().any(|node| node.window > 0))
                            .unwrap_or(false);
                        if std::env::var("SENSEI_DEBUG_TAP").is_ok() {
                            eprintln!(
                                "tap ({x},{y}) popup_open={popup_open} popup_target={popup_target} -> {}",
                                if popup_open && !popup_target { "TAP AGAIN" } else { "once" }
                            );
                        }
                        self.sock.tap(x, y)?;
                        if popup_open && !popup_target {
                            if std::env::var("SENSEI_DEBUG_POPUP").is_ok() {
                                if let Ok(nodes) = dump(&mut self.sock) {
                                    let top = nodes
                                        .iter()
                                        .filter(|n| n.window > 0)
                                        .map(|n| format!("{}#{} '{}'", n.class, n.id, n.text))
                                        .take(4)
                                        .collect::<Vec<_>>()
                                        .join(" | ");
                                    eprintln!("retry at ({x},{y}): popup nodes: {top}");
                                }
                            }
                            settle(&mut self.sock, 700);
                            self.sock.tap(x, y)?;
                        }
                        self.popup_seen_last_match = dump(&mut self.sock)
                            .map(|nodes| nodes.iter().any(|node| node.window > 0))
                            .unwrap_or(false);
                    }
                }
                Ok(format!("{cmd} ({x},{y})"))
            }
            "inputText" => {
                let text = arg.and_then(|v| v.as_str()).unwrap_or("").to_string();
                let text = expand(&text, &ctx.env);
                // a tap focuses a field on the next frame; texting before that lands in
                // nothing (droidsim commits to DecorView with no editor). Wait for focus, and if
                // the field never takes it, tap the single editable field and try again.
                let focused = |nodes: &[Node]| {
                    nodes
                        .iter()
                        .any(|n| n.class.ends_with("EditText") && n.focused)
                };
                let mut ready = false;
                let deadline = Instant::now() + std::time::Duration::from_millis(2000);
                loop {
                    let nodes = dump(&mut self.sock)?;
                    if focused(&nodes) {
                        ready = true;
                        break;
                    }
                    if Instant::now() >= deadline {
                        if let Some(field) = nodes.iter().find(|n| n.class.ends_with("EditText")) {
                            if let Some(b) = field.bounds {
                                self.sock.tap((b[0] + b[2]) / 2, (b[1] + b[3]) / 2)?;
                                let retry = Instant::now() + std::time::Duration::from_millis(1500);
                                while Instant::now() < retry {
                                    std::thread::sleep(std::time::Duration::from_millis(40));
                                    if focused(&dump(&mut self.sock)?) {
                                        ready = true;
                                        break;
                                    }
                                }
                            }
                        }
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
                if !ready {
                    return Err("inputText: no editable field took focus".into());
                }
                self.sock.text(&text)?;
                Ok(format!("typed {text:?}"))
            }
            "eraseText" => {
                let n = arg.and_then(|v| v.as_i64()).unwrap_or(20).max(0);
                // KEYCODE_DEL keystrokes are ignored by a Compose field here. deleteSurroundingText
                // both ways clears the field wherever the tap left the cursor.
                self.sock.cmd(&format!("input delete {n} {n}"))?;
                Ok(format!("erased up to {n}"))
            }
            "pressKey" => {
                let k = arg
                    .and_then(|v| v.as_str())
                    .map(|s| expand(s, &ctx.env))
                    .unwrap_or_default();
                self.sock.key(&k)?;
                Ok(format!("key {k}"))
            }
            "back" => {
                // A dialog or drop-down that is still open eats the BACK press. Wait for a stable
                // frame, and press once more when a pop-up was open and the screen did not change.
                settle(&mut self.sock, 800);
                // The scrim of a closing menu is not part of the view tree, so "stable" can be
                // true while it still swallows touches; give it a short beat. Longer than this
                // and an open sheet closes itself before the press, so the press navigates.
                std::thread::sleep(Duration::from_millis(80));
                let signature = |nodes: &[Node]| {
                    nodes
                        .iter()
                        .map(|n| (n.text.clone(), n.id.clone()))
                        .collect::<Vec<_>>()
                };
                let before = dump(&mut self.sock).ok();
                let popup_open = before
                    .as_ref()
                    .map(|n| n.iter().any(|node| node.window > 0))
                    .unwrap_or(false);
                if std::env::var("SENSEI_DEBUG_BACK").is_ok() {
                    let count = before.as_ref().map(|n| n.len()).unwrap_or(0);
                    eprintln!(
                        "back: dump_ok={} nodes={count} popup_open={popup_open} had_popup_before={had_popup_after_tap}",
                        before.is_some()
                    );
                }
                self.sock.back()?;
                if popup_open {
                    settle(&mut self.sock, 700);
                    if let (Some(before), Ok(after)) = (before, dump(&mut self.sock)) {
                        if signature(&before) == signature(&after) {
                            self.sock.back()?;
                        }
                    }
                }
                Ok("back".into())
            }
            "hideKeyboard" => Ok("hideKeyboard: no soft keyboard on droidsim".into()),
            "openLink" => {
                let url = arg
                    .and_then(|v| v.as_str())
                    .map(|s| expand(s, &ctx.env))
                    .unwrap_or_default();
                // droidsim's control socket has its own `am`; shelling out to the `android` CLI
                // passes `-- am start …` as apksim arguments and exits with a usage error.
                self.sock
                    .cmd(&format!("am start -a android.intent.action.VIEW -d {url}"))?;
                Ok(format!("opened {url}"))
            }
            "swipe" => {
                let node = arg.ok_or("swipe needs a body")?;
                let duration = node.get("duration").and_then(|v| v.as_i64()).unwrap_or(400) as u32;
                if let Some(from) = node.get("from") {
                    let (sx, sy) = self.point_or_node(from, &ctx.env)?;
                    let dir = node
                        .get("direction")
                        .and_then(|v| v.as_str())
                        .unwrap_or("UP")
                        .to_uppercase();
                    let (w, h) = self.display();
                    let (ex, ey) = match dir.as_str() {
                        "UP" => (sx, sy - h / 3),
                        "DOWN" => (sx, sy + h / 3),
                        "LEFT" => (sx - w / 3, sy),
                        _ => (sx + w / 3, sy),
                    };
                    settle(&mut self.sock, 1_000);
                    self.sock.swipe(sx, sy, ex, ey, duration)?;
                    return Ok(format!("swiped from ({sx},{sy}) to ({ex},{ey})"));
                }
                let start = node
                    .get("start")
                    .and_then(|v| v.as_str())
                    .map(|s| expand(s, &ctx.env));
                let end = node
                    .get("end")
                    .and_then(|v| v.as_str())
                    .map(|s| expand(s, &ctx.env));
                let (x1, y1) =
                    self.point_or_node(&Yaml::Scalar(start.unwrap_or("50%,70%".into())), &ctx.env)?;
                let (x2, y2) =
                    self.point_or_node(&Yaml::Scalar(end.unwrap_or("50%,30%".into())), &ctx.env)?;
                settle(&mut self.sock, 1_000);
                self.sock.swipe(x1, y1, x2, y2, duration)?;
                Ok(format!("swiped ({x1},{y1})->({x2},{y2})"))
            }
            "scroll" => {
                let dir = arg
                    .and_then(|v| v.get("direction"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("DOWN")
                    .to_uppercase();
                let (w, h) = self.display();
                let (y1, y2) = if dir == "DOWN" {
                    (h * 7 / 10, h * 3 / 10)
                } else {
                    (h * 3 / 10, h * 7 / 10)
                };
                settle(&mut self.sock, 1_000);
                self.sock.swipe(w / 2, y1, w / 2, y2, 350)?;
                Ok(format!("scrolled {dir}"))
            }
            "scrollUntilVisible" => {
                let node = arg.ok_or("scrollUntilVisible needs a body")?;
                let elem = node
                    .get("element")
                    .ok_or("scrollUntilVisible needs element")?;
                let target = target_from(elem, &ctx.env)?;
                let dir = node
                    .get("direction")
                    .and_then(|v| v.as_str())
                    .unwrap_or("DOWN")
                    .to_uppercase();
                let timeout = node
                    .get("timeout")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(ctx.timeout as i64) as u64;
                // A scroll that starts while a screen is still animating (a closing menu, a
                // transition) moves the list from a stale position and the target is never found.
                settle(&mut self.sock, 800);
                let start = Instant::now();
                let mut attempts = 0;
                loop {
                    let (nodes, hits) = self.matches(&target)?;
                    if let Some(i) = hits.first() {
                        let (_, h) = self.display();
                        // A row that is only half on screen has its centre outside the viewport,
                        // so the following tap lands on whatever sits at the clipped edge.
                        let fully_visible = nodes[*i]
                            .bounds
                            .map(|b| b[1] >= 0 && b[3] <= h)
                            .unwrap_or(false);
                        if fully_visible {
                            return Ok(format!("visible after {attempts} scrolls"));
                        }
                    }
                    if start.elapsed().as_millis() as u64 > timeout {
                        return Err(format!(
                            "{} not visible after {attempts} scrolls",
                            target.describe()
                        ));
                    }
                    let (w, h) = self.display();
                    let (y1, y2) = if dir == "DOWN" {
                        (h * 7 / 10, h * 3 / 10)
                    } else {
                        (h * 3 / 10, h * 7 / 10)
                    };
                    self.sock.swipe(w / 2, y1, w / 2, y2, 320)?;
                    attempts += 1;
                    // A swipe keeps flinging after the gesture ends. Returning while the list still
                    // moves hands the next step stale bounds, so wait for two identical frames.
                    settle(&mut self.sock, 1500);
                }
            }
            "waitForAnimationToEnd" => {
                // A tap's effect lands on a later frame: two identical dumps immediately after the
                // tap do NOT mean the screen settled. Wait for a change first, then for stability.
                let mut prev: Vec<(String, String)> = Vec::new();
                let mut stable = 0;
                let mut changed_at: Option<Instant> = None;
                let start = Instant::now();
                loop {
                    let settled = changed_at
                        .map(|t| stable >= 3 && t.elapsed().as_millis() >= 300)
                        .unwrap_or(false);
                    if settled || start.elapsed().as_millis() >= 1_500 {
                        break;
                    }
                    let nodes = dump(&mut self.sock)?;
                    let cur: Vec<(String, String)> = nodes
                        .iter()
                        .map(|n| (n.text.clone(), n.id.clone()))
                        .collect();
                    if cur != prev {
                        changed_at = Some(Instant::now());
                        stable = 0;
                    } else {
                        stable += 1;
                    }
                    prev = cur;
                    std::thread::sleep(Duration::from_millis(16));
                }
                Ok(match changed_at {
                    Some(_) => "stable".into(),
                    None => "stable (no change seen)".into(),
                })
            }
            "takeScreenshot" => {
                let name = arg.and_then(|v| v.as_str()).unwrap_or("shot").to_string();
                let name = expand(&name, &ctx.env);
                let dir = ctx.shots.clone().unwrap_or_else(|| PathBuf::from("."));
                fs::create_dir_all(&dir).ok();
                let path = dir.join(format!("{name}.png"));
                match self.sock.screenshot(path.to_string_lossy().as_ref()) {
                    Ok(()) => Ok(path.display().to_string()),
                    Err(e) => Ok(format!("WARN screenshot skipped: {e}")),
                }
            }
            "runFlow" => {
                let node = arg.ok_or("runFlow needs a target")?;
                match node {
                    Yaml::Scalar(file) => {
                        let p = ctx.base.join(expand(file, &ctx.env));
                        let text =
                            fs::read_to_string(&p).map_err(|e| format!("runFlow {p:?}: {e}"))?;
                        let flow = parse_flow(&text);
                        let sub = Ctx {
                            base: p.parent().unwrap_or(Path::new(".")).to_path_buf(),
                            app_id: if flow.app_id.is_empty() {
                                ctx.app_id.clone()
                            } else {
                                flow.app_id.clone()
                            },
                            depth: ctx.depth + 1,
                            ..ctx.clone()
                        };
                        self.run_steps(&flow.steps, &sub)?;
                        Ok(format!("ran {file}"))
                    }
                    Yaml::Map(_) => {
                        if let Some(cond) = node.get("when") {
                            if !self.condition(cond, &ctx.env)? {
                                return Ok("skipped (when false)".into());
                            }
                        }
                        if let Some(cmds) = node.get("commands").and_then(|v| v.as_seq()) {
                            let sub = Ctx {
                                depth: ctx.depth + 1,
                                ..ctx.clone()
                            };
                            self.run_steps(cmds, &sub)?;
                            return Ok("ran inline commands".into());
                        }
                        Err("runFlow needs commands".into())
                    }
                    _ => Err("bad runFlow".into()),
                }
            }
            "repeat" => {
                let node = arg.ok_or("repeat needs a body")?;
                let times = node
                    .get("times")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(1)
                    .max(0);
                let cond = node.get("while");
                let cmds = node.get("commands").and_then(|v| v.as_seq()).unwrap_or(&[]);
                let mut ran = 0;
                for _ in 0..times {
                    if let Some(c) = cond {
                        if !self.condition(c, &ctx.env)? {
                            break;
                        }
                    }
                    let sub = Ctx {
                        depth: ctx.depth + 1,
                        ..ctx.clone()
                    };
                    self.run_steps(cmds, &sub)?;
                    ran += 1;
                }
                Ok(format!("repeated {ran}/{times}"))
            }
            other => Err(format!("command '{other}' is not supported by Sensei")),
        }
    }

    fn run_steps(&mut self, steps: &[Yaml], ctx: &Ctx) -> Result<usize, String> {
        let mut n = 0;
        for step in steps {
            self.execute(step, ctx)?;
            n += 1;
        }
        Ok(n)
    }
}

/// Wait until two consecutive dumps agree, bounds included, or the budget runs out.
///
/// A list keeps flinging after a swipe, so a step that reads bounds immediately after a scroll
/// gets stale coordinates. Comparing full frames (not just text) is what makes a scroll-then-tap
/// sequence land on the control the flow asked for.
fn settle(sock: &mut Sock, max_ms: u64) {
    let start = Instant::now();
    let mut prev: Vec<(String, String, Option<[i32; 4]>)> = Vec::new();
    while start.elapsed().as_millis() < max_ms as u128 {
        if let Ok(nodes) = dump(sock) {
            let cur: Vec<(String, String, Option<[i32; 4]>)> = nodes
                .iter()
                .map(|n| (n.text.clone(), n.id.clone(), n.bounds))
                .collect();
            if !cur.is_empty() && cur == prev {
                return;
            }
            prev = cur;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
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
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ")
}

impl FlowResult {
    fn to_json(&self) -> String {
        let steps: Vec<String> = self
            .steps
            .iter()
            .map(|s| {
                format!(
                    "{{\"n\":{},\"cmd\":\"{}\",\"ms\":{:.0},\"ok\":{},\"detail\":\"{}\"}}",
                    s.n,
                    json_escape(&s.cmd),
                    s.ms,
                    s.ok,
                    json_escape(&s.detail)
                )
            })
            .collect();
        format!(
            "{{\"flow\":\"{}\",\"status\":\"{}\",\"total_ms\":{:.0},\"launch_ms\":{:.0},\"calls\":{},\"failure\":{},\"steps\":[{}]}}",
            json_escape(&self.flow),
            self.status,
            self.total_ms,
            self.launch_ms,
            self.calls,
            self.failure
                .as_ref()
                .map(|f| format!("\"{}\"", json_escape(f)))
                .unwrap_or_else(|| "null".into()),
            steps.join(",")
        )
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn step_name(step: &Yaml) -> String {
    match step {
        Yaml::Scalar(s) => s.clone(),
        Yaml::Map(entries) if !entries.is_empty() => entries[0].0.clone(),
        _ => "?".into(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_flow(
    path: &Path,
    apk: &str,
    instance: &str,
    fresh: bool,
    default_timeout: u64,
    shots: Option<PathBuf>,
    quiet: bool,
    record: Option<PathBuf>,
    t_suite: Instant,
    env_extra: &HashMap<String, String>,
) -> FlowResult {
    let flow_name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            return FlowResult {
                flow: flow_name,
                status: "ERROR".into(),
                steps: Vec::new(),
                total_ms: 0.0,
                launch_ms: 0.0,
                calls: 0,
                failure: Some(format!("read: {e}")),
            }
        }
    };
    let flow = parse_flow(&text);
    let t_all = Instant::now();
    let mut result = FlowResult {
        flow: flow_name,
        status: "PASS".into(),
        steps: Vec::new(),
        total_ms: 0.0,
        launch_ms: 0.0,
        calls: 0,
        failure: None,
    };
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
    let mut runner = Runner {
        sock,
        popup_seen_last_match: false,
    };
    settle(&mut runner.sock, 5000);

    let mut env_map: HashMap<String, String> = env::vars().collect();
    env_map.extend(env_extra.iter().map(|(k, v)| (k.clone(), v.clone())));
    let ctx = Ctx {
        env: env_map,
        base: path.parent().unwrap_or(Path::new(".")).to_path_buf(),
        timeout: default_timeout,
        shots,
        instance: instance.to_string(),
        apk: apk.to_string(),
        app_id: flow.app_id.clone(),
        depth: 0,
    };

    for (i, step) in flow.steps.iter().enumerate() {
        // Compose commits a tap's state change over the next frames. Five frames at 60 Hz is
        // enough for the tree to show the new state; a longer pause starts to outlive the app's
        // own transient UI (a message-actions sheet closes itself), which breaks flows that press
        // BACK to dismiss it. Steps that need a settled screen settle it explicitly instead.
        std::thread::sleep(Duration::from_millis(80));
        let t0 = Instant::now();
        let outcome = runner.execute(step, &ctx);
        let ms = t0.elapsed().as_millis() as f64;
        match outcome {
            Ok(detail) => {
                if !quiet {
                    println!(
                        "   {:>2} ok  {:<22} {:>7.0} ms  {}",
                        i + 1,
                        step_name(step),
                        ms,
                        detail
                    );
                }
                result.steps.push(StepResult {
                    n: i + 1,
                    cmd: step_name(step),
                    ms,
                    ok: true,
                    detail,
                });
                if let Some(dir) = &record {
                    let name = format!("{}-{:02}.png", sanitize(&result.flow), i + 1);
                    let path = dir.join(&name);
                    if runner
                        .sock
                        .screenshot(path.to_string_lossy().as_ref())
                        .is_ok()
                    {
                        let line = format!(
                            "{{\"t\":{},\"file\":\"{}\",\"flow\":\"{}\",\"step\":{},\"cmd\":\"{}\"}}\n",
                            t_suite.elapsed().as_millis(),
                            name,
                            json_escape(&result.flow),
                            i + 1,
                            json_escape(&step_name(step))
                        );
                        if let Ok(mut f) = fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(dir.join("frames.jsonl"))
                        {
                            let _ = f.write_all(line.as_bytes());
                        }
                    }
                }
            }
            Err(e) => {
                result.steps.push(StepResult {
                    n: i + 1,
                    cmd: step_name(step),
                    ms,
                    ok: false,
                    detail: e.clone(),
                });
                result.status = "FAIL".into();
                result.failure = Some(format!("step {} {}: {e}", i + 1, step_name(step)));
                if !quiet {
                    println!(
                        "   {:>2} ERR {:<22} {:>7.0} ms  {}",
                        i + 1,
                        step_name(step),
                        ms,
                        e
                    );
                }
                break;
            }
        }
    }
    result.total_ms = t_all.elapsed().as_millis() as f64;
    result.calls = runner.sock.calls;
    result
}

fn debug_dump(instance: &str) {
    let path = socket_path(instance);
    let mut sock = match Sock::connect(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("connect: {e}");
            std::process::exit(2)
        }
    };
    let raw = match sock.cmd("dump-views") {
        Ok(r) => r,
        Err(e) => {
            eprintln!("dump: {e}");
            std::process::exit(2)
        }
    };
    println!("payload bytes: {}", raw.len());
    let nodes = nodes_from_json(&raw);
    println!("nodes: {}", nodes.len());
    for n in nodes.iter().take(16) {
        println!("  text={:?} id={:?} bounds={:?}", n.text, n.id, n.bounds);
    }
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() == 3 && args[1] == "dump" {
        debug_dump(&args[2]);
        return;
    }
    if args.len() < 3 {
        eprintln!(
            "usage: sensei run <flow.yaml> | sensei suite <dir>  [--apk PATH] [--instance NAME]"
        );
        eprintln!("       [--repeat N] [--json OUT] [--fresh] [--timeout MS] [--shots DIR]");
        eprintln!("       [--record DIR] [--env KEY=VALUE ...]");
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
    let repeat: usize = arg_value(&args, "--repeat")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let timeout: u64 = arg_value(&args, "--timeout")
        .and_then(|v| v.parse().ok())
        .unwrap_or(15000);
    let shots = arg_value(&args, "--shots").map(PathBuf::from);
    let fresh = args.iter().any(|a| a == "--fresh");
    let json_out = arg_value(&args, "--json");
    let record = arg_value(&args, "--record").map(PathBuf::from);
    if let Some(dir) = &record {
        fs::create_dir_all(dir).ok();
        let _ = fs::remove_file(dir.join("frames.jsonl"));
    }
    let mut env_extra: HashMap<String, String> = HashMap::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--env" {
            if let Some(kv) = args.get(i + 1) {
                if let Some((k, v)) = kv.split_once('=') {
                    env_extra.insert(k.to_string(), v.to_string());
                }
            }
            i += 2;
            continue;
        }
        i += 1;
    }

    let mut flows: Vec<(PathBuf, String)> = Vec::new();
    if mode == "run" {
        let inst = arg_value(&args, "--instance").unwrap_or_else(|| {
            format!(
                "sensei-{}",
                sanitize(
                    target
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .as_ref()
                )
            )
        });
        flows.push((target.clone(), inst));
    } else if mode == "suite" {
        let mut entries: Vec<PathBuf> = fs::read_dir(&target)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension()
                            .map(|x| x == "yaml" || x == "yml")
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_else(|e| {
                eprintln!("sensei: {e}");
                std::process::exit(2)
            });
        entries.sort();
        for p in entries {
            let inst = format!(
                "sensei-{}",
                sanitize(p.file_stem().unwrap_or_default().to_string_lossy().as_ref())
            );
            flows.push((p, inst));
        }
    } else {
        eprintln!("sensei: unknown mode {mode}");
        std::process::exit(2);
    }

    let mut results: Vec<FlowResult> = Vec::new();
    let suite_start = Instant::now();
    for (path, instance) in &flows {
        println!(
            "== {} (instance {})",
            path.file_name().unwrap_or_default().to_string_lossy(),
            instance
        );
        let mut passes = 0;
        for run in 0..repeat {
            if repeat > 1 {
                println!(" -- run {}/{}", run + 1, repeat);
            }
            let r = run_flow(
                path,
                &apk,
                instance,
                fresh,
                timeout,
                shots.clone(),
                repeat > 1,
                record.clone(),
                suite_start,
                &env_extra,
            );
            if r.status == "PASS" {
                passes += 1;
            }
            if repeat > 1 {
                println!(
                    "    {} {:.0} ms{}",
                    r.status,
                    r.total_ms,
                    r.failure
                        .as_ref()
                        .map(|f| format!("  ({f})"))
                        .unwrap_or_default()
                );
            }
            if run + 1 == repeat {
                let mut final_r = r;
                if repeat > 1 {
                    final_r.status = if passes == repeat {
                        "PASS".into()
                    } else {
                        "FLAKY".into()
                    };
                    final_r.failure = if passes == repeat {
                        None
                    } else {
                        Some(format!("{passes}/{repeat} runs passed"))
                    };
                    println!("    flake: {}/{} passed", passes, repeat);
                }
                println!(
                    "{} {} {:.0} ms ({} steps, {} calls)",
                    final_r.status,
                    final_r.flow,
                    final_r.total_ms,
                    final_r.steps.len(),
                    final_r.calls
                );
                results.push(final_r);
            }
        }
    }

    let total: f64 = results.iter().map(|r| r.total_ms).sum();
    let passed = results.iter().filter(|r| r.status == "PASS").count();
    println!(
        "\n== sensei suite: {passed}/{} flows passed, {:.1} s total (wall {:.1} s)",
        results.len(),
        total / 1000.0,
        suite_start.elapsed().as_millis() as f64 / 1000.0
    );

    if let Some(out) = json_out {
        let body = format!(
            "{{\"flows\":[{}],\"passed\":{},\"total\":{},\"total_ms\":{:.0}}}",
            results
                .iter()
                .map(|r| r.to_json())
                .collect::<Vec<_>>()
                .join(","),
            passed,
            results.len(),
            total
        );
        if let Err(e) = fs::write(&out, body) {
            eprintln!("sensei: write {out}: {e}");
        }
    }

    let failed = results.iter().any(|r| r.status != "PASS");
    std::process::exit(if failed { 1 } else { 0 });
}
