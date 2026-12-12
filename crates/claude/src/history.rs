use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use accio_provider::{read_json, session, History, Past};
use anyhow::{Context, Result};
use chrono::DateTime;
use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::Value;

/// Session and transcript aggregation across accounts/profiles/providers

const TAIL: u64 = 4096;
const LOCAL_COMMANDS: &[&str] = &[
    "clear", "copy", "effort", "login", "logout", "model", "config", "help", "status", "cost",
    "exit", "quit", "resume", "fast", "mcp", "permissions", "memory", "compact", "context",
];

// Profile
#[derive(Clone, Debug, Default)]
pub struct Known {
    pub name: String,
    pub org: Option<String>,
    pub email: Option<String>,
    pub endpoint: Option<String>,
}

struct Found {
    path: PathBuf,
    id: String,
    bytes: u64,
    modified: i64,
    label: Option<String>,
    isolated: bool,
    running: bool,
}

pub fn job(home: PathBuf, sessions: PathBuf, stores: PathBuf, known: Vec<Known>) -> History {
    Box::new(move |sink| {
        let mut found = transcripts(&home, None, false);
        for dir in subdirs(&sessions) {
            let label = label(&dir, &stores, &known);
            found.extend(transcripts(&dir, label, true));
        }
        for found in fresh(found) {
            if let Some(past) = read(&found, &known) {
                sink(past);
            }
        }
    })
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect()
}

fn transcripts(home: &Path, label: Option<String>, isolated: bool) -> Vec<Found> {
    let projects = subdirs(&home.join("projects"));
    if projects.is_empty() {
        return Vec::new();
    }
    let running: HashSet<String> = crate::live::records(home)
        .into_iter()
        .filter_map(|record| record.session_id)
        .collect();
    let mut found = Vec::new();
    for path in projects
        .iter()
        .filter_map(|project| fs::read_dir(project).ok())
        .flat_map(|entries| entries.flatten().map(|e| e.path()))
    {
        let id = match path.file_stem().and_then(|s| s.to_str()) {
            Some(id) if path.extension().is_some_and(|e| e == "jsonl") => id.to_string(),
            _ => continue,
        };
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        found.push(Found {
            running: running.contains(&id),
            path,
            id,
            bytes: meta.len(),
            modified,
            label: label.clone(),
            isolated,
        });
    }
    found
}

// Newest first, stale copies of a longer transcript dropped
fn fresh(mut found: Vec<Found>) -> Vec<Found> {
    found.sort_by_key(|f| std::cmp::Reverse((f.bytes, f.modified)));
    let mut kept: Vec<Found> = Vec::new();
    for candidate in found {
        let stale = kept
            .iter()
            .filter(|k| k.id == candidate.id)
            .any(|k| is_prefix(&candidate.path, &k.path).unwrap_or(false));
        if !stale {
            kept.push(candidate);
        }
    }
    kept.sort_by_key(|f| std::cmp::Reverse(f.modified));
    kept
}

// Whether the longer file starts with the shorter
fn is_prefix(shorter: &Path, longer: &Path) -> Result<bool> {
    let len = fs::metadata(shorter)?.len();
    if len > fs::metadata(longer)?.len() {
        return Ok(false);
    }
    let span = len.min(TAIL);
    let read = |path: &Path| -> Result<Vec<u8>> {
        let mut file = fs::File::open(path)?;
        file.seek(SeekFrom::Start(len - span))?;
        let mut buf = vec![0; span as usize];
        file.read_exact(&mut buf)?;
        Ok(buf)
    };
    Ok(read(shorter)? == read(longer)?)
}

// Profile an isolated session directory was prepared for
fn label(dir: &Path, stores: &Path, known: &[Known]) -> Option<String> {
    if let Some(name) = session::marked(dir) {
        return Some(name);
    }
    let env = read_json(&dir.join("accio-settings.json")).and_then(|v| v.get("env").cloned());
    let text = |key: &str| {
        env.as_ref()?
            .get(key)?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if let Some(store) = text("CLAUDE_SECURESTORAGE_CONFIG_DIR").map(PathBuf::from) {
        if store.parent() == Some(stores) {
            return store.file_name().map(|n| n.to_string_lossy().into_owned());
        }
    }
    if let Some(url) = text("ANTHROPIC_BASE_URL") {
        let named = known.iter().find(|k| k.endpoint.as_deref() == Some(&url));
        return Some(named.map_or_else(|| host(&url), |k| k.name.clone()));
    }
    let account = read_json(&dir.join(".claude.json"))?
        .get("oauthAccount")
        .cloned()?;
    let field = |key: &str| account.get(key).and_then(Value::as_str);
    let org = field("organizationUuid").map(str::to_lowercase);
    let email = field("emailAddress");
    known
        .iter()
        .find(|k| (org.is_some() && k.org == org) || (email.is_some() && k.email.as_deref() == email))
        .map(|k| k.name.clone())
        .or_else(|| email.map(str::to_string))
}

fn host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', ':']).next().unwrap_or(rest).to_string()
}

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    cwd: Option<String>,
    #[serde(rename = "gitBranch")]
    branch: Option<String>,
    #[serde(rename = "isSidechain")]
    side: Option<bool>,
    #[serde(rename = "isMeta")]
    meta: Option<bool>,
    #[serde(rename = "isCompactSummary")]
    compact: Option<bool>,
    #[serde(rename = "toolUseResult")]
    result: Option<IgnoredAny>,
    origin: Option<Origin>,
    #[serde(rename = "organizationUuid")]
    org: Option<String>,
    provider: Option<String>,
    attachment: Option<Attachment>,
    #[serde(rename = "lastPrompt")]
    last_prompt: Option<String>,
    #[serde(rename = "aiTitle")]
    ai_title: Option<String>,
    #[serde(rename = "customTitle")]
    custom_title: Option<String>,
    #[serde(rename = "agentName")]
    agent_name: Option<String>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Origin {
    kind: Option<String>,
}

#[derive(Deserialize)]
struct Attachment {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(rename = "organizationUuid")]
    org: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    model: Option<String>,
    usage: Option<Tokens>,
}

// Null fields must not cost the whole line its parse
#[derive(Deserialize, Default)]
struct Tokens {
    input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    iterations: Option<Vec<Tokens>>,
}

impl Tokens {
    fn total(&self) -> u64 {
        [
            self.input_tokens,
            self.cache_creation_input_tokens,
            self.cache_read_input_tokens,
            self.output_tokens,
        ]
        .into_iter()
        .flatten()
        .sum()
    }
}

// Request logs and bookkeeping lines skip the parse
pub fn wanted(line: &[u8]) -> bool {
    const KEPT: &[&str] = &[
        "session-owner",
        "api-request-route",
        "last-prompt",
        "ai-title",
        "custom-title",
        "agent-name",
        "user",
        "assistant",
        "attachment",
        "system",
    ];
    match line.strip_prefix(br#"{"type":""#) {
        Some(rest) => KEPT.iter().any(|kind| {
            rest.strip_prefix(kind.as_bytes())
                .is_some_and(|after| after.first() == Some(&b'"'))
        }),
        None => true,
    }
}

fn read(found: &Found, known: &[Known]) -> Option<Past> {
    let file = fs::File::open(&found.path).ok()?;
    let project = found.path.parent()?.file_name()?.to_str()?.to_string();
    let mut reader = BufReader::with_capacity(1 << 16, file);
    let mut buf = Vec::new();
    let mut past = Past {
        id: found.id.clone(),
        path: found.path.clone(),
        isolated: found.isolated,
        running: found.running,
        bytes: found.bytes,
        ..Past::default()
    };
    let (mut first, mut last) = (None, None);
    let (mut command, mut orgs, mut keyed, mut replied) = (None, Vec::new(), false, false);
    let (mut custom, mut generated, mut agent) = (None, None, None);
    let mut dirs: Vec<String> = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if !wanted(&buf) {
            continue;
        }
        let Ok(line) = serde_json::from_slice::<Line>(&buf) else {
            continue;
        };
        if line.side == Some(true) {
            continue;
        }
        let org = line.org.or_else(|| {
            line.attachment
                .filter(|a| a.kind.as_deref() == Some("credential_org"))
                .and_then(|a| a.org)
        });
        if let Some(org) = org.map(|o| o.to_lowercase()).filter(|o| !o.is_empty()) {
            if !orgs.contains(&org) {
                orgs.push(org);
            }
        }
        keyed |= line.provider.as_deref() == Some("customEndpoint");
        if let Some(prompt) = line.last_prompt {
            past.latest = prompt;
        }
        custom = line.custom_title.or(custom);
        generated = line.ai_title.or(generated);
        agent = line.agent_name.or(agent);
        if let Some(stamp) = line.timestamp {
            first.get_or_insert_with(|| stamp.clone());
            last = Some(stamp);
        }
        if let Some(cwd) = line.cwd.filter(|c| !dirs.contains(c)) {
            dirs.push(cwd);
        }
        if let Some(branch) = line.branch.filter(|b| !b.is_empty()) {
            past.branch = branch;
        }
        let kind = line.kind.as_deref();
        if let Some(message) = line.message.filter(|_| kind == Some("assistant")) {
            replied = true;
            // Last request of a reply holds the context size
            let usage = message.usage.unwrap_or_default();
            let last = usage.iterations.as_ref().and_then(|all| all.last());
            let total = last.unwrap_or(&usage).total();
            if total > 0 {
                past.context = total;
                past.model = message.model.unwrap_or_default();
            }
            continue;
        }
        let human = line.origin.is_none_or(|o| o.kind.as_deref() == Some("human"));
        let hidden = line.meta == Some(true) || line.compact == Some(true);
        let typed = kind == Some("user") && human && !hidden;
        if !typed || line.result.is_some() || !past.prompt.is_empty() {
            continue;
        }
        let text = serde_json::from_slice::<Value>(&buf)
            .ok()
            .and_then(|v| v.pointer("/message/content").and_then(prompt_text));
        match text {
            Some(Typed::Prompt(text)) => past.prompt = text,
            Some(Typed::Command(text)) => {
                command.get_or_insert(text);
            }
            None => {}
        }
    }
    if past.prompt.is_empty() {
        past.prompt = command?;
    }
    if !replied {
        return None;
    }
    let seconds = |stamp: Option<String>| {
        stamp
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|t| t.timestamp())
    };
    past.updated = seconds(last).unwrap_or(found.modified);
    past.started = seconds(first).unwrap_or(past.updated);
    past.title = custom.or(generated).or(agent).unwrap_or_default();
    // Project folder names the directory a resume runs from
    past.dir = dirs
        .iter()
        .find(|dir| slug(dir) == project)
        .or(dirs.first())
        .cloned()
        .unwrap_or_default();
    past.credentials = orgs
        .iter()
        .map(|org| {
            let named = known.iter().find(|k| k.org.as_deref() == Some(org));
            named.map_or_else(|| format!("org {}", &org[..org.len().min(8)]), |k| k.name.clone())
        })
        .collect();
    let endpoint = found.label.clone().filter(|_| keyed || orgs.is_empty());
    let endpoint = endpoint.or_else(|| keyed.then(|| "endpoint".to_string()));
    if let Some(name) = endpoint.filter(|name| !past.credentials.contains(name)) {
        past.credentials.push(name);
    }
    Some(past)
}

pub enum Typed {
    Prompt(String),
    Command(String),
}

// Text the user typed, wrappers and tool results excluded
pub fn prompt_text(content: &Value) -> Option<Typed> {
    let text = match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let kind = |b: &Value| b.get("type").and_then(Value::as_str).map(str::to_string);
            if blocks.iter().any(|b| kind(b).as_deref() == Some("tool_result")) {
                return None;
            }
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => return None,
    };
    let text = text.trim();
    if let Some(name) = tag(text, "command-name") {
        let name = name.trim_start_matches('/');
        if LOCAL_COMMANDS.contains(&name) {
            return None;
        }
        let args = tag(text, "command-args").unwrap_or_default();
        return Some(Typed::Command(format!("/{name} {args}").trim().to_string()));
    }
    if let Some(shell) = tag(text, "bash-input") {
        return Some(Typed::Command(format!("! {shell}")));
    }
    let wrapped = text.starts_with('<')
        && ["<local-command-", "<task-notification>", "<system-reminder>", "<bash-std"]
            .iter()
            .any(|prefix| text.starts_with(prefix));
    if text.is_empty() || wrapped || text.starts_with("[Request interrupted") {
        return None;
    }
    Some(Typed::Prompt(text.to_string()))
}

fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].trim())
}

// Folder claude code files a directory's transcripts under
pub fn slug(dir: &str) -> String {
    dir.chars()
        .flat_map(|c| {
            let dashes = if c.is_ascii_alphanumeric() { 0 } else { c.len_utf16() };
            std::iter::repeat_n('-', dashes).chain((dashes == 0).then_some(c))
        })
        .collect()
}

// Where the conversation ran, when that directory is still there
pub fn origin(past: &Past) -> Option<PathBuf> {
    let dir = Path::new(&past.dir);
    (!past.dir.is_empty() && dir.is_dir()).then(|| dir.to_path_buf())
}

// Directory a resume opens in plus its project folder
pub fn place(past: &Past) -> Result<(Option<PathBuf>, String)> {
    let project = past
        .path
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .context("transcript sits in no project folder")?;
    if let Some(dir) = origin(past).filter(|_| slug(&past.dir) == project) {
        return Ok((Some(dir), project.to_string()));
    }
    let here = std::env::current_dir().context("cant determine the current directory")?;
    let here = here.to_str().context("current directory must be UTF-8")?;
    anyhow::ensure!(
        here.len() <= 200,
        "'{}' is gone and the current directory is too deep to resume from",
        past.dir
    );
    Ok((None, slug(here)))
}

// Places a transcript for resuming, returns the id to use
pub fn import(past: &Past, home: &Path, project: &str) -> Result<String> {
    let folder = home.join("projects").join(project);
    let target = folder.join(format!("{}.jsonl", past.id));
    let same = |a: &Path, b: &Path| match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same(&past.path, &target) {
        return Ok(past.id.clone());
    }
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&folder)
            .with_context(|| format!("cant create {}", folder.display()))?;
    }
    if !target.exists() || is_prefix(&target, &past.path)? {
        copy(&past.path, &target, None)?;
        return Ok(past.id.clone());
    }
    // Diverged copy stays, this one gets a new id
    let id = fresh_id()?;
    copy(
        &past.path,
        &folder.join(format!("{id}.jsonl")),
        Some((&past.id, &id)),
    )?;
    Ok(id)
}

fn copy(from: &Path, to: &Path, rename: Option<(&str, &str)>) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let partial = to.with_extension(format!("accio-tmp-{}", std::process::id()));
    let source = fs::File::open(from).with_context(|| format!("cant read {}", from.display()))?;
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)
        .with_context(|| format!("cant write {}", partial.display()))?;
    let mut reader = BufReader::with_capacity(1 << 16, source);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        match rename {
            Some((old, new)) => out.write_all(&replace(&buf, old.as_bytes(), new.as_bytes()))?,
            None => out.write_all(&buf)?,
        }
    }
    out.flush()?;
    fs::rename(&partial, to).with_context(|| format!("cant replace {}", to.display()))
}

fn replace(line: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.windows(old.len()).position(|w| w == old) {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(new);
        rest = &rest[at + old.len()..];
    }
    out.extend_from_slice(rest);
    out
}

fn fresh_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("cant read random bytes for a session id")?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

// Profiles keyed the way transcripts and session directories name them
pub fn known(profiles: &[(&str, &BTreeMap<String, String>)]) -> Vec<Known> {
    profiles
        .iter()
        .map(|(name, files)| {
            let account = files
                .get("oauth_account")
                .and_then(|a| serde_json::from_str::<Value>(a).ok());
            let field = |key: &str| {
                account
                    .as_ref()?
                    .get(key)?
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let endpoint = files
                .iter()
                .filter(|(k, _)| k.starts_with("merge:") && k.ends_with("/settings.json"))
                .filter_map(|(_, body)| serde_json::from_str::<Value>(body).ok())
                .find_map(|doc| {
                    doc.pointer("/env/ANTHROPIC_BASE_URL")?
                        .as_str()
                        .map(str::to_string)
                });
            Known {
                name: name.to_string(),
                org: field("organizationUuid").map(|o| o.to_lowercase()),
                email: field("emailAddress"),
                endpoint,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn root(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("accio-history-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(home: &Path, project: &str, id: &str, lines: &[Value]) -> PathBuf {
        let folder = home.join("projects").join(project);
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!("{id}.jsonl"));
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        fs::write(&path, body).unwrap();
        path
    }

    fn said(n: usize, text: &str, cwd: &str) -> Vec<Value> {
        vec![
            json!({"parentUuid": null, "type": "user", "uuid": format!("u{n}"), "cwd": cwd,
                "gitBranch": "main", "timestamp": format!("2026-12-0{n}T10:00:00.000Z"),
                "message": {"role": "user", "content": text}}),
            json!({"parentUuid": format!("u{n}"), "type": "assistant", "uuid": format!("a{n}"),
                "timestamp": format!("2026-12-0{n}T10:05:00.000Z"),
                "message": {"model": "claude-x", "content": [{"type": "text", "text": "ok"}],
                    "usage": {"input_tokens": 10, "cache_read_input_tokens": 1000 * n,
                        "cache_creation_input_tokens": 5, "output_tokens": 7}}}),
        ]
    }

    fn collect(home: &Path, sessions: &Path, known: Vec<Known>) -> Vec<Past> {
        let mut seen = Vec::new();
        job(home.to_path_buf(), sessions.to_path_buf(), home.join("accounts"), known)(
            &mut |past| seen.push(past),
        );
        seen
    }

    #[test]
    fn a_transcript_lists_with_its_prompt_credentials_and_context() {
        let r = root("read");
        let (home, sessions) = (r.join("live"), r.join("sessions"));
        let mut lines = vec![
            json!({"type": "api-request-blob", "aiTitle": "never parsed"}),
            json!({"type": "session-owner", "organizationUuid": "ORG-1"}),
            json!({"type": "user", "uuid": "c", "message": {"content":
                "<command-name>/clear</command-name>"}}),
            json!({"type": "user", "uuid": "m", "isMeta": true, "message": {"content": "caveat"}}),
        ];
        lines.extend(said(1, "first thing asked", "/work/app"));
        lines.extend(said(2, "second thing asked", "/work/app"));
        lines.push(json!({"parentUuid": "a2", "type": "assistant", "uuid": "a3", "isSidechain": null,
            "message": {"model": "claude-y", "usage": {"input_tokens": null, "iterations": null}}}));
        lines.push(json!({"parentUuid": "a3", "type": "assistant", "uuid": "a4",
            "message": {"model": "claude-z", "usage": {"input_tokens": 9000, "iterations": [
                {"input_tokens": 4000, "output_tokens": 2}, {"input_tokens": 3000, "output_tokens": 22}]}}}));
        lines.push(json!({"type": "session-owner", "organizationUuid": "org-9"}));
        lines.push(json!({"type": "ai-title", "aiTitle": "Parser fix"}));
        lines.push(json!({"type": "last-prompt", "lastPrompt": "second thing asked"}));
        write(&home, "-work-app", "s1", &lines);

        let keyed = sessions.join("111-1-0");
        let mut lines = vec![json!({"type": "api-request-route", "provider": "customEndpoint"})];
        lines.extend(said(3, "asked on a key", "/work/other"));
        write(&keyed, "-work-other", "s2", &lines);
        session::mark(&keyed, "ghostnet").unwrap();
        write(&keyed, "-work-other", "s3", &[json!({"type": "user", "uuid": "x",
            "message": {"content": "never answered"}})]);

        let known = vec![Known {
            name: "work".into(),
            org: Some("org-1".into()),
            ..Known::default()
        }];
        let seen = collect(&home, &sessions, known);
        assert_eq!(seen.len(), 2, "an unanswered session is nothing to pick up");
        let live = seen.iter().find(|p| p.id == "s1").unwrap();
        assert_eq!(live.prompt, "first thing asked");
        assert_eq!(live.latest, "second thing asked");
        assert_eq!(live.title, "Parser fix");
        assert_eq!(live.credentials, ["work", "org org-9"]);
        assert_eq!((live.context, live.model.as_str()), (3022, "claude-z"));
        assert_eq!((live.dir.as_str(), live.branch.as_str()), ("/work/app", "main"));
        assert_eq!(live.updated - live.started, 86_700);
        assert!(!live.isolated && !live.running);
        let private = seen.iter().find(|p| p.id == "s2").unwrap();
        assert_eq!(private.credentials, ["ghostnet"]);
        assert!(private.isolated);
    }

    #[test]
    fn session_directories_name_their_profile_by_marker_store_or_endpoint() {
        let r = root("label");
        let stores = r.join("accounts");
        let known = vec![Known {
            name: "glm".into(),
            endpoint: Some("https://api.z.ai/anthropic".into()),
            ..Known::default()
        }];
        let settings = |dir: &Path, env: Value| {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("accio-settings.json"), json!({"env": env}).to_string()).unwrap();
        };
        let stored = r.join("a");
        settings(&stored, json!({"CLAUDE_SECURESTORAGE_CONFIG_DIR": stores.join("nick")}));
        assert_eq!(label(&stored, &stores, &known).as_deref(), Some("nick"));
        let keyed = r.join("b");
        settings(&keyed, json!({"CLAUDE_SECURESTORAGE_CONFIG_DIR": keyed,
            "ANTHROPIC_BASE_URL": "https://api.z.ai/anthropic"}));
        assert_eq!(label(&keyed, &stores, &known).as_deref(), Some("glm"));
        let unsaved = r.join("c");
        settings(&unsaved, json!({"ANTHROPIC_BASE_URL": "http://10.0.0.2:8484/v1"}));
        assert_eq!(label(&unsaved, &stores, &known).as_deref(), Some("10.0.0.2"));
        session::mark(&unsaved, "renamed").unwrap();
        assert_eq!(label(&unsaved, &stores, &known).as_deref(), Some("renamed"));
        assert_eq!(label(&r.join("missing"), &stores, &known), None);
    }

    #[test]
    fn a_copy_resumes_elsewhere_and_a_diverged_one_keeps_both_conversations() {
        let r = root("import");
        let (home, sessions) = (r.join("live"), r.join("sessions"));
        let old = said(1, "start here", "/work/app");
        let source = write(&home, "-work-app", "aaaa-1", &old);
        let private = sessions.join("222-2-0");
        let picked = Past {
            id: "aaaa-1".into(),
            path: source.clone(),
            ..Past::default()
        };
        assert_eq!(import(&picked, &home, "-work-app").unwrap(), "aaaa-1");
        assert_eq!(import(&picked, &private, "-work-app").unwrap(), "aaaa-1");
        let copy = private.join("projects/-work-app/aaaa-1.jsonl");
        assert_eq!(fs::read(&copy).unwrap(), fs::read(&source).unwrap());
        assert_eq!(collect(&home, &sessions, Vec::new()).len(), 1, "an equal copy is hidden");

        let mut longer = old.clone();
        longer.extend(said(2, "went on in private", "/work/app"));
        longer.push(json!({"type": "last-prompt", "sessionId": "aaaa-1"}));
        write(&private, "-work-app", "aaaa-1", &longer);
        let seen = collect(&home, &sessions, Vec::new());
        assert_eq!(seen.len(), 1, "the longer copy stands for both");
        assert!(seen[0].isolated);
        assert_eq!(import(&seen[0], &home, "-work-app").unwrap(), "aaaa-1");
        assert_eq!(fs::read(&source).unwrap(), fs::read(&copy).unwrap());

        let mut forked = old.clone();
        forked.extend(said(3, "went another way", "/work/app"));
        write(&home, "-work-app", "aaaa-1", &forked);
        let seen = collect(&home, &sessions, Vec::new());
        assert_eq!(seen.len(), 2, "diverged copies are two conversations");
        let private_copy = seen.iter().find(|p| p.isolated).unwrap();
        let id = import(private_copy, &home, "-work-app").unwrap();
        assert_ne!(id, "aaaa-1");
        assert_eq!(id.len(), 36);
        let body = fs::read_to_string(home.join(format!("projects/-work-app/{id}.jsonl"))).unwrap();
        assert!(body.contains("went on in private"));
        assert!(body.contains(&format!("\"sessionId\":\"{id}\"")));
        assert!(!body.contains("aaaa-1"));
        assert!(fs::read_to_string(&source).unwrap().contains("went another way"));

        assert_eq!(slug("/Users/n.h/my code"), "-Users-n-h-my-code");
        let here = std::env::current_dir().unwrap();
        assert_eq!(place(&picked).unwrap(), (None, slug(here.to_str().unwrap())));
    }
}
