use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use accio_provider::Past;
use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use serde::Deserialize;
use serde_json::Value;

use crate::history::{prompt_text, wanted, Typed};

/// Compaction using rust instead of ai, so we can optionally summarize a session before handing it to llm, instead of entire transcript

const OPENING: &str = "This session continues an earlier Claude Code conversation.";
const BUDGET: usize = 90_000;
const FRESH: usize = 12;
const TRACED: usize = 40;
const LISTED: usize = 80;

// Trim slots, two count steps and two count turns
const QUIET: usize = 0;
const FOLDED: usize = 1;
const BRIEF: usize = 2;
const GONE: usize = 3;

const SILENT: &[&str] = &[
    "ToolSearch", "ListAgents", "TodoWrite", "TaskCreate", "TaskUpdate", "TaskList", "TaskGet",
    "TaskStop", "TaskOutput",
];
const KEYWORDS: &[&str] = &["do", "then", "else", "elif", "if", "while", "until", "time", "!"];
const LOOKERS: &[&str] = &[
    "cat", "head", "tail", "less", "ls", "tree", "find", "grep", "egrep", "fgrep", "rg", "wc",
    "stat", "file", "du", "sed", "awk", "cut", "sort", "uniq", "tr", "nl", "jq", "diff", "which",
    "pwd", "echo", "printf", "cd", "true", "test", "[", "for", "done", "fi", "read", "sleep",
];
const SUBLOOKS: &[(&str, &[&str])] = &[
    ("git", &[
        "status", "diff", "log", "show", "ls-files", "blame", "rev-parse", "check-ignore", "grep",
        "describe", "branch", "remote",
    ]),
    ("go", &["list", "version", "env", "doc"]),
    ("cargo", &["metadata", "tree"]),
];

#[derive(Deserialize)]
struct Link {
    uuid: Option<String>,
    #[serde(rename = "parentUuid")]
    parent: Option<String>,
    #[serde(rename = "isSidechain")]
    side: Option<bool>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Default)]
struct Turn {
    stamp: String,
    prompt: String,
    steps: Vec<Step>,
}

enum Step {
    Said(String),
    Tool(Call),
    Halt,
}

#[derive(Clone, Copy, PartialEq)]
enum Keep {
    Nothing,
    Tail,
    Report,
    Answer,
}

struct Call {
    name: String,
    line: String,
    key: String,
    keep: Keep,
    body: String,
    done: bool,
    failed: bool,
}

#[derive(Default)]
struct Touch {
    reads: usize,
    edits: usize,
    writes: usize,
}

#[derive(Default)]
struct Record {
    summary: Option<String>,
    turns: Vec<Turn>,
    calls: HashMap<String, (usize, usize)>,
    reports: HashMap<String, String>,
    files: Vec<(String, Touch)>,
    todos: Option<Value>,
    created: HashMap<String, String>,
    tasks: Vec<(String, String, String)>,
    plan: Option<String>,
}

pub fn compose(past: &Past) -> Result<String> {
    let mut record = Record::default();
    for (main, entry) in branch(&past.path)? {
        record.take(&entry, main);
    }
    anyhow::ensure!(
        !record.turns.is_empty() || record.summary.is_some(),
        "nothing to hand off in {}",
        past.path.display()
    );
    Ok(record.render(past))
}

// Entries behind the newest message, back to any compaction
fn branch(path: &Path) -> Result<Vec<(bool, Value)>> {
    let file = fs::File::open(path).with_context(|| format!("cant read {}", path.display()))?;
    let mut reader = BufReader::with_capacity(1 << 16, file);
    let mut known: HashMap<String, (Option<String>, usize)> = HashMap::new();
    let mut spans: Vec<(u64, usize, bool)> = Vec::new();
    let (mut buf, mut offset, mut leaf) = (Vec::new(), 0u64, None);
    loop {
        buf.clear();
        let read = reader.read_until(b'\n', &mut buf)?;
        if read == 0 {
            break;
        }
        let start = offset;
        offset += read as u64;
        if !wanted(&buf) {
            continue;
        }
        let Ok(link) = serde_json::from_slice::<Link>(&buf) else {
            continue;
        };
        let Some(uuid) = link.uuid.filter(|_| link.side != Some(true)) else {
            continue;
        };
        let spoken = matches!(link.kind.as_deref(), Some("user" | "assistant"));
        known.insert(uuid.clone(), (link.parent, spans.len()));
        spans.push((start, read, spoken));
        leaf = Some(uuid);
    }
    let mut main = vec![false; spans.len()];
    for _ in 0..spans.len() {
        let Some((parent, at)) = leaf.take().and_then(|id| known.get(&id)) else {
            break;
        };
        main[*at] = true;
        leaf = parent.clone();
    }
    let mut file = reader.into_inner();
    let mut entries = Vec::new();
    for (&(start, len, spoken), &main) in spans.iter().zip(&main) {
        if !main && !spoken {
            continue;
        }
        let mut line = vec![0; len];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut line)?;
        if let Ok(entry) = serde_json::from_slice::<Value>(&line) {
            entries.push((main, entry));
        }
    }
    let reply = |entry: &Value| entry.pointer("/message/id").and_then(Value::as_str).map(str::to_string);
    let replies: HashSet<String> = entries
        .iter()
        .filter(|(main, _)| *main)
        .filter_map(|(_, entry)| reply(entry))
        .collect();
    // Parallel tool calls hang off the chain with their results
    entries.retain(|(main, entry)| {
        *main
            || entry.get("type").and_then(Value::as_str) == Some("user")
            || reply(entry).is_some_and(|id| replies.contains(&id))
    });
    Ok(entries)
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

// Longest start under a width, cut between words
fn prefix(text: &str, width: usize) -> &str {
    if text.len() <= width {
        return text;
    }
    let mut end = width;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let cut = &text[..end];
    let at = cut
        .rfind('\n')
        .filter(|at| *at >= end / 2)
        .or_else(|| cut.rfind(|c: char| c.is_ascii_whitespace()).filter(|at| *at >= end / 2))
        .unwrap_or(end);
    &text[..at]
}

fn suffix(text: &str, width: usize) -> &str {
    if text.len() <= width {
        return text;
    }
    let mut start = text.len() - width;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let cut = &text[start..];
    let at = cut
        .find('\n')
        .filter(|at| *at <= cut.len() / 2)
        .or_else(|| cut.find(|c: char| c.is_ascii_whitespace()).filter(|at| *at <= cut.len() / 2))
        .map_or(0, |at| at + 1);
    &cut[at..]
}

// Both ends of a long text with the cut counted
fn excerpt(text: &str, head: usize, tail: usize) -> String {
    let text = text.trim();
    if text.len() <= head + tail + 200 {
        return text.to_string();
    }
    let (start, end) = (prefix(text, head), suffix(text, tail));
    let lost = text.len() - start.len() - end.len();
    let cut = format!("{}\n[... {lost} characters left out ...]\n{}", start.trim_end(), end.trim_start());
    cut.trim_end().to_string()
}

fn clip(text: &str, width: usize) -> String {
    let kept = prefix(text, width);
    if kept.len() == text.len() {
        return text.to_string();
    }
    format!("{} [+{} chars]", kept.trim_end(), text.len() - kept.len())
}

fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// Closing lines of an output, never part of one
fn last(text: &str, lines: usize, width: usize) -> String {
    let all: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty() && !line.starts_with("Shell cwd was reset"))
        .collect();
    let (mut kept, mut size) = (Vec::new(), 0);
    for line in all.iter().rev().take(lines) {
        let line = clip(line, 300);
        if size + line.len() > width && !kept.is_empty() {
            break;
        }
        size += line.len();
        kept.push(line);
    }
    if kept.len() < all.len() {
        kept.push(format!("[{} earlier lines left out]", all.len() - kept.len()));
    }
    kept.reverse();
    kept.join("\n")
}

// Where an oversized output went instead of the transcript
fn saved(text: &str) -> Option<&str> {
    let rest = text.trim_start().strip_prefix("<persisted-output>")?;
    rest.split_once("saved to: ")?.1.lines().next()
}

// Sender and body of a subagent report, delivery frame removed
fn handback(text: &str) -> Option<(String, String)> {
    let (agent, rest) = text.strip_prefix("<agent-message from=\"")?.split_once("\">")?;
    let body = rest.split_once("The report follows:").map_or(rest, |(_, body)| body);
    let body = body.rsplit_once("</agent-message>").map_or(body, |(body, _)| body);
    let lines: Vec<&str> = body.lines().map(|l| l.strip_prefix("  ").unwrap_or(l)).collect();
    Some((agent.to_string(), lines.join("\n").trim().to_string()))
}

fn local(stamp: &str) -> String {
    DateTime::parse_from_rfc3339(stamp)
        .map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

// Simple commands of a shell line, split outside quotes
fn pieces(command: &str) -> Vec<String> {
    let (mut all, mut piece, mut quote, mut escaped) = (Vec::new(), String::new(), None, false);
    for c in command.chars() {
        match (quote, c) {
            _ if escaped => {
                escaped = false;
                piece.push(c);
            }
            (Some(open), _) if open == c => quote = None,
            (Some('\''), _) => piece.push(c),
            (_, '\\') => escaped = true,
            (Some(_), _) => piece.push(c),
            (None, '\'' | '"') => quote = Some(c),
            (None, '&') if piece.ends_with('>') => piece.push(c),
            (None, '|' | '&' | ';' | '\n' | '(' | ')' | '`') => all.push(std::mem::take(&mut piece)),
            (None, _) => piece.push(c),
        }
    }
    all.push(piece);
    all
}

// Read-only commands, their output can be had again
fn looks(command: &str) -> bool {
    let assigns = |word: &str| {
        let name = word.split_once('=').map_or("", |(name, _)| name);
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    pieces(command).iter().all(|piece| {
        let mut words = piece
            .split_whitespace()
            .skip_while(|word| KEYWORDS.contains(word) || assigns(word));
        let Some(program) = words.next().map(|word| word.rsplit('/').next().unwrap_or(word)) else {
            return true;
        };
        let sub = words.find(|word| !word.starts_with('-')).unwrap_or_default();
        match SUBLOOKS.iter().find(|(name, _)| *name == program) {
            Some((_, subs)) => subs.contains(&sub),
            None if program == "sed" => !piece.contains(" -i"),
            None if program == "find" => !piece.contains(" -delete") && !piece.contains(" -exec"),
            None => LOOKERS.contains(&program),
        }
    })
}

// Whole command on one line, heredoc bodies counted not shown
fn shown(command: &str, about: &str) -> String {
    let lines: Vec<&str> = command.trim().lines().collect();
    let open = lines.iter().position(|line| line.contains("<<"));
    let open = open.map_or(lines.len(), |at| at + 1);
    let whole = flat(&lines[..open].join(" "));
    if open == lines.len() && whole.len() <= 600 {
        return whole;
    }
    // A cut command cannot rerun, its purpose says more
    let kept = prefix(&whole, if about.is_empty() { 600 } else { 200 });
    let mut cut = Vec::new();
    if kept.len() < whole.len() {
        cut.push(format!("+{} chars", whole.len() - kept.len()));
    }
    if open < lines.len() {
        cut.push(format!("+{} lines", lines.len() - open));
    }
    cut.extend((!about.is_empty()).then(|| flat(about)));
    format!("{} [{}]", kept.trim_end(), cut.join(", "))
}

// Files a read-only command named that exist on disk
fn named(command: &str, cwd: &str) -> Vec<String> {
    let found = |word: &str| {
        let path: PathBuf = Path::new(cwd).join(word).components().collect();
        path.is_file().then(|| path.to_string_lossy().into_owned())
    };
    pieces(command)
        .iter()
        .flat_map(|piece| piece.split_whitespace().skip(1))
        .filter(|word| !word.starts_with('-') && word.contains(['/', '.']))
        .filter_map(found)
        .collect()
}

fn target(input: &Value) -> &str {
    ["file_path", "notebook_path", "path"]
        .iter()
        .find_map(|key| input.get(*key)?.as_str())
        .unwrap_or_default()
}

// Line, repeat key and output kept per tool call
fn describe(name: &str, input: &Value) -> (String, String, Keep) {
    let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or_default();
    let number = |key: &str| input.get(key).and_then(Value::as_u64);
    let lines = |key: &str| text(key).lines().count();
    let path = target(input);
    let none = String::new();
    match name {
        "Read" => {
            let span = match (number("offset"), number("limit")) {
                (Some(from), Some(count)) => format!(" lines {from}-{}", from + count.saturating_sub(1)),
                (Some(from), None) => format!(" from line {from}"),
                (None, Some(count)) => format!(" lines 1-{count}"),
                (None, None) => none.clone(),
            };
            (format!("Read {path}{span}"), none, Keep::Nothing)
        }
        "Edit" | "MultiEdit" | "NotebookEdit" => {
            let (cut, added) = (lines("old_string"), lines("new_string"));
            (format!("{name} {path} (-{cut} +{added} lines)"), none, Keep::Nothing)
        }
        "Write" => (format!("Write {path} ({} lines)", lines("content")), none, Keep::Nothing),
        "Bash" | "Monitor" => {
            let command = text("command");
            let keep = if looks(command) { Keep::Nothing } else { Keep::Tail };
            (format!("{name}: {}", shown(command, text("description"))), flat(command), keep)
        }
        "Grep" | "Glob" => {
            let scope = if path.is_empty() { none.clone() } else { format!(" in {path}") };
            (format!("{name} {}{scope}", clip(&flat(text("pattern")), 300)), none, Keep::Nothing)
        }
        "WebFetch" | "WebSearch" => {
            let what = [text("url"), text("query")].join("");
            (format!("{name} {}", clip(&flat(&what), 400)), none, Keep::Nothing)
        }
        "Agent" | "Task" => {
            let what = clip(&flat(text("description")), 200);
            (format!("Agent {}: {what}", text("subagent_type")), none, Keep::Report)
        }
        "AskUserQuestion" | "ExitPlanMode" => (name.to_string(), none, Keep::Answer),
        _ => (format!("{name} {}", clip(&flat(&input.to_string()), 300)), none, Keep::Tail),
    }
}

impl Record {
    fn turn(&mut self) -> usize {
        if self.turns.is_empty() {
            self.turns.push(Turn::default());
        }
        self.turns.len() - 1
    }

    fn touch(&mut self, path: &str) -> &mut Touch {
        let at = match self.files.iter().position(|(p, _)| p == path) {
            Some(at) => at,
            None => {
                self.files.push((path.to_string(), Touch::default()));
                self.files.len() - 1
            }
        };
        &mut self.files[at].1
    }

    fn take(&mut self, entry: &Value, main: bool) {
        let flag = |key: &str| entry.get(key).and_then(Value::as_bool) == Some(true);
        let kind = entry.get("type").and_then(Value::as_str);
        if kind == Some("attachment") {
            return self.queued(entry);
        }
        let Some(content) = entry.pointer("/message/content") else {
            return;
        };
        match kind {
            Some("assistant") => {
                self.reply(content, entry.get("cwd").and_then(Value::as_str).unwrap_or_default())
            }
            Some("user") if !main => self.results(content),
            Some("user") if flag("isCompactSummary") => {
                self.summary = Some(text_of(content));
                self.turns.clear();
                self.calls.clear();
            }
            Some("user") => {
                self.results(content);
                if text_of(content).trim_start().starts_with("[Request interrupted") {
                    let at = self.turn();
                    return self.turns[at].steps.push(Step::Halt);
                }
                let human = entry
                    .pointer("/origin/kind")
                    .and_then(Value::as_str)
                    .is_none_or(|kind| kind == "human");
                if flag("isMeta") || !human || entry.get("toolUseResult").is_some() {
                    return;
                }
                self.ask(content, entry.get("timestamp").and_then(Value::as_str));
            }
            _ => {}
        }
    }

    fn ask(&mut self, content: &Value, stamp: Option<&str>) {
        if let Some(Typed::Prompt(prompt) | Typed::Command(prompt)) = prompt_text(content) {
            self.turns.push(Turn {
                stamp: stamp.map(local).unwrap_or_default(),
                prompt,
                steps: Vec::new(),
            });
        }
    }

    // Prompts typed mid turn and reports subagents sent back
    fn queued(&mut self, entry: &Value) {
        let field = |path: &str| entry.pointer(path).and_then(Value::as_str);
        let Some(prompt) = entry
            .pointer("/attachment/prompt")
            .filter(|_| field("/attachment/type") == Some("queued_command"))
        else {
            return;
        };
        if let Some((agent, report)) = prompt.as_str().and_then(handback) {
            self.reports.insert(agent, excerpt(&report, 2500, 1500));
        } else if field("/attachment/origin/kind").is_none_or(|kind| kind == "human") {
            self.ask(prompt, field("/attachment/timestamp").or(field("/timestamp")));
        }
    }

    fn reply(&mut self, content: &Value, cwd: &str) {
        let at = self.turn();
        for block in content.as_array().into_iter().flatten() {
            let field = |key: &str| block.get(key).and_then(Value::as_str).unwrap_or_default();
            match field("type") {
                "text" if !field("text").trim().is_empty() => {
                    self.turns[at].steps.push(Step::Said(field("text").trim().to_string()));
                }
                "tool_use" if !self.calls.contains_key(field("id")) => {
                    let (name, id) = (field("name"), field("id"));
                    let input = block.get("input").cloned().unwrap_or(Value::Null);
                    let text = |key: &str| input.get(key).and_then(Value::as_str);
                    match name {
                        "Read" => self.touch(target(&input)).reads += 1,
                        "Write" => self.touch(target(&input)).writes += 1,
                        "Edit" | "MultiEdit" | "NotebookEdit" => self.touch(target(&input)).edits += 1,
                        "TodoWrite" => self.todos = input.get("todos").cloned().or(self.todos.take()),
                        "TaskCreate" => {
                            let subject = text("subject").unwrap_or_default().to_string();
                            self.created.insert(id.to_string(), subject);
                        }
                        "TaskUpdate" => {
                            let task = self.tasks.iter_mut().find(|t| Some(t.0.as_str()) == text("taskId"));
                            if let (Some(task), Some(status)) = (task, text("status")) {
                                task.2 = status.to_string();
                            }
                        }
                        "ExitPlanMode" => self.plan = text("plan").map(str::to_string).or(self.plan.take()),
                        "Bash" => {
                            let command = text("command").filter(|c| !c.contains("<<") && looks(c));
                            for path in command.map(|c| named(c, cwd)).unwrap_or_default() {
                                self.touch(&path).reads += 1;
                            }
                        }
                        _ => {}
                    }
                    if SILENT.contains(&name) {
                        continue;
                    }
                    let (line, key, keep) = describe(name, &input);
                    let step = self.turns[at].steps.len();
                    self.calls.insert(id.to_string(), (at, step));
                    self.turns[at].steps.push(Step::Tool(Call {
                        name: name.to_string(),
                        line,
                        key,
                        keep,
                        body: String::new(),
                        done: false,
                        failed: false,
                    }));
                }
                _ => {}
            }
        }
    }

    fn results(&mut self, content: &Value) {
        for block in content.as_array().into_iter().flatten() {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let id = block.get("tool_use_id").and_then(Value::as_str).unwrap_or_default();
            let text = block.get("content").map(text_of).unwrap_or_default();
            if let Some(subject) = self.created.remove(id) {
                let number = text.split_once('#').map_or("", |(_, rest)| rest);
                let number = number.chars().take_while(char::is_ascii_digit).collect();
                self.tasks.push((number, subject, "pending".to_string()));
                continue;
            }
            let Some(&(turn, step)) = self.calls.get(id) else {
                continue;
            };
            let Some(Step::Tool(call)) = self.turns.get_mut(turn).and_then(|t| t.steps.get_mut(step))
            else {
                continue;
            };
            call.done = true;
            call.failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
            // A refusal and its reason outlive every cut
            if text.starts_with("The user doesn't want to proceed") {
                let why = text.split_once("the user said:").map_or("", |(_, why)| why);
                (call.keep, call.failed, call.body) = (Keep::Answer, false, excerpt(why, 1500, 500));
                call.line += " (the user refused this)";
                continue;
            }
            call.body = match (call.failed, call.keep) {
                (false, Keep::Nothing) => String::new(),
                (false, Keep::Answer) => excerpt(&text, 1500, 500),
                (false, Keep::Report) => {
                    let (inline, agent) = text.split_once("agentId: ").unwrap_or((&text, ""));
                    call.key = agent.chars().take_while(char::is_ascii_alphanumeric).collect();
                    let notice = ["Async agent launched", "This agent's report was delivered"];
                    match notice.iter().any(|n| inline.trim_start().starts_with(n)) {
                        true => String::new(),
                        false => excerpt(inline, 2500, 1500),
                    }
                }
                (failed, _) => match saved(&text) {
                    Some(path) => format!("[full output saved to {path}]"),
                    None if failed => last(&text, 15, 1000),
                    None => last(&text, 10, 600),
                },
            };
        }
    }

    // Each repeated command keeps output for its final run only
    fn final_runs(&self) -> HashMap<&str, (usize, usize)> {
        let mut runs = HashMap::new();
        for (t, turn) in self.turns.iter().enumerate() {
            for (s, step) in turn.steps.iter().enumerate() {
                if let Step::Tool(call) = step {
                    if call.keep != Keep::Report && !call.key.is_empty() {
                        runs.insert(call.key.as_str(), (t, s));
                    }
                }
            }
        }
        runs
    }

    fn turn_text(
        &self,
        at: usize,
        first: usize,
        trim: &[usize; 4],
        runs: &HashMap<&str, (usize, usize)>,
    ) -> String {
        let turn = &self.turns[at];
        let brief = at < trim[BRIEF];
        let mut out = String::new();
        if !turn.prompt.is_empty() {
            let nested = turn.prompt.starts_with(OPENING);
            let (head, tail) = match (nested, brief) {
                (false, false) => (9000, 3000),
                (false, true) => (3000, 1000),
                (true, false) => (4000, 8000),
                (true, true) => (1000, 3000),
            };
            let note = if nested { " (the handoff record this conversation began from)" } else { "" };
            let prompt = excerpt(&turn.prompt, head, tail);
            out += &format!("[user {}] {}{note}\n{prompt}\n\n", at + 1, turn.stamp);
        }
        let closing = turn.steps.len().checked_sub(1);
        let closing = closing.filter(|&s| matches!(turn.steps[s], Step::Said(_)));
        let mut tally: Vec<(&str, usize)> = Vec::new();
        let flush = |tally: &mut Vec<(&str, usize)>, out: &mut String| {
            if !tally.is_empty() {
                let names: Vec<String> = tally.drain(..).map(|(n, c)| format!("{n} x{c}")).collect();
                *out += &format!("[assistant ran {}]\n", names.join(", "));
            }
        };
        for (s, step) in turn.steps.iter().enumerate() {
            let folded = brief || first + s < trim[FOLDED];
            let hidden = |call: &Call| match call.keep {
                Keep::Answer => false,
                Keep::Report => brief,
                _ => folded,
            };
            match step {
                Step::Tool(call) if hidden(call) => {
                    match tally.iter_mut().find(|(name, _)| *name == call.name) {
                        Some((_, count)) => *count += 1,
                        None => tally.push((&call.name, 1)),
                    }
                    continue;
                }
                Step::Said(_) if brief && Some(s) != closing => continue,
                _ => flush(&mut tally, &mut out),
            }
            match step {
                Step::Halt => out += "[the user interrupted here]\n",
                Step::Said(text) => {
                    let (head, tail) = match (Some(s) == closing, brief, folded) {
                        (true, false, _) => (6000, 2000),
                        (true, true, _) => (1200, 600),
                        (false, _, false) => (1500, 500),
                        (false, _, true) => (300, 100),
                    };
                    out += &format!("[assistant]\n{}\n", excerpt(text, head, tail));
                }
                Step::Tool(call) => {
                    let status = match (call.done, call.failed) {
                        (false, _) => " (no result recorded)",
                        (true, true) => " (failed)",
                        (true, false) => "",
                    };
                    out += &format!("> {}{status}\n", call.line);
                    let report = self.reports.get(&call.key).filter(|_| call.keep == Keep::Report);
                    let body = report.unwrap_or(&call.body);
                    let quiet = first + s < trim[QUIET] && call.keep != Keep::Answer;
                    let stale = runs.get(call.key.as_str()).is_some_and(|&run| run != (at, s));
                    if quiet && report.is_some() {
                        let (start, agent) = (flat(prefix(body, 300)), &call.key);
                        let rest = format!("the transcript has the rest under agent-message from=\"{agent}\"");
                        out += &format!("  | {start} [{rest}]\n");
                    } else if !quiet && !stale {
                        for line in body.lines() {
                            out += &format!("  | {line}\n");
                        }
                    }
                }
            }
        }
        flush(&mut tally, &mut out);
        out.push('\n');
        out
    }

    fn timeline(&self, trim: &[usize; 4], runs: &HashMap<&str, (usize, usize)>) -> String {
        let (mut out, mut first, mut gap) = (String::new(), 0, 0);
        for (at, turn) in self.turns.iter().enumerate() {
            let start = first;
            first += turn.steps.len();
            if at > 0 && at <= trim[GONE] {
                gap += 1;
                continue;
            }
            if gap > 0 {
                out += &format!("[{gap} turns left out here, the transcript has them]\n\n");
                gap = 0;
            }
            out += &self.turn_text(at, start, trim, runs);
        }
        out
    }

    fn ledger(&self) -> String {
        let mut out = String::new();
        let changed = |t: &Touch| t.edits + t.writes > 0;
        let modified: Vec<String> = self
            .files
            .iter()
            .filter(|(_, t)| changed(t))
            .map(|(path, t)| format!("  {path} ({} edits, {} writes)", t.edits, t.writes))
            .collect();
        let read: Vec<String> = self
            .files
            .iter()
            .filter(|(_, t)| !changed(t))
            .map(|(path, _)| format!("  {path}"))
            .collect();
        for (label, list) in [("files_changed", modified), ("files_read_only", read)] {
            if list.is_empty() {
                continue;
            }
            let skipped = list.len().saturating_sub(LISTED);
            out += &format!("<{label}>\n{}\n", list[skipped..].join("\n"));
            if skipped > 0 {
                out += &format!("  [{skipped} earlier ones left out]\n");
            }
            out += &format!("</{label}>\n\n");
        }
        let mut repeats: Vec<(&str, usize, bool)> = Vec::new();
        for call in self.turns.iter().flat_map(|t| &t.steps).filter_map(|step| match step {
            Step::Tool(call) if call.keep == Keep::Tail && !call.key.is_empty() => Some(call),
            _ => None,
        }) {
            let runs = match repeats.iter().position(|(key, _, _)| *key == call.key) {
                Some(at) => repeats.remove(at).1 + 1,
                None => 1,
            };
            repeats.push((&call.key, runs, call.failed));
        }
        repeats.retain(|(_, runs, _)| *runs > 1);
        if !repeats.is_empty() {
            out += "<commands_repeated>\n";
            for (command, runs, failed) in &repeats[repeats.len().saturating_sub(10)..] {
                let ended = if *failed { ", last run failed" } else { "" };
                out += &format!("  {} (x{runs}{ended})\n", clip(command, 300));
            }
            out += "</commands_repeated>\n\n";
        }
        let todos = self.todos.as_ref().and_then(Value::as_array).into_iter().flatten().map(|todo| {
            let field = |key: &str| todo.get(key).and_then(Value::as_str).unwrap_or_default();
            (field("status"), field("content"))
        });
        let tasks = self.tasks.iter().map(|(_, subject, status)| (status.as_str(), subject.as_str()));
        let list: Vec<String> = todos
            .chain(tasks)
            .filter(|(status, _)| *status != "deleted")
            .map(|(status, what)| format!("  [{status}] {}\n", clip(&flat(what), 200)))
            .collect();
        if !list.is_empty() {
            out += &format!("<todo_list>\n{}</todo_list>\n\n", list.concat());
        }
        if let Some(plan) = &self.plan {
            out += &format!("<plan>\n{}\n</plan>\n\n", excerpt(plan, 3000, 1000));
        }
        out
    }

    // Where things stood when the conversation stopped
    fn ending(&self) -> &'static str {
        match self.turns.last().map(|turn| turn.steps.last()) {
            None => "",
            Some(None) => "The assistant had not answered the last user message.",
            Some(Some(Step::Halt)) => "The user interrupted the assistant and said nothing more.",
            Some(Some(Step::Said(_))) => "It stopped after the assistant's last reply.",
            Some(Some(Step::Tool(call))) if !call.done => {
                "It stopped while the last tool call was still running."
            }
            Some(Some(Step::Tool(_))) => {
                "It stopped after the last tool result, before the assistant replied."
            }
        }
    }

    fn render(&self, past: &Past) -> String {
        let head = format!(
            "{OPENING} A script condensed its transcript into the record below.\n\n\
             <session>\ndirectory: {}\nbranch: {}\nlast active: {}\ntranscript: {}\n</session>\n\n",
            past.dir,
            past.branch,
            DateTime::from_timestamp(past.updated, 0)
                .map(|t| t.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_default(),
            past.path.display(),
        );
        let summary = self.summary.as_ref().map_or(String::new(), |summary| {
            format!(
                "<earlier_summary>\n{}\n</earlier_summary>\n\n",
                excerpt(summary, 12000, 4000)
            )
        });
        let stop = self.ending();
        let tail = format!(
            "{}{stop}{}Pick up where this left off.\n\
             - Files on disk are the truth. Shell commands and subagents may have changed some not \
             listed, so check the working tree and re-read a file before you edit it.\n\
             - Do not repeat an approach the record shows failing unless something has changed.\n\
             - A claim no shown output backs is unverified.\n\
             - The transcript holds everything left out, search it rather than read it whole.\n\
             - If work was left unfinished, continue it. If the last request was finished, say in a \
             few lines where things stand and wait for the next instruction.\n",
            self.ledger(),
            if stop.is_empty() { "" } else { "\n\n" }
        );
        let runs = self.final_runs();
        let steps: usize = self.turns.iter().map(|turn| turn.steps.len()).sum();
        let room = BUDGET.saturating_sub(head.len() + summary.len() + tail.len() + 40);
        let turns = self.turns.len();
        // Last turn alone is traced, output only if unfinished
        let open = steps - self.turns.last().map_or(0, |turn| turn.steps.len());
        let rested = matches!(self.turns.last().and_then(|t| t.steps.last()), Some(Step::Said(_)));
        let quiet = if rested { steps } else { steps.saturating_sub(FRESH).max(open) };
        let folded = steps.saturating_sub(TRACED).max(open);
        let passes = [
            (FOLDED, steps.saturating_sub(FRESH).max(folded)),
            (BRIEF, turns.saturating_sub(1)),
            (GONE, turns.saturating_sub(2)),
        ];
        let mut trim = [quiet, folded, 0, 0];
        let fits = |trim: &[usize; 4]| self.timeline(trim, &runs).len() <= room;
        // Over budget, each pass strips the least it must
        for (pass, limit) in passes {
            if fits(&trim) {
                break;
            }
            let (mut low, mut high) = (trim[pass], limit);
            trim[pass] = high;
            if !fits(&trim) {
                continue;
            }
            while low + 1 < high {
                trim[pass] = (low + high) / 2;
                match fits(&trim) {
                    true => high = trim[pass],
                    false => low = trim[pass],
                }
            }
            trim[pass] = high;
        }
        let mut timeline = self.timeline(&trim, &runs);
        if timeline.len() > room {
            timeline = excerpt(&timeline, room / 4, room / 2) + "\n";
        }
        format!("{head}{summary}<timeline>\n{timeline}</timeline>\n\n{tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn transcript(name: &str, lines: &[Value]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("accio-handoff-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        fs::write(&path, body).unwrap();
        path
    }

    fn user(uuid: &str, parent: Option<&str>, content: Value) -> Value {
        json!({"type": "user", "uuid": uuid, "parentUuid": parent,
            "timestamp": "2026-12-11T18:36:22.877Z", "message": {"role": "user", "content": content}})
    }

    fn assistant(uuid: &str, parent: &str, content: Value) -> Value {
        json!({"type": "assistant", "uuid": uuid, "parentUuid": parent,
            "message": {"role": "assistant", "content": content}})
    }

    fn past(path: PathBuf) -> Past {
        Past {
            path,
            dir: "/work/app".to_string(),
            branch: "main".to_string(),
            ..Past::default()
        }
    }

    #[test]
    fn earlier_turns_fold_to_their_replies_while_the_open_turn_keeps_its_trace() {
        let big = "x\n".repeat(4000);
        let path = transcript(
            "shape",
            &[
                json!({"type": "api-request-blob", "blob": "ignored"}),
                user("u1", None, json!("fix the parser, keep the public names")),
                assistant("a1", "u1", json!([
                    {"type": "thinking", "thinking": "secret reasoning"},
                    {"type": "text", "text": "Reading the parser first."},
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "/work/app/parse.rs"}},
                ])),
                user("r1", Some("a1"), json!([{"type": "tool_result", "tool_use_id": "t1", "content": big}])),
                assistant("a2", "r1", json!([
                    {"type": "tool_use", "id": "t2", "name": "Edit", "input":
                        {"file_path": "/work/app/parse.rs", "old_string": "a\nb", "new_string": "c"}},
                    {"type": "tool_use", "id": "t3", "name": "Bash", "input": {"command": "cargo test"}},
                ])),
                user("r2", Some("a2"), json!([
                    {"type": "tool_result", "tool_use_id": "t2", "content": "ok"},
                    {"type": "tool_result", "tool_use_id": "t3", "is_error": true, "content": "first failure"},
                ])),
                assistant("a3", "r2", json!([{"type": "text", "text": "The test still fails on types."}])),
                user("side", Some("a3"), json!("abandoned branch")),
                user("u2", Some("a3"), json!("try the other fix")),
                assistant("a4", "u2", json!([
                    {"type": "tool_use", "id": "t4", "name": "Read", "input":
                        {"file_path": "/work/app/lex.rs", "offset": 10, "limit": 20}},
                    {"type": "tool_use", "id": "t5", "name": "Bash", "input": {"command": "git diff --stat"}},
                    {"type": "tool_use", "id": "t6", "name": "Bash", "input": {"command": "cargo test"}},
                ])),
                user("r4", Some("a4"), json!([
                    {"type": "tool_result", "tool_use_id": "t4", "content": "lexer source"},
                    {"type": "tool_result", "tool_use_id": "t5", "content": " parse.rs | 3 +-"},
                    {"type": "tool_result", "tool_use_id": "t6", "is_error": true,
                        "content": "error[E0308]: mismatched types\n\ntest result: FAILED"},
                ])),
            ],
        );
        let out = compose(&past(path)).unwrap();
        println!("{out}");
        assert!(out.starts_with(OPENING));
        assert!(out.contains("[user 1] 2026-12-"));
        assert!(out.contains("fix the parser, keep the public names"));
        assert!(out.contains("[assistant]\nReading the parser first.\n[assistant ran Read x1, Edit x1, Bash x1]"));
        assert!(out.contains("[assistant]\nThe test still fails on types.\n\n[user 2]"));
        assert!(out.contains("try the other fix\n\n> Read /work/app/lex.rs lines 10-29\n> Bash: git diff --stat\n"));
        assert!(out.contains("> Bash: cargo test (failed)\n  | error[E0308]: mismatched types\n  | test result: FAILED\n"));
        assert!(out.contains("<files_changed>\n  /work/app/parse.rs (1 edits, 0 writes)\n</files_changed>"));
        assert!(out.contains("<files_read_only>\n  /work/app/lex.rs\n</files_read_only>"));
        assert!(out.contains("<commands_repeated>\n  cargo test (x2, last run failed)\n"));
        assert!(out.contains("It stopped after the last tool result, before the assistant replied."));
        for gone in ["secret reasoning", "abandoned branch", "x\nx\nx", "first failure", "3 +-"] {
            assert!(!out.contains(gone), "{gone} leaked");
        }
        assert!(out.trim_end().ends_with("wait for the next instruction."));
    }

    #[test]
    fn parallel_calls_queued_prompts_and_subagent_reports_are_not_lost() {
        let dir = std::env::temp_dir().join(format!("accio-handoff-{}-strays", std::process::id()));
        let reply = |uuid: &str, parent: &str, id: &str, content: Value| {
            json!({"type": "assistant", "uuid": uuid, "parentUuid": parent, "cwd": dir,
                "message": {"id": id, "role": "assistant", "content": content}})
        };
        let queued = |uuid: &str, parent: &str, kind: &str, prompt: &str| {
            json!({"type": "attachment", "uuid": uuid, "parentUuid": parent, "attachment": {
                "type": "queued_command", "prompt": prompt, "origin": {"kind": kind},
                "timestamp": "2026-12-11T18:40:00.000Z"}})
        };
        let report = "<agent-message from=\"abc123\">\n[Subagent hand-back] Model output. \
            The report follows:\n  the parser is fine\n  nothing to fix\n</agent-message>";
        let path = transcript(
            "strays",
            &[
                user("u1", None, json!("check the parser")),
                reply("a1", "u1", "m1", json!([{"type": "tool_use", "id": "t1", "name": "Bash",
                    "input": {"command": "cat notes.md missing.md | head -5"}}])),
                reply("a2", "a1", "m1", json!([{"type": "tool_use", "id": "t2", "name": "Agent",
                    "input": {"subagent_type": "Explore", "description": "Check parser"}}])),
                user("r2", Some("a2"), json!([{"type": "tool_result", "tool_use_id": "t2",
                    "content": "Async agent launched successfully.\nagentId: abc123 (internal ID)"}])),
                user("r1", Some("a1"), json!([{"type": "tool_result", "tool_use_id": "t1", "content": "notes"}])),
                queued("q1", "r1", "peer", report),
                queued("q2", "q1", "task-notification", "<task-notification>done</task-notification>"),
                queued("q3", "q2", "human", "no agents"),
                reply("a3", "q3", "m2", json!([
                    {"type": "text", "text": "Understood."},
                    {"type": "tool_use", "id": "t3", "name": "Bash", "input": {"command": "rm -rf build"}},
                ])),
                user("r3", Some("a3"), json!([{"type": "tool_result", "tool_use_id": "t3", "is_error": true,
                    "content": "The user doesn't want to proceed with this tool use. To tell you how to \
                        proceed, the user said:\nkeep the build dir"}])),
                user("i1", Some("r3"), json!([{"type": "text", "text": "[Request interrupted by user]"}])),
            ],
        );
        fs::write(dir.join("notes.md"), "notes").unwrap();
        let out = compose(&past(path)).unwrap();
        println!("{out}");
        assert!(out.contains("[assistant ran Bash x1]\n> Agent Explore: Check parser\n  | the parser is fine nothing to fix ["));
        assert!(out.contains("under agent-message from=\"abc123\"]"));
        assert!(out.contains("[user 2] 2026-12-11"));
        assert!(out.contains("\nno agents\n\n[assistant]\nUnderstood.\n"));
        assert!(out.contains("> Bash: rm -rf build (the user refused this)\n  | keep the build dir\n"));
        assert!(out.contains("build dir\n[the user interrupted here]\n"));
        assert!(out.contains(&format!("<files_read_only>\n  {}\n</files_read_only>", dir.join("notes.md").display())));
        assert!(out.contains("The user interrupted the assistant and said nothing more."));
        assert!(!out.contains("Async agent launched") && !out.contains("task-notification"));
        assert!(!out.contains("no result recorded"));
    }

    #[test]
    fn commands_stay_whole_and_cuts_fall_between_words() {
        assert!(looks(r#"cd src && cat a.rs | head -5; grep -rn "a\|b" . 2>&1; git --no-pager diff --stat"#));
        assert!(looks("for f in a b; do wc -l $f; done"));
        assert!(!looks("cargo test 2>&1 | tail -5"));
        assert!(!looks("sed -i s/a/b/ f.rs"));
        assert!(!looks("git commit -m done"));
        let long = format!("cat {}", ["crates/provider/src/session.rs"; 15].join(" "));
        assert_eq!(shown(&long, "Read the sources"), long);
        assert_eq!(shown("python3 - <<'EOF'\nprint(1)\nEOF", "Print one"), "python3 - <<'EOF' [+2 lines, Print one]");
        let cut = shown(&"word ".repeat(400), "Say word");
        assert!(cut.ends_with("word [+1800 chars, Say word]"), "{cut}");
        let cut = excerpt(&"word ".repeat(2000), 501, 502);
        assert!(cut.contains("characters left out"));
        assert!(cut.split_whitespace().all(|w| w == "word" || !w.contains("wor")), "{cut}");
        assert_eq!(last("a\n\nb\nc\nShell cwd was reset to /x", 2, 100), "[1 earlier lines left out]\nb\nc");
        let saved_to = "<persisted-output>\nOutput too large. Full output saved to: /t/out.txt\n\nPreview";
        assert_eq!(saved(saved_to), Some("/t/out.txt"));
    }

    #[test]
    fn a_compaction_summary_opens_the_record_and_old_turns_give_way_to_the_budget() {
        let mut lines = vec![
            user("old", None, json!("this prompt was compacted away")),
            json!({"type": "system", "subtype": "compact_boundary", "uuid": "b", "parentUuid": null}),
            json!({"type": "user", "uuid": "s", "parentUuid": "b", "isCompactSummary": true,
                "message": {"role": "user", "content": "SUMMARY OF EARLIER WORK"}}),
        ];
        let mut parent = "s".to_string();
        for n in 0..40 {
            let (u, a) = (format!("u{n}"), format!("a{n}"));
            lines.push(user(&u, Some(&parent), json!(format!("prompt number {n}"))));
            lines.push(assistant(&a, &u, json!([{"type": "text", "text": "reply ".repeat(1500)}])));
            parent = a;
        }
        let out = compose(&past(transcript("budget", &lines))).unwrap();
        assert!(out.len() <= BUDGET, "{} over budget", out.len());
        assert!(out.contains("<earlier_summary>\nSUMMARY OF EARLIER WORK"));
        assert!(!out.contains("this prompt was compacted away"));
        assert!(out.contains("prompt number 0"));
        assert!(out.contains("prompt number 39"));
        assert!(out.contains("characters left out"));
        let last = out.find("[user 40]").unwrap();
        assert!(out[last..].contains(&"reply ".repeat(900)));

        let mut lines = vec![user("u", None, json!("one long turn"))];
        let mut parent = "u".to_string();
        for n in 0..300 {
            let (a, r) = (format!("a{n}"), format!("r{n}"));
            lines.push(assistant(&a, &parent, json!([
                {"type": "text", "text": format!("step {n} {}", "note ".repeat(200))},
                {"type": "tool_use", "id": a, "name": "Bash", "input": {"command": format!("make step{n}")}},
            ])));
            lines.push(user(&r, Some(&a), json!([{"type": "tool_result", "tool_use_id": a, "content": "built"}])));
            parent = r;
        }
        let out = compose(&past(transcript("long", &lines))).unwrap();
        assert!(out.len() <= BUDGET, "{} over budget", out.len());
        assert!(out.contains("one long turn"));
        assert!(out.contains("[assistant ran Bash x1]"));
        assert!(out.contains("> Bash: make step299\n  | built\n"));
    }
}
