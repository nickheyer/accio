//! Modal table of past sessions with search and sort

use std::sync::mpsc::{channel, Receiver};

use accio_provider::{contract, History, Past, Pickup};
use chrono::{DateTime, Duration, Local};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{prelude::*, widgets::*};

use crate::tui::{clip, meter, pad, panel, BAR};

const PAGE: usize = 10;
const SUGGESTED: usize = 7;
const INFO_W: u16 = 46;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sort {
    Latest,
    Started,
    Context,
    Credential,
    Directory,
}

const SORTS: [Sort; 5] = [
    Sort::Latest,
    Sort::Started,
    Sort::Context,
    Sort::Credential,
    Sort::Directory,
];

impl Sort {
    pub fn name(self) -> &'static str {
        match self {
            Sort::Latest => "latest",
            Sort::Started => "started",
            Sort::Context => "context",
            Sort::Credential => "credential",
            Sort::Directory => "directory",
        }
    }

    pub fn named(name: &str) -> Option<Sort> {
        SORTS.into_iter().find(|sort| sort.name() == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Key {
    Cred,
    Dir,
    Date,
    Before,
    After,
    Mode,
    Model,
    Branch,
    Prompt,
}

const KEYS: [(Key, &str, &str); 9] = [
    (Key::Cred, "cred", "credential it ran on"),
    (Key::Dir, "dir", "working directory"),
    (Key::Date, "date", "today, week, 2026-12"),
    (Key::Before, "before", "last active before a date"),
    (Key::After, "after", "last active on or after a date"),
    (Key::Mode, "mode", "isolated, global, running"),
    (Key::Model, "model", "model that answered last"),
    (Key::Branch, "branch", "git branch"),
    (Key::Prompt, "prompt", "words in a prompt or title"),
];

// One filter, values are alternatives, a leading dash excludes
#[derive(Debug, PartialEq)]
struct Term {
    negated: bool,
    key: Option<Key>,
    values: Vec<String>,
}

// Whitespace separates terms, double quotes keep a phrase together
fn tokens(query: &str) -> Vec<String> {
    let (mut out, mut word, mut quoted) = (Vec::new(), String::new(), false);
    for c in query.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

fn term(token: &str) -> Option<Term> {
    let (negated, rest) = match token.strip_prefix('-') {
        Some(rest) if !rest.is_empty() => (true, rest),
        _ => (false, token),
    };
    let keyed = rest.split_once(':').and_then(|(name, value)| {
        let key = KEYS.iter().find(|(_, known, _)| *known == name)?.0;
        Some((key, value))
    });
    let (key, value) = match keyed {
        Some((key, value)) => (Some(key), value),
        None => (None, rest),
    };
    let values: Vec<String> = value
        .split(',')
        .map(|v| v.trim().to_lowercase())
        .filter(|v| !v.is_empty())
        .collect();
    (!values.is_empty()).then_some(Term {
        negated,
        key,
        values,
    })
}

fn parse(query: &str) -> Vec<Term> {
    tokens(query).iter().filter_map(|t| term(t)).collect()
}

fn local(seconds: i64) -> DateTime<Local> {
    DateTime::from_timestamp(seconds, 0)
        .unwrap_or_default()
        .with_timezone(&Local)
}

fn day(seconds: i64) -> String {
    local(seconds).format("%Y-%m-%d").to_string()
}

fn mode_words(past: &Past) -> Vec<&'static str> {
    let mut words = vec![if past.isolated { "isolated" } else { "global" }];
    if past.running {
        words.push("running");
    }
    words
}

fn folder(dir: &str) -> &str {
    dir.trim_end_matches('/').rsplit('/').next().unwrap_or(dir)
}

impl Term {
    fn hit(&self, past: &Past, value: &str, today: &str) -> bool {
        let has = |text: &str| text.to_lowercase().contains(value);
        let since = |days: i64| {
            let from = Local::now() - Duration::days(days);
            day(past.updated) >= from.format("%Y-%m-%d").to_string()
        };
        match self.key {
            None => {
                has(&past.prompt)
                    || has(&past.title)
                    || has(&past.latest)
                    || has(&past.dir)
                    || past.credentials.iter().any(|c| has(c))
            }
            Some(Key::Prompt) => has(&past.prompt) || has(&past.title) || has(&past.latest),
            Some(Key::Cred) => past.credentials.iter().any(|c| has(c)),
            Some(Key::Dir) => has(&past.dir),
            Some(Key::Model) => has(&past.model),
            Some(Key::Branch) => has(&past.branch),
            Some(Key::Mode) => mode_words(past).iter().any(|w| w.starts_with(value)),
            Some(Key::Before) => day(past.updated).as_str() < value,
            Some(Key::After) => day(past.updated).as_str() >= value,
            Some(Key::Date) => match value {
                "today" => day(past.updated) == today,
                "yesterday" => since(1) && day(past.updated) != today,
                "week" => since(6),
                "month" => since(30),
                prefix => day(past.updated).starts_with(prefix),
            },
        }
    }

    fn matches(&self, past: &Past, today: &str) -> bool {
        self.values.iter().any(|v| self.hit(past, v, today)) != self.negated
    }
}

// What a key press asks the surrounding screen to do
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Stay,
    Sorted,
    Close,
    Pick(Box<Past>, Pickup),
}

pub struct Picker {
    pub account: usize,
    rows: Vec<Past>,
    feed: Option<Receiver<Option<Past>>>,
    shown: Vec<usize>,
    cursor: usize,
    query: String,
    searching: bool,
    hint: usize,
    sort: Sort,
    descending: bool,
}

impl Picker {
    // Job reads on its own thread, drain collects rows
    pub fn open(account: usize, job: History, sort: Sort, descending: bool) -> Self {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            job(&mut |past| {
                let _ = tx.send(Some(past));
            });
            let _ = tx.send(None);
        });
        let mut picker = Picker::with(account, Vec::new(), sort, descending);
        picker.feed = Some(rx);
        picker
    }

    pub fn with(account: usize, rows: Vec<Past>, sort: Sort, descending: bool) -> Self {
        let mut picker = Picker {
            account,
            rows,
            feed: None,
            shown: Vec::new(),
            cursor: 0,
            query: String::new(),
            searching: false,
            hint: 0,
            sort,
            descending,
        };
        picker.refresh();
        picker
    }

    pub fn sorting(&self) -> (Sort, bool) {
        (self.sort, self.descending)
    }

    pub fn loading(&self) -> bool {
        self.feed.is_some()
    }

    pub fn drain(&mut self) {
        let Some(feed) = &self.feed else {
            return;
        };
        let mut grew = false;
        loop {
            match feed.try_recv() {
                Ok(Some(past)) => {
                    self.rows.push(past);
                    grew = true;
                }
                Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.feed = None;
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
            }
        }
        if grew {
            self.refresh();
        }
    }

    fn focused(&self) -> Option<&Past> {
        self.shown.get(self.cursor).map(|&row| &self.rows[row])
    }

    fn passing(&self, terms: &[Term]) -> Vec<usize> {
        let today = Local::now().format("%Y-%m-%d").to_string();
        (0..self.rows.len())
            .filter(|&row| terms.iter().all(|t| t.matches(&self.rows[row], &today)))
            .collect()
    }

    // Filters and orders again, the focused session keeps the cursor
    fn refresh(&mut self) {
        let held = self.focused().map(|past| past.path.clone());
        let mut shown = self.passing(&parse(&self.query));
        let rows = &self.rows;
        let credential = |past: &Past| past.credentials.first().cloned().unwrap_or_default();
        shown.sort_by(|&a, &b| {
            let (a, b) = (&rows[a], &rows[b]);
            let order = match self.sort {
                Sort::Latest => a.updated.cmp(&b.updated),
                Sort::Started => a.started.cmp(&b.started),
                Sort::Context => a.context.cmp(&b.context),
                Sort::Credential => credential(a).cmp(&credential(b)),
                Sort::Directory => folder(&a.dir).cmp(folder(&b.dir)),
            };
            let order = if self.descending { order.reverse() } else { order };
            order.then(b.updated.cmp(&a.updated))
        });
        self.cursor = held
            .and_then(|path| shown.iter().position(|&row| rows[row].path == path))
            .unwrap_or(0);
        self.shown = shown;
    }

    // Start and text of the word being typed
    fn word(&self) -> (usize, &str) {
        let (mut start, mut quoted) = (0, false);
        for (at, c) in self.query.char_indices() {
            match c {
                '"' => quoted = !quoted,
                c if c.is_whitespace() && !quoted => start = at + c.len_utf8(),
                _ => {}
            }
        }
        (start, &self.query[start..])
    }

    // Completions for the typed word with the text each leaves
    fn suggestions(&self) -> Vec<(String, String)> {
        let (start, word) = self.word();
        let (dash, bare) = match word.strip_prefix('-') {
            Some(rest) => ("-", rest),
            None => ("", word),
        };
        let stem = &self.query[..start];
        let Some((name, typed)) = bare.split_once(':') else {
            return KEYS
                .iter()
                .filter(|(_, known, _)| known.starts_with(bare))
                .map(|(_, known, about)| {
                    (format!("{stem}{dash}{known}:"), format!("{known}: {about}"))
                })
                .collect();
        };
        let Some(key) = KEYS.iter().find(|(_, known, _)| *known == name).map(|k| k.0) else {
            return Vec::new();
        };
        let (done, partial) = match typed.rsplit_once(',') {
            Some((done, partial)) => (format!("{done},"), partial),
            None => (String::new(), typed),
        };
        let others = parse(stem);
        let mut counts: Vec<(String, usize)> = Vec::new();
        for &row in &self.passing(&others) {
            for value in facets(key, &self.rows[row]) {
                match counts.iter_mut().find(|(known, _)| *known == value) {
                    Some((_, count)) => *count += 1,
                    None => counts.push((value, 1)),
                }
            }
        }
        counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let partial = partial.to_lowercase();
        let taken: Vec<String> = done.split(',').map(str::to_lowercase).collect();
        counts
            .into_iter()
            .filter(|(value, _)| value.to_lowercase().contains(&partial))
            .filter(|(value, _)| !taken.contains(&value.to_lowercase()))
            .take(SUGGESTED)
            .map(|(value, count)| {
                let quoted = if value.contains(char::is_whitespace) {
                    format!("\"{value}\"")
                } else {
                    value.clone()
                };
                (
                    format!("{stem}{dash}{name}:{done}{quoted} "),
                    format!("{value} ({count})"),
                )
            })
            .collect()
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Outcome {
        if self.searching {
            self.on_key_search(key);
            return Outcome::Stay;
        }
        let last = self.shown.len().saturating_sub(1);
        let pick = |picker: &Picker, how| match picker.focused() {
            Some(past) => Outcome::Pick(Box::new(past.clone()), how),
            None => Outcome::Stay,
        };
        match key.code {
            KeyCode::Char('q') => return Outcome::Close,
            KeyCode::Esc if self.query.is_empty() => return Outcome::Close,
            KeyCode::Esc => {
                self.query.clear();
                self.refresh();
            }
            KeyCode::Char('/') => {
                self.searching = true;
                self.hint = 0;
            }
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.cursor = (self.cursor + 1).min(last),
            KeyCode::PageUp => self.cursor = self.cursor.saturating_sub(PAGE),
            KeyCode::PageDown => self.cursor = (self.cursor + PAGE).min(last),
            KeyCode::Home | KeyCode::Char('g') => self.cursor = 0,
            KeyCode::End | KeyCode::Char('G') => self.cursor = last,
            KeyCode::Enter => return pick(self, Pickup::Resume),
            KeyCode::Char('n') => return pick(self, Pickup::Reprompt),
            KeyCode::Char('s') => return pick(self, Pickup::Handoff),
            KeyCode::Char('[') | KeyCode::Char(']') => {
                let at = SORTS.iter().position(|s| *s == self.sort).unwrap_or(0);
                let step = if key.code == KeyCode::Char(']') { 1 } else { SORTS.len() - 1 };
                self.sort = SORTS[(at + step) % SORTS.len()];
                self.descending = matches!(self.sort, Sort::Latest | Sort::Started | Sort::Context);
                self.refresh();
                return Outcome::Sorted;
            }
            KeyCode::Char('S') => {
                self.descending = !self.descending;
                self.refresh();
                return Outcome::Sorted;
            }
            _ => {}
        }
        Outcome::Stay
    }

    fn on_key_search(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let offered = self.suggestions();
        match key.code {
            KeyCode::Enter | KeyCode::Esc => {
                self.searching = false;
                return;
            }
            KeyCode::Up if !offered.is_empty() => {
                self.hint = (self.hint + offered.len() - 1) % offered.len();
                return;
            }
            KeyCode::Down if !offered.is_empty() => {
                self.hint = (self.hint + 1) % offered.len();
                return;
            }
            KeyCode::Tab => match offered.get(self.hint.min(offered.len().saturating_sub(1))) {
                Some((completed, _)) => self.query = completed.clone(),
                None => return,
            },
            KeyCode::Backspace => {
                self.query.pop();
            }
            KeyCode::Char('u') if control => self.query.clear(),
            KeyCode::Char('w') if control => {
                let kept = self.query.trim_end().len();
                self.query.truncate(kept);
                let start = self.word().0;
                self.query.truncate(start);
            }
            KeyCode::Char(c) if !control => self.query.push(c),
            _ => return,
        }
        self.hint = 0;
        self.refresh();
    }

    pub fn render(&self, f: &mut Frame, title: &str) {
        let rect = f.area();
        f.render_widget(Clear, rect);
        let block = panel(format!(" {title} "));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        let [search, hints, body, foot] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(u16::from(self.searching)),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .areas(inner);
        let info_w = if inner.width >= 104 { INFO_W } else { 0 };
        let [table, info] =
            Layout::horizontal([Constraint::Min(30), Constraint::Length(info_w)]).areas(body);
        self.render_search(f, search);
        if self.searching {
            self.render_hints(f, hints);
        }
        self.render_table(f, table);
        if info_w > 0 {
            self.render_info(f, info);
        }
        self.render_foot(f, foot);
    }

    fn render_search(&self, f: &mut Frame, area: Rect) {
        let mut spans = vec![Span::styled("search  ", Style::new().dim())];
        if self.query.is_empty() && !self.searching {
            spans.push(Span::styled(
                "press / then type words or filters like cred: dir: date:",
                Style::new().dim(),
            ));
        } else {
            spans.push(Span::styled(self.query.clone(), Style::new().bold()));
        }
        if self.searching {
            spans.push(Span::styled(" ", Style::new().reversed()));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_hints(&self, f: &mut Frame, area: Rect) {
        let offered = self.suggestions();
        let focus = self.hint.min(offered.len().saturating_sub(1));
        let mut spans = vec![Span::raw("        ")];
        for (at, (_, label)) in offered.iter().enumerate() {
            let style = if at == focus {
                Style::new().fg(BAR).bold()
            } else {
                Style::new().dim()
            };
            spans.push(Span::styled(label.clone(), style));
            spans.push(Span::raw("   "));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_table(&self, f: &mut Frame, area: Rect) {
        let shown: Vec<&Past> = self.shown.iter().map(|&row| &self.rows[row]).collect();
        let widest = |text: &dyn Fn(&Past) -> usize, min: usize, max: usize| {
            shown.iter().map(|p| text(p)).max().unwrap_or(min).clamp(min, max)
        };
        let cred_w = widest(&|p| p.credentials.join(",").chars().count(), 4, 16);
        let dir_w = widest(&|p| folder(&p.dir).chars().count(), 3, 18);
        let (when_w, used_w, bar_w) = (13, 5, 6);
        let width = area.width as usize;
        let with_dir = width >= 4 + when_w + cred_w + dir_w + used_w + bar_w + 30;
        let fixed = 2 + 2 + when_w + 2 + cred_w + 2 + used_w + 1 + bar_w + 2;
        let prompt_w = width.saturating_sub(fixed + if with_dir { dir_w + 2 } else { 0 });
        let top = self.cursor.saturating_sub((area.height as usize).saturating_sub(2));
        let most = shown.iter().map(|p| p.context).max().unwrap_or(0).max(1);
        let arrow = if self.descending { " v" } else { " ^" };
        let head = |sort: &[Sort], label: &str, width: usize| {
            let marked = if sort.contains(&self.sort) {
                format!("{label}{arrow}")
            } else {
                label.to_string()
            };
            Span::styled(pad(&marked, width), Style::new().dim())
        };
        let mut header = vec![
            Span::raw("    "),
            head(&[Sort::Latest, Sort::Started], self.when_label(), when_w),
            Span::raw("  "),
            head(&[Sort::Credential], "cred", cred_w),
            Span::raw("  "),
        ];
        if with_dir {
            header.push(head(&[Sort::Directory], "dir", dir_w));
            header.push(Span::raw("  "));
        }
        header.push(head(&[Sort::Context], "context", used_w + 1 + bar_w));
        header.push(Span::raw("  "));
        header.push(Span::styled("first prompt", Style::new().dim()));
        let mut lines = vec![Line::from(header)];
        for (at, past) in shown.iter().enumerate().skip(top) {
            let focused = at == self.cursor;
            let stamp = match self.sort {
                Sort::Started => past.started,
                _ => past.updated,
            };
            let strong = if focused { Style::new().bold() } else { Style::new() };
            let mut spans = vec![
                Span::styled(if focused { "> " } else { "  " }, Style::new().fg(BAR)),
                Span::styled(if past.running { "* " } else { "  " }, Style::new().green()),
                Span::styled(pad(&when(stamp), when_w), strong),
                Span::raw("  "),
                Span::styled(pad(&past.credentials.join(","), cred_w), Style::new().fg(BAR)),
                Span::raw("  "),
            ];
            if with_dir {
                spans.push(Span::styled(pad(folder(&past.dir), dir_w), Style::new().dim()));
                spans.push(Span::raw("  "));
            }
            spans.push(Span::raw(format!("{:>used_w$} ", tokens_short(past.context))));
            spans.extend(meter(
                past.context as f64 / most as f64,
                bar_w,
                Style::new().fg(BAR).dim(),
            ));
            spans.push(Span::raw("  "));
            let flat = past.prompt.split_whitespace().collect::<Vec<_>>().join(" ");
            spans.push(Span::styled(clip(&flat, prompt_w), strong));
            lines.push(Line::from(spans));
        }
        if shown.is_empty() {
            let note = if self.loading() {
                "reading sessions"
            } else if self.rows.is_empty() {
                "no past sessions found"
            } else {
                "nothing matches, esc clears the search"
            };
            lines.push(Line::styled(format!("    {note}"), Style::new().dim()));
        }
        f.render_widget(Paragraph::new(lines), area);
    }

    fn when_label(&self) -> &'static str {
        match self.sort {
            Sort::Started => "started",
            _ => "last active",
        }
    }

    fn render_info(&self, f: &mut Frame, area: Rect) {
        let block = panel(" session ".to_string());
        let inner = block.inner(area);
        f.render_widget(block, area);
        let Some(past) = self.focused() else {
            return;
        };
        let width = inner.width as usize;
        let mut lines = Vec::new();
        let mut row = |label: &str, value: String| {
            if !value.is_empty() {
                lines.push(Line::from(vec![
                    Span::styled(pad(label, 10), Style::new().dim()),
                    Span::raw(clip(&value, width.saturating_sub(10))),
                ]));
            }
        };
        row("title", past.title.clone());
        row("id", past.id.clone());
        row("cred", past.credentials.join(", "));
        row("mode", mode_words(past).join(", "));
        row("dir", contract(std::path::Path::new(&past.dir)));
        row("branch", past.branch.clone());
        row("model", past.model.clone());
        row("started", when_long(past.started));
        row("active", when_long(past.updated));
        row("context", format!("{} tokens at the last reply", grouped(past.context)));
        row("size", format!("{:.1} MB on disk", past.bytes as f64 / 1_048_576.0));
        let room = (inner.height as usize).saturating_sub(lines.len() + 4);
        for (label, text, share) in [
            ("first prompt", &past.prompt, room.div_ceil(2)),
            ("latest prompt", &past.latest, room / 2),
        ] {
            if text.is_empty() || share == 0 {
                continue;
            }
            lines.push(Line::raw(""));
            lines.push(Line::styled(label.to_string(), Style::new().dim()));
            lines.extend(wrap(text, width, share).into_iter().map(Line::raw));
        }
        f.render_widget(Paragraph::new(lines), inner);
    }

    fn render_foot(&self, f: &mut Frame, area: Rect) {
        let order = if self.descending { "descending" } else { "ascending" };
        let mut count = format!(
            "{} of {} sessions, by {} {order}",
            self.shown.len(),
            self.rows.len(),
            self.sort.name()
        );
        if self.loading() {
            count += ", still reading";
        }
        let keys = if self.searching {
            "type to filter   tab complete   up/down suggestion   ctrl-u clear   enter or esc back to the table"
        } else {
            "enter resume   n new session from its first prompt   s summarize into a new session   / search   [ ] sort   S flip   esc back"
        };
        f.render_widget(
            Paragraph::new(vec![
                Line::styled(count, Style::new().cyan()),
                Line::styled(clip(keys, area.width as usize), Style::new().dim()),
            ]),
            area,
        );
    }
}

// Values a session offers for a filter key
fn facets(key: Key, past: &Past) -> Vec<String> {
    let one = |text: &str| {
        if text.is_empty() {
            Vec::new()
        } else {
            vec![text.to_string()]
        }
    };
    let month = || local(past.updated).format("%Y-%m").to_string();
    match key {
        Key::Cred => past.credentials.clone(),
        Key::Dir => one(folder(&past.dir)),
        Key::Model => one(&past.model),
        Key::Branch => one(&past.branch),
        Key::Mode => mode_words(past).into_iter().map(str::to_string).collect(),
        Key::Date => {
            let today = Local::now().format("%Y-%m-%d").to_string();
            let mut values = vec![month()];
            for preset in ["today", "yesterday", "week", "month"] {
                let term = Term {
                    negated: false,
                    key: Some(Key::Date),
                    values: vec![preset.to_string()],
                };
                if term.matches(past, &today) {
                    values.push(preset.to_string());
                }
            }
            values
        }
        Key::Before | Key::After => vec![month()],
        Key::Prompt => Vec::new(),
    }
}

fn when(seconds: i64) -> String {
    let t = local(seconds);
    if t.format("%Y").to_string() == Local::now().format("%Y").to_string() {
        t.format("%b %d %H:%M").to_string()
    } else {
        t.format("%Y-%m-%d").to_string()
    }
}

fn when_long(seconds: i64) -> String {
    local(seconds).format("%Y-%m-%d %H:%M").to_string()
}

fn tokens_short(count: u64) -> String {
    match count {
        0 => "-".to_string(),
        n if n < 1_000 => n.to_string(),
        n if n < 1_000_000 => format!("{}k", n / 1_000),
        n => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (at, c) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn wrap(text: &str, width: usize, most: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let word = clip(word, width.max(1));
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line += &word;
    }
    if !line.is_empty() {
        lines.push(line);
    }
    if lines.len() > most {
        lines.truncate(most);
        if let Some(end) = lines.last_mut() {
            let kept: String = end.chars().take(width.saturating_sub(4)).collect();
            *end = format!("{} ...", kept.trim_end());
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn past(id: &str, cred: &str, dir: &str, prompt: &str, days_ago: i64, context: u64) -> Past {
        let updated = (Local::now() - Duration::days(days_ago)).timestamp();
        Past {
            id: id.to_string(),
            path: format!("/t/{id}.jsonl").into(),
            dir: dir.to_string(),
            started: updated - 3600,
            updated,
            prompt: prompt.to_string(),
            credentials: vec![cred.to_string()],
            context,
            ..Past::default()
        }
    }

    fn picker() -> Picker {
        let mut running = past("d", "work", "/code/api", "tune the cache", 40, 900);
        running.running = true;
        running.isolated = true;
        Picker::with(
            0,
            vec![
                past("a", "work", "/code/api", "fix the login bug", 0, 50_000),
                past("b", "home", "/code/site", "write the landing page", 1, 180_000),
                past("c", "work", "/code/my app", "refactor billing", 3, 9_000),
                running,
            ],
            Sort::Latest,
            true,
        )
    }

    fn press(picker: &mut Picker, code: KeyCode) -> Outcome {
        picker.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(picker: &mut Picker, text: &str) {
        for c in text.chars() {
            press(picker, KeyCode::Char(c));
        }
    }

    fn ids(picker: &Picker) -> String {
        picker.shown.iter().map(|&row| picker.rows[row].id.as_str()).collect()
    }

    fn screen(picker: &Picker, width: u16, height: u16) -> String {
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| picker.render(f, "sessions")).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn terms_narrow_together_while_commas_widen_and_a_dash_excludes() {
        let mut p = picker();
        assert_eq!(ids(&p), "abcd");
        press(&mut p, KeyCode::Char('/'));
        typed(&mut p, "cred:work");
        assert_eq!(ids(&p), "acd");
        typed(&mut p, " dir:api");
        assert_eq!(ids(&p), "ad");
        typed(&mut p, " -mode:running");
        assert_eq!(ids(&p), "a");
        p.query = "cred:home,work date:week".into();
        p.refresh();
        assert_eq!(ids(&p), "abc");
        p.query = "date:today".into();
        p.refresh();
        assert_eq!(ids(&p), "a");
        p.query = "date:yesterday".into();
        p.refresh();
        assert_eq!(ids(&p), "b");
        p.query = "billing".into();
        p.refresh();
        assert_eq!(ids(&p), "c");
        p.query = "dir:\"my app\"".into();
        p.refresh();
        assert_eq!(ids(&p), "c");
        p.query = format!("before:{}", day(p.rows[2].updated));
        p.refresh();
        assert_eq!(ids(&p), "d");
        p.query = "mode:isolated".into();
        p.refresh();
        assert_eq!(ids(&p), "d");
        p.query = "nokey:value".into();
        p.refresh();
        assert_eq!(ids(&p), "", "an unknown key is plain text");
        assert_eq!(parse("cred: ,"), vec![]);
    }

    #[test]
    fn suggestions_offer_keys_then_counted_values_from_what_still_matches() {
        let mut p = picker();
        press(&mut p, KeyCode::Char('/'));
        let labels = |p: &Picker| -> Vec<String> {
            p.suggestions().into_iter().map(|(_, label)| label).collect()
        };
        assert_eq!(labels(&p).len(), KEYS.len());
        typed(&mut p, "c");
        assert_eq!(labels(&p), ["cred: credential it ran on"]);
        press(&mut p, KeyCode::Tab);
        assert_eq!(p.query, "cred:");
        assert_eq!(labels(&p), ["work (3)", "home (1)"]);
        press(&mut p, KeyCode::Down);
        press(&mut p, KeyCode::Tab);
        assert_eq!(p.query, "cred:home ");
        assert_eq!(ids(&p), "b");
        typed(&mut p, "dir:");
        assert_eq!(labels(&p), ["site (1)"], "values come from what the other terms leave");
        press(&mut p, KeyCode::Char('u'));
        p.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(p.query, "");
        typed(&mut p, "dir:my");
        press(&mut p, KeyCode::Tab);
        assert_eq!(p.query, "dir:\"my app\" ");
        assert_eq!(ids(&p), "c");
        p.on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(p.query, "");
        typed(&mut p, "-cred:work,");
        assert_eq!(labels(&p), ["home (1)"], "a value already listed is not offered");
        press(&mut p, KeyCode::Enter);
        assert!(!p.searching);
        assert_eq!(press(&mut p, KeyCode::Esc), Outcome::Stay, "esc clears a search first");
        assert_eq!(p.query, "");
        assert_eq!(press(&mut p, KeyCode::Esc), Outcome::Close);
    }

    #[test]
    fn keys_pick_a_session_three_ways_and_sorting_keeps_the_focused_row() {
        let mut p = picker();
        press(&mut p, KeyCode::Down);
        assert_eq!(p.focused().unwrap().id, "b");
        assert_eq!(press(&mut p, KeyCode::Char(']')), Outcome::Sorted);
        assert_eq!(p.sorting(), (Sort::Started, true));
        assert_eq!(press(&mut p, KeyCode::Char(']')), Outcome::Sorted);
        assert_eq!(ids(&p), "bacd", "context sorts largest first");
        assert_eq!(p.focused().unwrap().id, "b");
        assert_eq!(press(&mut p, KeyCode::Char('S')), Outcome::Sorted);
        assert_eq!(ids(&p), "dcab");
        press(&mut p, KeyCode::Char('['));
        press(&mut p, KeyCode::Char('['));
        assert_eq!(p.sorting(), (Sort::Latest, true));
        let picked = |outcome| match outcome {
            Outcome::Pick(past, how) => (past.id.clone(), how),
            other => panic!("{other:?}"),
        };
        assert_eq!(picked(press(&mut p, KeyCode::Enter)), ("b".into(), Pickup::Resume));
        assert_eq!(picked(press(&mut p, KeyCode::Char('n'))), ("b".into(), Pickup::Reprompt));
        assert_eq!(picked(press(&mut p, KeyCode::Char('s'))), ("b".into(), Pickup::Handoff));
        press(&mut p, KeyCode::End);
        assert_eq!(p.focused().unwrap().id, "d");
        press(&mut p, KeyCode::Char('/'));
        typed(&mut p, "zzz");
        press(&mut p, KeyCode::Enter);
        assert_eq!(press(&mut p, KeyCode::Enter), Outcome::Stay, "nothing to pick");
        assert_eq!(press(&mut p, KeyCode::Char('q')), Outcome::Close);
        assert_eq!(Sort::named("context"), Some(Sort::Context));
        assert_eq!(Sort::named("nope"), None);
    }

    #[test]
    fn the_table_shows_each_session_and_the_info_box_follows_the_cursor() {
        let mut p = picker();
        p.rows[1].title = "Landing page".into();
        p.rows[1].latest = "make the hero bigger".into();
        press(&mut p, KeyCode::Down);
        let shown = screen(&p, 140, 24);
        println!("{shown}");
        assert!(shown.contains("last active v"));
        assert!(shown.contains("fix the login bug"));
        assert!(shown.contains("> "));
        assert!(shown.contains("180k"));
        assert!(shown.contains("title     Landing page"));
        assert!(shown.contains("context   180,000 tokens at the last reply"));
        assert!(shown.contains("make the hero bigger"));
        assert!(shown.contains("4 of 4 sessions, by latest descending"));
        assert!(shown.contains("* "), "a running session is marked");
        let narrow = screen(&p, 80, 16);
        assert!(!narrow.contains("title     Landing page"), "no room for the info box");
        assert!(narrow.contains("write the landing"));
        press(&mut p, KeyCode::Char('/'));
        typed(&mut p, "cred:");
        let searching = screen(&p, 140, 24);
        assert!(searching.contains("search  cred:"));
        assert!(searching.contains("work (3)   home (1)"));
        assert!(searching.contains("tab complete"));
        typed(&mut p, "nobody");
        assert!(screen(&p, 140, 24).contains("nothing matches, esc clears the search"));
        assert_eq!(wrap("one two three four", 7, 2), ["one two", "thr ..."]);
        assert_eq!(tokens_short(0), "-");
        assert_eq!(tokens_short(1_250_000), "1.2M");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }
}
