mod cost;
mod convo;
mod data;
mod refresh;
mod usage;
mod watch;
mod more_agents;
mod opencode;
mod export;
mod models;
#[cfg(test)]
mod fixture_tests;
mod demo;
mod resume;
mod settings;
mod focus;
mod providers;
mod terms;
mod ports;
mod ui;

use data::{Scanner, Session, Snapshot};
use ratatui::{
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    widgets::TableState,
    DefaultTerminal,
};
use ui::{home_rel, one_line, short_model};
use std::{
    collections::HashSet,
    sync::mpsc,
    path::PathBuf,
    time::{Duration, Instant},
};

const HELP: &str = "whosup — live view of coding-agent sessions (pi, Claude Code, Codex, …), their sub-agents, open terminals and ports

USAGE: whosup [--dir <pi agent dir>] [--recent <hours>] [--once [--all]] [--focus <tty>]
              [--resume <text>] [--watch] [--install-service | --uninstall-service]

  --dir      pi agent dir (default: $PI_CODING_AGENT_DIR or ~/.pi/agent); Claude Code and Codex
             use $CLAUDE_CONFIG_DIR (~/.claude) and $CODEX_HOME (~/.codex)
  --recent   also list sessions touched in the last N hours (default 24; toggle with `a`)
  --once     print a plain-text snapshot (sessions, terminals, ports) and exit (--all: include closed recent sessions)
  --demo     show made-up sessions, terminals and ports (for trying whosup out, or screenshots)
  --watch    no window: just send notifications (and remember where sessions ran)
  --install-service    run --watch at login (a launchd agent); --uninstall-service removes it

KEYS: / search · tab/1–4 sessions·terminals·ports·usage · ↑/↓ j/k move · ↵ go to the session's terminal tab
      ←/→ h/l fold · s (terminals) show its session · J/K scroll details
      a history: live only → recent → 7 days → all · p group by project · v read the conversation
      y copy (r resume command, i id, f file, d folder, l last reply) · e export to Markdown
      x stop a live session (asks: i interrupt its turn with Esc, k end it)
      N start a new session in the selected session's folder (asks: 1 pi, 2 claude, 3 codex)
      ports: ↵ go to its terminal · o open in the browser · x close it (k end, 9 force) · s its session
      f hide finished agents · t light/dark theme · g/G top/bottom · r refresh · q quit";

#[derive(Clone)]
pub enum RowRef {
    Session(usize),
    Agent(usize, usize),
    Orphan(usize),
    Terminal(usize),
    Job(usize, usize),
    Port(usize),
    /// Non-selectable separator between live and recently closed sessions.
    Divider,
    /// Non-selectable project header when grouping (index into `App::groups`).
    Group(usize),
}

impl RowRef {
    /// Headers and dividers can't be selected.
    pub fn is_header(&self) -> bool {
        matches!(self, RowRef::Divider | RowRef::Group(_))
    }
}

/// The full-window conversation view (`v`).
pub struct ConvoView {
    pub title: String,
    pub tool: providers::Tool,
    pub path: PathBuf,
    sidechain: bool,
    size: u64,
    pub items: Vec<convo::Item>,
    /// lines scrolled up from the bottom (0 = following the latest)
    pub from_bottom: u16,
}

impl ConvoView {
    fn reload_if_changed(&mut self) {
        let size = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        if size != self.size {
            self.size = size;
            self.items = convo::load(&self.path, self.tool, self.sidechain);
        }
    }
}

/// A project heading in grouped view.
pub struct GroupInfo {
    pub path: String,
    pub live: usize,
    pub total: usize,
    pub cost: f64,
    pub estimated: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum View {
    Sessions,
    Terminals,
    Ports,
    Usage,
}

pub enum Target {
    Tty(String),
    App(String),
    /// a closed session: run its resume command
    Resume(resume::Plan),
}

fn phase_of(s: &Session) -> Phase {
    if s.awaiting_approval {
        Phase::Approval
    } else if s.stuck().is_some() {
        Phase::Stuck
    } else if s.t.is_busy() {
        Phase::Busy
    } else if s.needs_you() && s.t.last_stop.as_deref() == Some("error") {
        Phase::Error
    } else if s.needs_you() {
        Phase::NeedsYou
    } else {
        Phase::Other
    }
}

/// (title, subtitle, body) for each live session that was working at the last refresh and now
/// needs you.
fn notifications(before: &std::collections::HashMap<String, Phase>, sessions: &[Session], settings: &settings::Settings) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for s in sessions.iter().filter(|s| s.live() && !settings.hides(s.tool.label())) {
        if before.get(&s.key).copied() != Some(Phase::Busy) {
            continue;
        }
        let place = s.tty.as_deref().map(|t| format!(" · {}", t.trim_start_matches("tty"))).unwrap_or_default();
        let subtitle = format!("{}{place}", s.tool.label());
        let title = match phase_of(s) {
            Phase::Approval => format!("Approve {}?", s.t.last_tool.as_deref().unwrap_or("a tool call")),
            Phase::NeedsYou => "Waiting for you".to_string(),
            Phase::Stuck => format!("Looks stuck: {}", s.stuck().unwrap_or_default().trim_start_matches(|c| c != ' ').trim()),
            Phase::Error => "Stopped with an error".to_string(),
            _ => continue,
        };
        out.push((title, subtitle, s.title()));
    }
    out
}

/// What a live session was doing at the last refresh, for notifications.
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Busy,
    NeedsYou,
    Error,
    Approval,
    Stuck,
    Other,
}

/// A short message shown in place of the key hints.
pub struct Flash {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

pub struct App {
    view: View,
    pub flash: Option<Flash>,
    focus_tx: mpsc::Sender<Result<String, String>>,
    focus_rx: mpsc::Receiver<Result<String, String>>,
    /// selection remembered per view
    saved_sel: [Option<String>; 4],
    /// the Usage tab: days shown (7, 30 or 90) and the report
    pub usage_days: i64,
    pub usage: Option<usage::Report>,
    snap: Snapshot,
    show_recent: bool,
    hide_finished: bool,
    /// live sessions the user folded
    collapsed: HashSet<String>,
    /// closed sessions the user unfolded (closed sessions start folded)
    expanded: HashSet<String>,
    rows: Vec<(String, RowRef)>,
    state: TableState,
    selected_key: Option<String>,
    detail_scroll: u16,
    pub settings: settings::Settings,
    pub hosts: settings::Hosts,
    /// each live session's phase at the last refresh (None until the first refresh)
    phases: Option<std::collections::HashMap<String, Phase>>,
    /// show made-up data (`--demo`) instead of scanning
    demo: bool,
    /// running headless as `--watch`
    watching: bool,
    /// how far back closed sessions go (`a` cycles)
    pub history: History,
    /// the configured recent window, in ms (config `recent_hours` or `--recent`)
    base_window_ms: i64,
    /// refresh right after the next draw (so a slow load shows its message first)
    refresh_soon: bool,
    /// the conversation view, when open
    pub convo: Option<ConvoView>,
    /// group sessions by project (`p`)
    pub group: bool,
    pub groups: Vec<GroupInfo>,
    /// folder -> project root (the enclosing git repository), cached
    projects: std::collections::HashMap<String, String>,
    /// waiting for the second key of `y` (copy what?)
    pub copying: bool,
    /// asking which agent to start (`N`): the folder, and where it would open
    pub starting: Option<(String, Option<String>, Vec<(char, providers::Tool, &'static str)>)>,
    /// asking how to stop a session (`x`): its pid, title, tty and terminal app
    pub stopping: Option<(focus::ProcessTarget, String, Option<String>, String)>,
    /// asking how to close a port (`x` in Ports): pid, port, process name
    pub closing: Option<(focus::ProcessTarget, u16, String)>,
    /// search text (`/`); every word must match
    pub query: String,
    /// typing into the search box
    pub searching: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum History {
    Live,
    Recent,
    Week,
    All,
}

impl History {
    fn next(self) -> Self {
        match self {
            History::Live => History::Recent,
            History::Recent => History::Week,
            History::Week => History::All,
            History::All => History::Live,
        }
    }

    pub fn label(self, base_ms: i64) -> String {
        match self {
            History::Live => "live only".into(),
            History::Recent => {
                let h = base_ms as f64 / 3_600_000.0;
                if h >= 48.0 && h % 24.0 == 0.0 { format!("{} days", h / 24.0) } else { format!("{h}h") }
            }
            History::Week => "7 days".into(),
            History::All => "all history".into(),
        }
    }
}

/// Does every word of the query appear in what we know about the session?
pub fn session_matches(s: &Session, words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    let mut hay = vec![
        s.title(),
        s.t.cwd.clone(),
        s.tool.label().to_string(),
        s.t.model.clone().unwrap_or_default(),
        s.t.first_user.clone().unwrap_or_default(),
        s.tty.clone().unwrap_or_default(),
        s.host.clone().unwrap_or_default(),
        // what the list shows (VS Code, s001)
        s.host.as_deref().map(ui::short_app).unwrap_or_default(),
        s.tty.as_deref().map(|t| t.trim_start_matches("tty").to_string()).unwrap_or_default(),
    ];
    for a in &s.agents {
        hay.push(format!("{} {} {}", a.id, a.agent, a.task));
    }
    let hay = hay.join("\n").to_lowercase();
    words.iter().all(|w| hay.contains(w.as_str()))
}

pub fn terminal_matches(t: &terms::Terminal, words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    let mut hay = vec![t.tty.clone(), t.short_tty(), t.app.clone(), ui::short_app(&t.app), t.cwd()];
    hay.extend(t.foreground.iter().map(|p| p.cmdline.clone()));
    hay.extend(t.jobs.iter().map(|p| p.cmdline.clone()));
    if let Some(l) = &t.session {
        hay.push(format!("{} {}", l.tool.label(), l.title));
    }
    let hay = hay.join("\n").to_lowercase();
    words.iter().all(|w| hay.contains(w.as_str()))
}

pub fn port_matches(p: &ports::Port, words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    let mut hay = vec![p.port.to_string(), format!(":{}", p.port), p.proc.cmdline.clone(), p.proc.cwd.clone(), p.proc.pid.to_string()];
    hay.extend(p.addrs.iter().cloned());
    hay.extend(p.tty.clone());
    if let Some(l) = &p.session {
        hay.push(format!("{} {}", l.tool.label(), l.title));
    }
    let hay = hay.join("\n").to_lowercase();
    words.iter().all(|w| hay.contains(w.as_str()))
}

impl App {
    /// `a`: live → recent → 7 days → all history → live.
    pub fn cycle_history(&mut self) {
        self.history = self.history.next();
        self.show_recent = self.history != History::Live;
        if self.history == History::All {
            self.flash("Loading all history…", false);
        }
        self.refresh_soon = true;
        self.rebuild_rows();
    }

    fn new_inner(base_window_ms: i64, demo: bool) -> Self {
        let (focus_tx, focus_rx) = mpsc::channel();
        let a = Self {
            view: View::Sessions,
            flash: None,
            focus_tx,
            focus_rx,
            saved_sel: [None, None, None, None],
            usage_days: 30,
            usage: None,
            snap: Snapshot { sessions: vec![], orphan_procs: vec![], terminals: vec![], ports: vec![] },
            show_recent: false,
            hide_finished: false,
            collapsed: HashSet::new(),
            expanded: HashSet::new(),
            rows: vec![],
            state: TableState::default(),
            selected_key: None,
            detail_scroll: 0,
            settings: settings::Settings::load(),
            hosts: settings::Hosts::load(),
            phases: None,
            demo,
            watching: false,
            history: History::Live,
            base_window_ms,
            convo: None,
            group: false,
            groups: vec![],
            projects: std::collections::HashMap::new(),
            refresh_soon: false,
            query: String::new(),
            searching: false,
            copying: false,
            stopping: None,
            closing: None,
            starting: None,
        };
        ui::set_light(a.settings.light);
        a
    }

    /// The session the selection belongs to (a sub-agent row counts as its session).
    fn selected_session(&self) -> Option<&Session> {
        match self.selected() {
            Some(RowRef::Session(i)) | Some(RowRef::Agent(i, _)) => self.snap.sessions.get(*i),
            _ => None,
        }
    }

    /// `y` then a key: copy part of the selected session.
    fn copy_part(&mut self, key: char) {
        if self.demo {
            return self.flash("Unavailable in demo mode", false);
        }
        let Some(s) = self.selected_session() else { return self.flash("Select a session first", true) };
        let (what, text) = match key {
            'r' => match resume::plan(s, self.hosts.get(&s.key).map(String::as_str)) {
                Ok(p) => ("resume command", format!("cd {} && {}", shell_quote(&p.cwd), p.command)),
                Err(e) => return self.flash(e, true),
            },
            'i' => ("session id", s.t.id.clone()),
            'f' => ("transcript path", s.path.display().to_string()),
            'd' => ("folder", s.t.cwd.clone()),
            'l' => match &s.t.last_text {
                Some(t) => ("last reply", t.clone()),
                None => return self.flash("No reply to copy yet", true),
            },
            _ => return self.flash("Nothing copied", false),
        };
        if text.is_empty() {
            return self.flash(format!("No {what} for this session"), true);
        }
        match export::copy(&text) {
            Ok(()) => self.flash(format!("Copied the {what}"), false),
            Err(e) => self.flash(format!("Couldn't copy: {e}"), true),
        }
    }

    /// `N`: ask which agent to start in the selected session's folder.
    fn ask_start(&mut self) {
        if self.demo {
            return self.flash("Unavailable in demo mode", false);
        }
        let (cwd, host) = match self.selected_session() {
            Some(s) if !s.t.cwd.is_empty() => (s.t.cwd.clone(), self.hosts.get(&s.key).cloned().or(s.host.clone())),
            _ => (std::env::var("HOME").unwrap_or_default(), None),
        };
        let agents = resume::startable();
        if agents.is_empty() {
            return self.flash("None of pi, claude or codex is on your PATH", true);
        }
        self.starting = Some((cwd, host, agents));
    }

    fn start(&mut self, key: char) {
        let Some((cwd, host, agents)) = self.starting.take() else { return };
        let Some((_, tool, _)) = agents.iter().find(|(k, _, _)| *k == key) else { return self.flash("Nothing started", false) };
        match resume::new_session(*tool, &cwd, host.as_deref()) {
            Ok(plan) => {
                self.flash(format!("Starting {} in {}…", tool.label(), plan.place.describe()), false);
                let tx = self.focus_tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(resume::launch(&plan).map(|_| format!("Started {} in {}", plan.command, ui::home_rel(&plan.cwd))));
                });
            }
            Err(e) => self.flash(e, true),
        }
    }

    /// `x`: ask how to stop the selected live session.
    fn ask_stop(&mut self) {
        let Some(s) = self.selected_session() else { return self.flash("Select a session first", true) };
        let Some(p) = &s.proc else { return self.flash("This session isn't running", true) };
        let app = s
            .tty
            .as_ref()
            .and_then(|t| self.snap.terminals.iter().find(|x| &x.tty == t))
            .map(|t| t.app.clone())
            .unwrap_or_default();
        self.stopping = Some((focus::ProcessTarget { pid: p.pid, start_ms: p.start_ms }, s.title(), s.tty.clone(), app));
    }

    /// The answer to `x`: `i` interrupt the turn (Esc), `k` end the session.
    fn stop(&mut self, how: char) {
        let Some((target, title, tty, app)) = self.stopping.take() else { return };
        if self.demo {
            return self.flash("Demo: nothing was stopped", false);
        }
        let tx = self.focus_tx.clone();
        match (how, tty) {
            ('i', Some(tty)) => {
                self.flash("Pressing Esc…", false);
                std::thread::spawn(move || {
                    let _ = tx.send(target.interrupt(&tty, &app));
                });
            }
            ('i', None) => self.flash("This session has no terminal to press Esc in", true),
            ('k', _) => {
                self.flash(format!("Ending “{}”…", ui::one_line(&title, 40)), false);
                std::thread::spawn(move || {
                    let _ = tx.send(focus::terminate(target, false));
                });
            }
            _ => self.flash("Left it running", false),
        }
    }

    /// `x` in Ports: ask how to close the selected port.
    fn ask_close(&mut self) {
        let Some(RowRef::Port(i)) = self.selected() else { return self.flash("Select a port first", true) };
        let p = &self.snap.ports[*i];
        if p.proc.pid == std::process::id() {
            return self.flash("That's whosup itself", true);
        }
        self.closing = Some((focus::ProcessTarget { pid: p.proc.pid, start_ms: p.proc.start_ms }, p.port, p.proc.name.clone()));
    }

    /// The answer to `x` in Ports: `k` end the process (SIGTERM), `9` kill it.
    fn close_port(&mut self, how: char) {
        let Some((target, port, name)) = self.closing.take() else { return };
        let force = match how {
            'k' => false,
            '9' => true,
            _ => return self.flash("Left it open", false),
        };
        if self.demo {
            return self.flash(format!("Closed port {port} (demo: nothing was stopped)"), false);
        }
        self.flash(format!("Closing port {port} ({name})…"), false);
        let tx = self.focus_tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(ports::close(target, port, force));
        });
        self.refresh_soon = true;
    }

    /// `o` in Ports: open http://localhost:<port> in the browser.
    fn open_port(&mut self) {
        if self.demo {
            return self.flash("Unavailable in demo mode", false);
        }
        let Some(RowRef::Port(i)) = self.selected() else { return };
        let url = self.snap.ports[*i].url();
        match std::process::Command::new("open").arg(&url).status() {
            Ok(st) if st.success() => self.flash(format!("Opened {url}"), false),
            _ => self.flash(format!("Couldn't open {url}"), true),
        }
    }

    /// `e`: write the selected session's conversation to ~/Downloads as Markdown.
    fn export_session(&mut self) {
        if self.demo {
            return self.flash("Unavailable in demo mode", false);
        }
        let Some(s) = self.selected_session() else { return self.flash("Select a session first", true) };
        if s.path.as_os_str().is_empty() {
            return self.flash("No transcript for this session", true);
        }
        let items = convo::load(&s.path, s.tool, false);
        let md = export::markdown(s, &items, export::local_time);
        let dir = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("Downloads");
        let file = dir.join(export::file_name(&s.title(), data::now_ms()));
        match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&file, md)) {
            Ok(()) => self.flash(format!("Exported to {}", ui::home_rel(&file.display().to_string())), false),
            Err(e) => self.flash(format!("Couldn't export: {e}"), true),
        }
    }

    /// `v`: open the selected session's (or sub-agent's) whole conversation.
    pub fn open_convo(&mut self) {
        if self.demo {
            return self.flash("Unavailable in demo mode", false);
        }
        let (title, tool, path, sidechain) = match self.selected() {
            Some(RowRef::Session(i)) => {
                let s = &self.snap.sessions[*i];
                (s.title(), s.tool, s.path.clone(), false)
            }
            Some(RowRef::Agent(i, j)) => {
                let a = &self.snap.sessions[*i].agents[*j];
                let tool = match a.source {
                    data::AgentSource::Chalking => providers::Tool::Pi,
                    data::AgentSource::ClaudeTask => providers::Tool::Claude,
                    data::AgentSource::CodexAgent => providers::Tool::Codex,
                    data::AgentSource::OpencodeTask => providers::Tool::Opencode,
                    data::AgentSource::PiSubagents => return self.flash("This background run has no transcript to show", true),
                };
                let Some(p) = a.path.clone() else { return self.flash("No transcript for this agent", true) };
                (format!("{} · {}", a.id, crate::ui::one_line(&a.task, 60)), tool, p, true)
            }
            _ => return self.flash("Select a session or agent to read its conversation", true),
        };
        let virtual_path = opencode::id_of(&path).is_some() || more_agents::aider_parts(&path).is_some();
        if path.as_os_str().is_empty() || (!path.exists() && !virtual_path) {
            return self.flash("No transcript for this session", true);
        }
        let mut v = ConvoView { title, tool, path, sidechain, size: u64::MAX, items: vec![], from_bottom: 0 };
        v.reload_if_changed();
        if v.items.is_empty() {
            return self.flash("Nothing in this conversation yet", true);
        }
        self.convo = Some(v);
    }

    /// The git repository a folder belongs to (its folder), else the folder itself.
    fn project_of(&mut self, cwd: &str) -> String {
        if let Some(p) = self.projects.get(cwd) {
            return p.clone();
        }
        let mut dir = std::path::Path::new(cwd);
        let root = loop {
            if dir.join(".git").exists() {
                break dir.display().to_string();
            }
            match dir.parent() {
                Some(p) if p.as_os_str().len() > 1 => dir = p,
                _ => break cwd.to_string(),
            }
        };
        self.projects.insert(cwd.to_string(), root.clone());
        root
    }

    /// The window the configured "recent" covers, for labels.
    pub fn scanner_window(&self) -> i64 {
        self.base_window_ms
    }

    pub fn query_words(&self) -> Vec<String> {
        self.query.to_lowercase().split_whitespace().map(String::from).collect()
    }

    fn visible_sessions(&self) -> impl Iterator<Item = (usize, &Session)> {
        let words = self.query_words();
        // a search looks through closed sessions too
        let show_recent = self.show_recent || !words.is_empty();
        let settings = &self.settings;
        self.snap
            .sessions
            .iter()
            .enumerate()
            .filter(move |(_, s)| !settings.hides(s.tool.label()))
            .filter(move |(_, s)| show_recent || s.live() || s.running_agents() > 0)
            .filter(move |(_, s)| session_matches(s, &words))
    }

    fn rebuild_rows(&mut self) {
        let mut rows = Vec::new();
        if self.view == View::Usage {
            return self.finish_rows(rows);
        }
        if self.view == View::Ports {
            // started from your terminals and agents first, then ports apps keep open
            let words = self.query_words();
            let mut shown: Vec<usize> = (0..self.snap.ports.len()).filter(|&i| port_matches(&self.snap.ports[i], &words)).collect();
            shown.sort_by_key(|&i| self.snap.ports[i].port);
            let (yours, apps): (Vec<usize>, Vec<usize>) = shown.into_iter().partition(|&i| self.snap.ports[i].yours());
            for &i in &yours {
                rows.push((self.snap.ports[i].key.clone(), RowRef::Port(i)));
            }
            if !apps.is_empty() {
                rows.push(("div:apps".to_string(), RowRef::Divider));
            }
            for &i in &apps {
                rows.push((self.snap.ports[i].key.clone(), RowRef::Port(i)));
            }
            return self.finish_rows(rows);
        }
        if self.view == View::Terminals {
            let words = self.query_words();
            for (i, t) in self.snap.terminals.iter().enumerate() {
                if !terminal_matches(t, &words) {
                    continue;
                }
                rows.push((t.key.clone(), RowRef::Terminal(i)));
                for (j, job) in t.jobs.iter().enumerate() {
                    rows.push((format!("{}:job:{}", t.key, job.pid), RowRef::Job(i, j)));
                }
            }
            return self.finish_rows(rows);
        }
        let mut divided = false;
        let mut visible: Vec<usize> = self.visible_sessions().map(|(i, _)| i).collect();
        // grouped: projects ordered by their most recent activity, sessions in the usual order
        let mut group_of: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        self.groups.clear();
        if self.group {
            let roots: Vec<String> = visible.iter().map(|&i| self.project_of(&self.snap.sessions[i].t.cwd.clone())).collect();
            let mut order: Vec<String> = Vec::new();
            let mut latest: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
            for (&i, root) in visible.iter().zip(&roots) {
                let s = &self.snap.sessions[i];
                let at = if s.live() { i64::MAX } else { s.t.last_ts.unwrap_or(s.mtime) };
                let e = latest.entry(root.clone()).or_insert(at);
                *e = (*e).max(at);
                if !order.contains(root) {
                    order.push(root.clone());
                }
            }
            order.sort_by_key(|r| std::cmp::Reverse(latest[r]));
            for root in &order {
                let members: Vec<usize> = visible.iter().zip(&roots).filter(|(_, r)| *r == root).map(|(&i, _)| i).collect();
                let ss: Vec<&Session> = members.iter().map(|&i| &self.snap.sessions[i]).collect();
                self.groups.push(GroupInfo {
                    path: root.clone(),
                    live: ss.iter().filter(|s| s.live()).count(),
                    total: ss.len(),
                    cost: ss.iter().map(|s| s.t.cost).sum::<f64>() + 0.0,
                    estimated: ss.iter().any(|s| s.t.cost_estimated),
                });
                for i in members {
                    group_of.insert(i, self.groups.len() - 1);
                }
            }
            visible.sort_by_key(|i| group_of[i]);
        }
        let mut current_group = None;
        for i in visible {
            let s = &self.snap.sessions[i];
            if self.group {
                let g = group_of[&i];
                if current_group != Some(g) {
                    rows.push((format!("group:{}", self.groups[g].path), RowRef::Group(g)));
                    current_group = Some(g);
                }
            } else if !divided && !Self::open_by_default(s) {
                if !rows.is_empty() {
                    rows.push(("div:recent".to_string(), RowRef::Divider));
                }
                divided = true;
            }
            rows.push((s.key.clone(), RowRef::Session(i)));
            if self.is_collapsed(s) {
                continue;
            }
            for (j, a) in s.agents.iter().enumerate() {
                if self.hide_finished && !a.running {
                    continue;
                }
                rows.push((a.key.clone(), RowRef::Agent(i, j)));
            }
        }
        for (k, p) in self.snap.orphan_procs.iter().enumerate() {
            if !self.settings.hides(p.tool.label()) {
                rows.push((format!("p:{}", p.pid), RowRef::Orphan(k)));
            }
        }
        self.finish_rows(rows);
    }

    fn open_by_default(s: &Session) -> bool {
        s.live() || s.running_agents() > 0
    }

    pub fn is_collapsed(&self, s: &Session) -> bool {
        if Self::open_by_default(s) { self.collapsed.contains(&s.key) } else { !self.expanded.contains(&s.key) }
    }

    fn finish_rows(&mut self, rows: Vec<(String, RowRef)>) {
        self.rows = rows;
        let mut idx = self
            .selected_key
            .as_ref()
            .and_then(|k| self.rows.iter().position(|(rk, _)| rk == k))
            .unwrap_or_else(|| self.state.selected().unwrap_or(0).min(self.rows.len().saturating_sub(1)));
        while matches!(self.rows.get(idx), Some((_, r)) if r.is_header()) {
            idx += 1;
        }
        if idx >= self.rows.len() {
            idx = self.rows.iter().position(|(_, r)| !r.is_header()).unwrap_or(0);
        }
        self.state.select(if self.rows.is_empty() { None } else { Some(idx) });
        self.selected_key = self.state.selected().map(|i| self.rows[i].0.clone());
    }

    #[cfg(test)]
    fn new_demo(scanner: Scanner) -> Self {
        let mut a = Self::new_inner(scanner.recent_window_ms, true);
        a.apply_snapshot(demo::snapshot());
        a
    }

    fn requested_window(&self) -> i64 {
        let history = match self.history {
            History::Live | History::Recent => self.base_window_ms,
            History::Week => self.base_window_ms.max(7 * 24 * 3_600_000),
            History::All => i64::MAX / 4,
        };
        if self.view == View::Usage {
            history.max(self.usage_days * 24 * 3_600_000)
        } else {
            history
        }
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot) {
        self.snap = snapshot;
        if let Some(v) = self.convo.as_mut() {
            v.reload_if_changed();
        }
        if !self.demo {
            self.remember_hosts();
            self.notify_changes();
        }
        if self.view == View::Usage {
            self.build_usage();
        }
        if !self.watching {
            self.rebuild_rows();
            if self.history == History::All && self.flash.as_ref().is_some_and(|f| f.text == "Loading all history…") {
                self.flash(format!("All history: {} sessions", self.snap.sessions.len()), false);
            }
        }
    }

    /// Remember the app each live session runs in, so it can be resumed there once closed.
    fn remember_hosts(&mut self) {
        for s in self.snap.sessions.iter().filter(|s| s.live() && !s.path.as_os_str().is_empty()) {
            let app = match &s.tty {
                Some(tty) => self.snap.terminals.iter().find(|t| &t.tty == tty).map(|t| t.app.clone()),
                None => s.host.clone(),
            };
            if let Some(app) = app.filter(|a| !matches!(a.as_str(), "" | "editor" | "terminal" | "ssh" | "screen" | "zellij")) {
                self.hosts.record(&s.key, &app);
            }
        }
        self.hosts.flush();
    }

    /// Notify (when enabled) as a live session finishes its turn or hits an error.
    /// Notify as a live session finishes its turn, wants approval, looks stuck or errors: when
    /// notifications are on (always in `--watch`), and not when a watcher is already doing it.
    fn notify_changes(&mut self) {
        let now: std::collections::HashMap<String, Phase> =
            self.snap.sessions.iter().filter(|s| s.live()).map(|s| (s.key.clone(), phase_of(s))).collect();
        let enabled = self.watching || (self.settings.notify && !watch::running());
        if let (Some(before), true) = (&self.phases, enabled) {
            for (title, subtitle, body) in notifications(before, &self.snap.sessions, &self.settings) {
                notify(&title, &subtitle, &body);
            }
        }
        self.phases = Some(now);
    }

    fn move_sel(&mut self, d: isize) {
        if self.rows.is_empty() {
            return;
        }
        let cur = self.state.selected().unwrap_or(0) as isize;
        let last = self.rows.len() as isize - 1;
        let mut n = (cur + d).clamp(0, last);
        // never rest on the divider: keep going the same way, or back off at the ends
        let step = if d >= 0 { 1 } else { -1 };
        while self.rows[n as usize].1.is_header() {
            if (0..=last).contains(&(n + step)) {
                n += step;
            } else {
                // nothing selectable that way: back the other way from where we were
                n = cur;
                break;
            }
        }
        let n = n as usize;
        if self.state.selected() != Some(n) {
            self.detail_scroll = 0;
        }
        self.state.select(Some(n));
        self.selected_key = Some(self.rows[n].0.clone());
    }

    fn selected(&self) -> Option<&RowRef> {
        self.state.selected().and_then(|i| self.rows.get(i)).map(|(_, r)| r)
    }

    /// Recompute the Usage report (loading enough history to cover its range).
    fn build_usage(&mut self) {
        let roots: std::collections::HashMap<String, String> = self
            .snap
            .sessions
            .iter()
            .map(|s| s.t.cwd.clone())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .map(|c| (c.clone(), self.project_of(&c)))
            .collect();
        let project = |c: &str| roots.get(c).cloned().unwrap_or_else(|| c.to_string());
        let sessions = self.snap.sessions.iter().filter(|s| !self.settings.hides(s.tool.label()));
        self.usage = Some(usage::build(sessions, &project, data::day_of(data::now_ms()), self.usage_days));
        // the numbers are in: drop the "adding up" message
        if self.flash.as_ref().is_some_and(|f| f.text.ends_with('…') && (f.text.starts_with("Adding up") || f.text.starts_with("Usage over"))) {
            self.flash = None;
        }
    }

    fn set_view(&mut self, v: View) {
        if v == self.view {
            return;
        }
        if self.view == View::Usage {
            self.refresh_soon = true;
        }
        self.saved_sel[self.view as usize] = self.selected_key.take();
        self.view = v;
        self.selected_key = self.saved_sel[v as usize].clone();
        self.state.select(Some(0));
        self.detail_scroll = 0;
        if v == View::Usage {
            self.flash("Adding up usage…", false);
            self.refresh_soon = true;
        }
        self.rebuild_rows();
    }

    fn flash(&mut self, text: impl Into<String>, error: bool) {
        self.flash = Some(Flash { text: text.into(), error, at: Instant::now() });
    }

    /// Where Enter should take you: a terminal tab, or (no tty) the app the session runs in.
    fn selected_target(&self) -> Result<Target, String> {
        // a closed session (or a sub-agent of one): resume it
        if let Some(RowRef::Session(i)) | Some(RowRef::Agent(i, _)) = self.selected() {
            let s = &self.snap.sessions[*i];
            if !s.live() && !s.path.as_os_str().is_empty() {
                return resume::plan(s, self.hosts.get(&s.key).map(String::as_str)).map(Target::Resume);
            }
        }
        match self.selected_tty() {
            Ok(tty) => Ok(Target::Tty(tty)),
            Err(e) => {
                let host = match self.selected() {
                    Some(RowRef::Session(i)) | Some(RowRef::Agent(i, _)) => {
                        let s = &self.snap.sessions[*i];
                        s.live().then(|| s.host.clone()).flatten()
                    }
                    Some(RowRef::Orphan(k)) => self.snap.orphan_procs[*k].host.clone(),
                    _ => None,
                };
                match host.as_deref() {
                    Some("editor") | None => Err(e),
                    Some(app) => Ok(Target::App(app.to_string())),
                }
            }
        }
    }

    /// The tty of whatever is selected: a terminal, or the terminal a session runs in.
    fn selected_tty(&self) -> Result<String, String> {
        let term_of_pid = |pid: u32| {
            self.snap.terminals.iter().find(|t| t.foreground.iter().any(|p| p.pid == pid)).map(|t| t.tty.clone())
        };
        match self.selected() {
            Some(RowRef::Terminal(i)) | Some(RowRef::Job(i, _)) => Ok(self.snap.terminals[*i].tty.clone()),
            Some(RowRef::Session(i)) | Some(RowRef::Agent(i, _)) => {
                let s = &self.snap.sessions[*i];
                if let Some(tty) = &s.tty {
                    return Ok(tty.clone());
                }
                if s.app_live {
                    return Err(format!("This {} thread runs in an app, not a terminal", s.tool.label()));
                }
                if !s.live() {
                    return Err("This session is closed".into());
                }
                Err("This session isn't running in a terminal whosup can see".into())
            }
            Some(RowRef::Port(i)) => {
                let p = &self.snap.ports[*i];
                p.tty.clone().ok_or_else(|| format!("{} isn't running in a terminal", p.proc.name))
            }
            Some(RowRef::Orphan(k)) => {
                term_of_pid(self.snap.orphan_procs[*k].pid).ok_or_else(|| "This process has no terminal".into())
            }
            _ => Err("Nothing selected".into()),
        }
    }

    /// Enter: bring the selected session's (or terminal's) tab to the front.
    fn activate(&mut self) {
        if self.demo {
            return self.flash("Unavailable in demo mode", false);
        }
        let target = match self.selected_target() {
            Ok(t) => t,
            Err(e) => return self.flash(e, true),
        };
        let tx = self.focus_tx.clone();
        match target {
            Target::Tty(tty) => {
                let apps: focus::AppByTty = self.snap.terminals.iter().map(|t| (t.tty.clone(), t.app.clone())).collect();
                let app = apps.get(&tty).cloned().unwrap_or_default();
                self.flash(format!("Switching to {} in {app}…", tty.trim_start_matches("tty")), false);
                std::thread::spawn(move || {
                    let _ = tx.send(focus::focus(&tty, &app, &apps));
                });
            }
            Target::App(app) => {
                self.flash(format!("Bringing {app} to the front…"), false);
                std::thread::spawn(move || {
                    let _ = tx.send(focus::activate_app(&app));
                });
            }
            Target::Resume(plan) => {
                if let Some(RowRef::Session(i)) | Some(RowRef::Agent(i, _)) = self.selected() {
                    let s = &self.snap.sessions[*i];
                    if matches!(plan.place, resume::Place::Terminal(_)) {
                        data::expect_resume(&s.key, s.tool, &s.t.cwd);
                    }
                }
                self.flash(format!("Resuming in {}…", plan.place.describe()), false);
                std::thread::spawn(move || {
                    let _ = tx.send(resume::launch(&plan));
                });
            }
        }
    }

    /// From a terminal row, show the agent session running in it.
    fn show_session(&mut self) {
        let link = match self.selected() {
            Some(RowRef::Terminal(i)) => self.snap.terminals[*i].session.as_ref(),
            Some(RowRef::Port(i)) => self.snap.ports[*i].session.as_ref(),
            _ => return,
        };
        match link.and_then(|l| l.key.clone()) {
            Some(key) => {
                self.set_view(View::Sessions);
                self.selected_key = Some(key);
                self.rebuild_rows();
            }
            None => self.flash(if self.view == View::Ports { "No agent session started this" } else { "No agent session in this terminal" }, true),
        }
    }

    fn poll_focus(&mut self) {
        while let Ok(r) = self.focus_rx.try_recv() {
            match r {
                Ok(m) => self.flash(m, false),
                Err(e) => self.flash(e, true),
            }
        }
    }

    fn set_collapsed(&mut self, collapse: bool) {
        let si = match self.selected() {
            Some(RowRef::Session(i)) | Some(RowRef::Agent(i, _)) => *i,
            _ => return,
        };
        let s = &self.snap.sessions[si];
        let key = s.key.clone();
        let default_open = Self::open_by_default(s);
        match (collapse, default_open) {
            (true, true) => {
                self.collapsed.insert(key.clone());
            }
            (true, false) => {
                self.expanded.remove(&key);
            }
            (false, true) => {
                self.collapsed.remove(&key);
            }
            (false, false) => {
                self.expanded.insert(key.clone());
            }
        }
        if collapse {
            self.selected_key = Some(key);
        }
        self.rebuild_rows();
    }
}

fn print_once(snap: &Snapshot, all: bool) {
    for s in snap.sessions.iter().filter(|s| all || s.live() || s.running_agents() > 0) {
        let state = match (&s.proc, s.app_live) {
            (Some(p), _) => format!("pid {}", p.pid),
            (None, true) => "app".into(),
            (None, false) => "closed".into(),
        };
        println!(
            "{} {:<6} {}  [{}]  {}  {}  {}  {}",
            if s.live() { "●" } else { "○" },
            s.tool.label(),
            one_line(&s.title(), 50),
            state,
            home_rel(&s.t.cwd),
            short_model(s.t.model.as_deref().unwrap_or("")),
            if s.live() { s.t.activity() } else { "closed".into() },
            ui::cost_str(s.t.cost, s.t.cost_estimated)
        );
        for a in &s.agents {
            println!(
                "    {} {:<10} {:<8} {:<10} {:<14} {}",
                if a.running { "◆" } else { "◇" },
                a.id,
                a.agent,
                a.status,
                short_model(&a.model),
                one_line(&a.task, 60)
            );
        }
    }
    for p in &snap.orphan_procs {
        println!(
            "● {:<6} pid {} (no transcript) {}  in {}",
            p.tool.label(),
            p.pid,
            home_rel(&p.cwd),
            p.host.as_deref().unwrap_or("?")
        );
    }
    println!();
    for t in &snap.terminals {
        let what = match (&t.session, t.leader()) {
            (Some(l), _) => format!("{} · {}", l.tool.label(), one_line(&l.title, 50)),
            (None, Some(p)) => one_line(&p.cmdline, 60),
            (None, None) => format!("{} (prompt)", t.shell.as_ref().map(|s| s.name.as_str()).unwrap_or("shell")),
        };
        println!("{} {:<5} {:<9} {:<55} {}", if t.at_prompt() { "❯" } else { "▶" }, t.short_tty(), t.app, what, home_rel(&t.cwd()));
        for j in &t.jobs {
            println!("    & {} (pid {})", one_line(&j.cmdline, 60), j.pid);
        }
    }
    if !snap.ports.is_empty() {
        println!();
    }
    for p in &snap.ports {
        let from = match (&p.session, &p.tty) {
            (Some(l), _) => format!("{} · {}", l.tool.label(), one_line(&l.title, 40)),
            (None, Some(tty)) => tty.trim_start_matches("tty").to_string(),
            (None, None) if p.detached() => "detached".into(),
            (None, None) => "app".into(),
        };
        println!(
            "{} :{:<5} {:<40} {:<7} pid {:<6} {:<30} {}",
            if p.yours() { "▶" } else { "○" },
            p.port,
            one_line(&p.proc.cmdline, 40),
            if p.exposed() { "network" } else { "local" },
            p.proc.pid,
            from,
            if p.yours() { home_rel(&p.proc.cwd) } else { String::new() }
        );
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A macOS notification (in the background, so the UI never waits on it).
fn notify(title: &str, subtitle: &str, body: &str) {
    let q = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let script = format!(
        "display notification {} with title {} subtitle {} sound name \"Glass\"",
        q(body),
        q(&format!("whosup · {title}")),
        q(subtitle)
    );
    std::thread::spawn(move || {
        let _ = std::process::Command::new("osascript").arg("-e").arg(script).output();
    });
}

fn run(term: &mut DefaultTerminal, mut app: App, mut scanner: Scanner) -> std::io::Result<()> {
    let data_tick = Duration::from_millis(app.settings.refresh_ms);
    let frame = Duration::from_millis(80); // spinner cadence
    let mut last = Instant::now();
    let mut worker = if app.demo {
        None
    } else {
        app.refresh_soon = true;
        Some(refresh::Worker::spawn(move |window| {
            scanner.recent_window_ms = window;
            scanner.scan()
        }))
    };
    loop {
        app.poll_focus();
        if let Some(worker) = &mut worker {
            if let Some(snapshot) = worker.poll(app.requested_window())? {
                app.apply_snapshot(snapshot);
                last = Instant::now();
            }
            if worker.idle() && (app.refresh_soon || last.elapsed() >= data_tick) {
                worker.request(app.requested_window())?;
                app.refresh_soon = false;
            }
        } else if app.refresh_soon || last.elapsed() >= data_tick {
            app.refresh_soon = false;
            app.apply_snapshot(demo::snapshot());
            last = Instant::now();
        }
        term.draw(|f| ui::draw(f, &mut app))?;
        if event::poll(frame)? {
            if let Event::Key(k) = event::read()? {
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                // the conversation view takes the keys while it's open
                if let Some(v) = app.convo.as_mut() {
                    match k.code {
                        KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                        KeyCode::Esc | KeyCode::Char('v') | KeyCode::Char('q') => app.convo = None,
                        KeyCode::Up | KeyCode::Char('k') => v.from_bottom = v.from_bottom.saturating_add(1),
                        KeyCode::Down | KeyCode::Char('j') => v.from_bottom = v.from_bottom.saturating_sub(1),
                        KeyCode::PageUp | KeyCode::Char('K') => v.from_bottom = v.from_bottom.saturating_add(15),
                        KeyCode::PageDown | KeyCode::Char('J') => v.from_bottom = v.from_bottom.saturating_sub(15),
                        KeyCode::Char('g') | KeyCode::Home => v.from_bottom = u16::MAX,
                        KeyCode::Char('G') | KeyCode::End => v.from_bottom = 0,
                        _ => {}
                    }
                    continue;
                }
                // the key after `N`: which agent
                if app.starting.is_some() {
                    let c = if let KeyCode::Char(c) = k.code { c } else { ' ' };
                    app.start(c);
                    continue;
                }
                // the key after `x`: how to stop it
                if app.stopping.is_some() {
                    let c = if let KeyCode::Char(c) = k.code { c } else { ' ' };
                    app.stop(c);
                    continue;
                }
                // the key after `x` in Ports: how to close it
                if app.closing.is_some() {
                    let c = if let KeyCode::Char(c) = k.code { c } else { ' ' };
                    app.close_port(c);
                    continue;
                }
                // the key after `y`: what to copy
                if app.copying {
                    app.copying = false;
                    if let KeyCode::Char(c) = k.code {
                        app.copy_part(c);
                    }
                    continue;
                }
                // typing into the search box
                if app.searching {
                    match k.code {
                        KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                        KeyCode::Char(c) => app.query.push(c),
                        KeyCode::Backspace => {
                            app.query.pop();
                        }
                        KeyCode::Enter | KeyCode::Down | KeyCode::Up => app.searching = false,
                        KeyCode::Esc => {
                            app.searching = false;
                            app.query.clear();
                        }
                        _ => {}
                    }
                    app.rebuild_rows();
                    continue;
                }
                match k.code {
                    KeyCode::Char('/') => {
                        app.searching = true;
                    }
                    // Esc clears a search first, then quits
                    KeyCode::Esc if !app.query.is_empty() => {
                        app.query.clear();
                        app.rebuild_rows();
                    }
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                    KeyCode::Down | KeyCode::Char('j') => app.move_sel(1),
                    KeyCode::Up | KeyCode::Char('k') => app.move_sel(-1),
                    KeyCode::PageDown => app.move_sel(10),
                    KeyCode::PageUp => app.move_sel(-10),
                    KeyCode::Char('g') | KeyCode::Home => app.move_sel(-100_000),
                    KeyCode::Char('G') | KeyCode::End => app.move_sel(100_000),
                    KeyCode::Left | KeyCode::Char('h') => app.set_collapsed(true),
                    KeyCode::Right | KeyCode::Char('l') => app.set_collapsed(false),
                    KeyCode::Enter => app.activate(),
                    KeyCode::Char('s') if matches!(app.view, View::Terminals | View::Ports) => app.show_session(),
                    KeyCode::Char('x') if app.view == View::Ports => app.ask_close(),
                    KeyCode::Char('o') if app.view == View::Ports => app.open_port(),
                    KeyCode::Tab => {
                        let v = match app.view {
                            View::Sessions => View::Terminals,
                            View::Terminals => View::Ports,
                            View::Ports => View::Usage,
                            View::Usage => View::Sessions,
                        };
                        app.set_view(v)
                    }
                    KeyCode::BackTab => {
                        let v = match app.view {
                            View::Sessions => View::Usage,
                            View::Terminals => View::Sessions,
                            View::Ports => View::Terminals,
                            View::Usage => View::Ports,
                        };
                        app.set_view(v)
                    }
                    KeyCode::Char('3') => app.set_view(View::Ports),
                    KeyCode::Char('4') => app.set_view(View::Usage),
                    KeyCode::Char('a') if app.view == View::Usage => {
                        app.usage_days = match app.usage_days {
                            7 => 30,
                            30 => 90,
                            _ => 7,
                        };
                        app.flash(format!("Usage over {} days…", app.usage_days), false);
                        app.refresh_soon = true;
                    }
                    KeyCode::Char('1') => app.set_view(View::Sessions),
                    KeyCode::Char('2') => app.set_view(View::Terminals),
                    KeyCode::Char('a') => app.cycle_history(),
                    KeyCode::Char('v') if app.view == View::Sessions => app.open_convo(),
                    KeyCode::Char('y') if app.view == View::Sessions => app.copying = true,
                    KeyCode::Char('e') if app.view == View::Sessions => app.export_session(),
                    KeyCode::Char('x') if app.view == View::Sessions => app.ask_stop(),
                    KeyCode::Char('N') => app.ask_start(),
                    KeyCode::Char('p') if app.view == View::Sessions => {
                        app.group = !app.group;
                        app.rebuild_rows();
                    }
                    KeyCode::Char('f') => {
                        app.hide_finished = !app.hide_finished;
                        app.rebuild_rows();
                    }
                    KeyCode::Char('r') => app.refresh_soon = true,
                    KeyCode::Char('t') => {
                        app.settings.light = !app.settings.light;
                        ui::set_light(app.settings.light);
                        let name = if app.settings.light { "Light theme" } else { "Dark theme" };
                        if app.demo {
                            app.flash(name, false);
                            continue;
                        }
                        match app.settings.save() {
                            Ok(()) => app.flash(name, false),
                            Err(e) => app.flash(format!("{name} (couldn't save it: {e})"), true),
                        }
                    }
                    KeyCode::Char('n') => {
                        if app.demo {
                            app.flash("Notifications disabled in demo mode", false);
                            continue;
                        }
                        app.settings.notify = !app.settings.notify;
                        let msg = if app.settings.notify {
                            "Notifications on: you'll hear when a session finishes or errors"
                        } else {
                            "Notifications off"
                        };
                        if app.settings.notify {
                            notify("Notifications on", "whosup", "This is what they look like");
                        }
                        match app.settings.save() {
                            Ok(()) => app.flash(msg, false),
                            Err(e) => app.flash(format!("{msg} (couldn't save it: {e})"), true),
                        }
                    }
                    KeyCode::Char('J') => app.detail_scroll = app.detail_scroll.saturating_add(3),
                    KeyCode::Char('K') => app.detail_scroll = app.detail_scroll.saturating_sub(3),
                    _ => {}
                }
            }
        }
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    // Action flags execute immediately, so check for conflicts in either order.
    if args.iter().any(|a| a == "--demo")
        && args.iter().any(|a| matches!(a.as_str(), "--watch" | "--install-service" | "--uninstall-service" | "--focus" | "--interrupt" | "--resume"))
    {
        eprintln!("--demo cannot be combined with live actions");
        std::process::exit(2);
    }
    let mut args = args.into_iter();
    let mut dir: Option<PathBuf> = std::env::var_os("PI_CODING_AGENT_DIR").map(PathBuf::from);
    let config = settings::Settings::load();
    if let Some(t) = &config.terminal {
        resume::set_default_terminal(t);
    }
    cost::set_prices(config.prices.clone());
    data::set_stuck_after_minutes(config.stuck_minutes);
    let mut hours: f64 = config.recent_hours;
    let mut once = false;
    let mut all = false;
    let mut demo = false;
    let mut watch_mode = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--dir" => dir = args.next().map(PathBuf::from),
            "--recent" => hours = args.next().and_then(|h| h.parse().ok()).unwrap_or(hours),
            "--once" => once = true,
            "--all" => all = true,
            "--demo" => demo = true,
            // resume the first closed session whose title or transcript path contains the text
            "--resume" => {
                let query = args.next().unwrap_or_default().to_lowercase();
                let dir = dir.clone().unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".pi/agent"));
                let mut scanner = Scanner::new(dir, (hours * 3_600_000.0) as i64);
                let snap = scanner.scan();
                let hosts = settings::Hosts::load();
                let Some(s) = snap.sessions.iter().find(|s| {
                    !s.live() && (s.title().to_lowercase().contains(&query) || s.key.to_lowercase().contains(&query))
                }) else {
                    eprintln!("no closed session matches {query:?} (closed in the last {hours} hours)");
                    std::process::exit(1);
                };
                let result = resume::plan(s, hosts.get(&s.key).map(String::as_str)).and_then(|p| {
                    println!("{} → {} ({}): {}", s.title(), p.place.describe(), p.because, p.command);
                    if matches!(p.place, resume::Place::Terminal(_)) {
                        data::expect_resume(&s.key, s.tool, &s.t.cwd);
                    }
                    resume::launch(&p)
                });
                match result {
                    Ok(m) => println!("{m}"),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            // press Esc in a tty's terminal (what `x` then `i` does), e.g. `whosup --interrupt ttys003`
            "--interrupt" => {
                let tty = args.next().unwrap_or_default();
                let terms = crate::terms::scan(&sysinfo::System::new_all());
                let app = terms.iter().find(|t| t.tty == tty).map(|t| t.app.clone()).unwrap_or_default();
                match focus::send_escape(&tty, &app) {
                    Ok(m) => println!("{m}"),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            "--watch" => watch_mode = true,
            "--install-service" => {
                match watch::install() {
                    Ok(m) => println!("{m}"),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            "--uninstall-service" => {
                match watch::uninstall() {
                    Ok(m) => println!("{m}"),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            // bring a tty's tab to the front, e.g. `whosup --focus ttys003`
            "--focus" => {
                let tty = args.next().unwrap_or_default();
                let terms = crate::terms::scan(&sysinfo::System::new_all());
                let apps: focus::AppByTty = terms.iter().map(|t| (t.tty.clone(), t.app.clone())).collect();
                let app = apps.get(&tty).cloned().unwrap_or_default();
                match focus::focus(&tty, &app, &apps) {
                    Ok(m) => println!("{m}"),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other}\n\n{HELP}");
                std::process::exit(2);
            }
        }
    }
    let dir = dir.unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".pi/agent"));
    models::load(&dir);
    let mut scanner = Scanner::new(dir, (hours * 3_600_000.0) as i64);

    if once {
        print_once(&if demo { demo::snapshot() } else { scanner.scan() }, all);
        return Ok(());
    }
    if watch_mode {
        return watch::run(App::new_inner(scanner.recent_window_ms, false), scanner);
    }
    let mut app = App::new_inner(scanner.recent_window_ms, demo);
    if demo {
        app.apply_snapshot(demo::snapshot());
    }
    let mut term = ratatui::init();
    let res = run(&mut term, app, scanner);
    ratatui::restore();
    res
}

#[cfg(test)]
mod render_test {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    /// Render real data: `WHOSUP_SIZE=120x30 WHOSUP_VIEW=terminals WHOSUP_SEL=3 WHOSUP_RECENT=1
    /// cargo test --release render -- --ignored --nocapture`. Also writes /tmp/whosup-<size>.html.
    #[test]
    #[ignore]
    fn render() {
        let env = |k: &str| std::env::var(k).ok();
        let (w, h) = env("WHOSUP_SIZE")
            .and_then(|s| s.split_once('x').map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap())))
            .unwrap_or((160u16, 40u16));
        let dir = PathBuf::from(std::env::var("HOME").unwrap()).join(".pi/agent");
        ui::set_light(env("WHOSUP_LIGHT").is_some());
        models::load(&dir);
        let hours: i64 = env("WHOSUP_WINDOW_H").and_then(|h| h.parse().ok()).unwrap_or(30);
        let mut scanner = Scanner::new(dir, hours * 3_600_000);
        let mut app = App::new_inner(scanner.recent_window_ms, env("WHOSUP_DEMO").is_some());
        let mut refresh = |app: &mut App| {
            scanner.recent_window_ms = app.requested_window();
            app.apply_snapshot(if app.demo { demo::snapshot() } else { scanner.scan() });
        };
        refresh(&mut app);
        if env("WHOSUP_RECENT").is_some() {
            app.cycle_history();
            refresh(&mut app);
        }
        app.hide_finished = env("WHOSUP_HIDE").is_some();
        app.rebuild_rows();
        if env("WHOSUP_VIEW").as_deref() == Some("terminals") {
            app.set_view(View::Terminals);
        }
        if env("WHOSUP_VIEW").as_deref() == Some("ports") {
            app.set_view(View::Ports);
        }
        if env("WHOSUP_VIEW").as_deref() == Some("usage") {
            app.set_view(View::Usage);
            refresh(&mut app);
        }
        if env("WHOSUP_GROUP").is_some() {
            app.group = true;
            app.rebuild_rows();
        }
        if let Some(k) = env("WHOSUP_START").and_then(|k| k.chars().next()) {
            app.ask_start();
            app.start(k);
            std::thread::sleep(std::time::Duration::from_secs(3));
            app.poll_focus();
            println!("flash: {}", app.flash.as_ref().map(|f| f.text.clone()).unwrap_or_default());
        }
        if env("WHOSUP_EXPORT").is_some() {
            app.export_session();
            app.copy_part('r');
            println!("flash: {}", app.flash.as_ref().map(|f| f.text.clone()).unwrap_or_default());
        }
        if let Some(q) = env("WHOSUP_QUERY") {
            app.query = q;
            app.searching = env("WHOSUP_CONVO").is_none();
            app.rebuild_rows();
        }
        if env("WHOSUP_CONVO").is_some() {
            app.open_convo();
        }
        if let Some(n) = env("WHOSUP_SEL").and_then(|n| n.parse::<isize>().ok()) {
            app.move_sel(n);
        }
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| ui::draw(f, &mut app)).unwrap();
        let buf = t.backend().buffer().clone();
        let mut html = String::from("<html><body style='margin:0;background:#1a1b26;width:max-content'><pre style='margin:0;padding:12px;font:13px/1.25 Menlo,monospace;color:#c0caf5'>");
        for y in 0..buf.area.height {
            let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect();
            println!("{line}");
            for x in 0..buf.area.width {
                let c = &buf[(x, y)];
                let col = |c: ratatui::style::Color| match c {
                    ratatui::style::Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
                    _ => "inherit".into(),
                };
                let bg = match c.bg { ratatui::style::Color::Reset => "transparent".into(), b => col(b) };
                let bold = if c.modifier.contains(ratatui::style::Modifier::BOLD) { "font-weight:bold;" } else { "" };
                let sym: String = c.symbol().chars().map(|ch| match ch {
                    '&' => "&amp;".to_string(),
                    '<' => "&lt;".to_string(),
                    '>' => "&gt;".to_string(),
                    c if c.is_ascii() => c.to_string(),
                    c => format!("&#{};", c as u32),
                }).collect();
                html.push_str(&format!("<span style='color:{};background:{};{bold}'>{sym}</span>", col(c.fg), bg));
            }
            html.push('\n');
        }
        html.push_str("</pre></body></html>");
        std::fs::write(format!("/tmp/whosup-{w}x{h}.html"), html).unwrap();
    }
}

/// README screenshots: the real UI on `--demo` data, drawn to SVG cell by cell.
/// `cargo test --release screenshots -- --ignored` writes docs/*.svg.
#[cfg(test)]
mod screenshots {
    use super::*;
    use ratatui::{backend::TestBackend, buffer::Buffer, style::Color, Terminal};

    const CW: f32 = 8.8; // cell width
    const CH: f32 = 19.0; // cell height
    const PAD: f32 = 18.0;
    const BAR: f32 = 34.0; // window title bar

    fn hex(c: Color, fallback: &str) -> String {
        match c {
            Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            _ => fallback.to_string(),
        }
    }

    fn esc(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    fn svg(buf: &Buffer, bg: &str, fg: &str, title: &str, chrome: &str) -> String {
        let (w, h) = (buf.area.width as f32 * CW, buf.area.height as f32 * CH);
        let (tw, th) = (w + PAD * 2.0, h + PAD * 2.0 + BAR);
        let mut o = String::new();
        o += &format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='{tw}' height='{th}' viewBox='0 0 {tw} {th}' shape-rendering='crispEdges'>\n\
             <rect width='{tw}' height='{th}' rx='12' fill='{bg}'/>\n\
             <rect width='{tw}' height='{BAR}' rx='12' fill='{chrome}'/><rect y='{y}' width='{tw}' height='12' fill='{chrome}'/>\n\
             <circle cx='22' cy='17' r='6' fill='#ff5f57'/><circle cx='42' cy='17' r='6' fill='#febc2e'/><circle cx='62' cy='17' r='6' fill='#28c840'/>\n\
             <text x='{cx}' y='22' text-anchor='middle' font-family='-apple-system,Segoe UI,sans-serif' font-size='12.5' fill='{fg}' opacity='0.6'>{title}</text>\n\
             <g transform='translate({PAD},{oy})' font-family='Menlo,SF Mono,Monaco,Consolas,monospace' font-size='14.2'>\n",
            y = BAR - 12.0,
            cx = tw / 2.0,
            oy = BAR + PAD
        );
        for y in 0..buf.area.height {
            let top = y as f32 * CH;
            // backgrounds, merged into runs
            let mut x = 0;
            while x < buf.area.width {
                let c = &buf[(x, y)];
                if let Color::Rgb(..) = c.bg {
                    let start = x;
                    while x < buf.area.width && buf[(x, y)].bg == c.bg {
                        x += 1;
                    }
                    o += &format!(
                        "<rect x='{:.1}' y='{:.1}' width='{:.1}' height='{CH}' fill='{}'/>\n",
                        start as f32 * CW,
                        top,
                        (x - start) as f32 * CW + 0.4,
                        hex(c.bg, bg)
                    );
                } else {
                    x += 1;
                }
            }
            // glyphs: blocks and box lines as shapes, everything else as positioned text
            let mut run: Option<(String, bool, Vec<f32>, String)> = None; // fg, bold, xs, text
            // one <text> per character: every renderer honours a single x, not all honour x lists
            let flush = |run: &mut Option<(String, bool, Vec<f32>, String)>, o: &mut String| {
                if let Some((f, b, xs, t)) = run.take() {
                    *o += &format!("<g fill='{f}'{}>", if b { " font-weight='bold'" } else { "" });
                    for (x, ch) in xs.iter().zip(t.chars()) {
                        *o += &format!("<text x='{x:.1}' y='{:.1}'>{}</text>", top + CH * 0.72, esc(&ch.to_string()));
                    }
                    *o += "</g>\n";
                }
            };
            for x in 0..buf.area.width {
                let c = &buf[(x, y)];
                let sym = c.symbol();
                let f = hex(c.fg, fg);
                let (l, m, r) = (x as f32 * CW, x as f32 * CW + CW / 2.0, (x + 1) as f32 * CW);
                let (t, mid, b) = (top, top + CH / 2.0, top + CH);
                let line = |d: String| format!("<path d='{d}' stroke='{f}' stroke-width='1.2' fill='none'/>\n");
                let shape = match sym {
                    " " | "" => Some(String::new()),
                    "█" => Some(format!("<rect x='{l:.1}' y='{t:.1}' width='{:.1}' height='{:.1}' fill='{f}'/>\n", CW + 0.4, CH + 0.4)),
                    "▀" => Some(format!("<rect x='{l:.1}' y='{t:.1}' width='{:.1}' height='{:.1}' fill='{f}'/>\n", CW + 0.4, CH / 2.0 + 0.3)),
                    "▄" => Some(format!("<rect x='{l:.1}' y='{mid:.1}' width='{:.1}' height='{:.1}' fill='{f}'/>\n", CW + 0.4, CH / 2.0 + 0.4)),
                    "▌" => Some(format!("<rect x='{l:.1}' y='{t:.1}' width='{:.1}' height='{CH}' fill='{f}'/>\n", CW * 0.4)),
                    // lower eighth blocks (bar charts): exact rectangles, not font glyphs
                    "▁" | "▂" | "▃" | "▅" | "▆" | "▇" => {
                        let eighths = "▁▂▃▄▅▆▇".chars().position(|c| sym.starts_with(c)).unwrap_or(0) as f32 + 1.0;
                        let hh = CH * eighths / 8.0;
                        Some(format!("<rect x='{l:.1}' y='{:.1}' width='{:.1}' height='{:.1}' fill='{f}'/>\n", b - hh, CW + 0.4, hh + 0.3))
                    }
                    "─" => Some(line(format!("M{l:.1} {mid:.1}H{r:.1}"))),
                    "│" => Some(line(format!("M{m:.1} {t:.1}V{b:.1}"))),
                    "╭" => Some(line(format!("M{r:.1} {mid:.1}Q{m:.1} {mid:.1} {m:.1} {b:.1}"))),
                    "╮" => Some(line(format!("M{l:.1} {mid:.1}Q{m:.1} {mid:.1} {m:.1} {b:.1}"))),
                    "╰" => Some(line(format!("M{m:.1} {t:.1}Q{m:.1} {mid:.1} {r:.1} {mid:.1}"))),
                    "╯" => Some(line(format!("M{m:.1} {t:.1}Q{m:.1} {mid:.1} {l:.1} {mid:.1}"))),
                    "├" => Some(line(format!("M{m:.1} {t:.1}V{b:.1}M{m:.1} {mid:.1}H{r:.1}"))),
                    "└" => Some(line(format!("M{m:.1} {t:.1}V{mid:.1}H{r:.1}"))),
                    _ => None,
                };
                let bold = c.modifier.contains(ratatui::style::Modifier::BOLD);
                match shape {
                    Some(s) => {
                        flush(&mut run, &mut o);
                        o += &s;
                    }
                    None => {
                        let same = matches!(&run, Some((rf, rb, _, _)) if *rf == f && *rb == bold);
                        if !same {
                            flush(&mut run, &mut o);
                            run = Some((f.clone(), bold, vec![], String::new()));
                        }
                        let rr = run.as_mut().unwrap();
                        for ch in sym.chars() {
                            rr.2.push(l);
                            rr.3.push(ch);
                        }
                    }
                }
            }
            flush(&mut run, &mut o);
        }
        o += "</g>\n</svg>\n";
        o
    }

    fn shot(light: bool, view: View, sel: isize, w: u16, h: u16, file: &str) {
        // the demo's made-up home, so paths show as ~/code/…
        unsafe { std::env::set_var("HOME", "/Users/you") };
        ui::set_light(light);
        let dir = PathBuf::from("/nonexistent");
        let mut app = App::new_demo(Scanner::new(dir, 24 * 3_600_000));
        // creating the app applies the saved theme; the screenshot's theme wins
        app.settings.light = light;
        ui::set_light(light);
        app.settings.notify = true;
        app.cycle_history();
        app.rebuild_rows();
        if view != View::Sessions {
            app.set_view(view);
        }
        app.move_sel(sel);
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| ui::draw(f, &mut app)).unwrap();
        let p = ui::pal();
        let (bg, fg) = (hex(p.bg.unwrap_or(Color::Rgb(26, 27, 38)), "#1a1b26"), hex(p.fg, "#c0caf5"));
        let chrome = if light { "#e9ebf2" } else { "#15161f" };
        std::fs::create_dir_all("docs").unwrap();
        std::fs::write(format!("docs/{file}"), svg(t.backend().buffer(), &bg, &fg, "whosup", chrome)).unwrap();
    }

    /// A short video of the Ports tab (for posting): frames to target/ports-video/*.svg, each with
    /// an on-screen badge naming the key just pressed. `scripts/ports-video.sh` turns them into an MP4.
    #[test]
    #[ignore]
    fn ports_video() {
        unsafe { std::env::set_var("HOME", "/Users/you") };
        let out = PathBuf::from("target/ports-video");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        ui::set_light(false);
        let mut app = App::new_demo(Scanner::new(PathBuf::from("/nonexistent"), 24 * 3_600_000));
        app.settings.light = false;
        ui::set_light(false);
        app.settings.notify = true;
        let (w, h) = (140u16, 32u16);
        let mut n = 0usize;
        // `frames` renders 100ms apart (so spinners turn), with an optional key badge
        let mut shoot = |app: &mut App, frames: usize, badge: Option<(&str, &str)>| {
            for _ in 0..frames {
                let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
                t.draw(|f| ui::draw(f, app)).unwrap();
                let p = ui::pal();
                let bg = hex(p.bg.unwrap_or(Color::Rgb(26, 27, 38)), "#1a1b26");
                let fg = hex(p.fg, "#c0caf5");
                let mut doc = svg(t.backend().buffer(), &bg, &fg, "whosup", "#15161f");
                if let Some((key, label)) = badge {
                    let tw = w as f32 * CW + PAD * 2.0;
                    let th = h as f32 * CH + PAD * 2.0 + BAR;
                    let kw = 16.0 + key.chars().count() as f32 * 13.0;
                    let bw = kw + 30.0 + label.chars().count() as f32 * 10.6;
                    let (bx, by) = (tw - bw - 34.0, th - 96.0);
                    let pill = format!(
                        "<g font-family='-apple-system,Helvetica,sans-serif'>\
                         <rect x='{bx}' y='{by}' width='{bw}' height='46' rx='12' fill='#0b0c12' fill-opacity='0.92' stroke='#7aa2f7' stroke-opacity='0.55'/>\
                         <rect x='{kx}' y='{ky}' width='{kw}' height='30' rx='7' fill='#7aa2f7'/>\
                         <text x='{kt}' y='{ty}' text-anchor='middle' font-size='19' font-weight='700' fill='#0b0c12'>{key}</text>\
                         <text x='{lx}' y='{ty}' font-size='19' fill='#e6e9f5'>{label}</text></g></svg>",
                        kx = bx + 8.0,
                        ky = by + 8.0,
                        kt = bx + 8.0 + kw / 2.0,
                        ty = by + 30.0,
                        lx = bx + 8.0 + kw + 14.0,
                        key = esc(key),
                        label = esc(label),
                    );
                    doc = doc.trim_end().trim_end_matches("</svg>").to_string() + &pill;
                }
                std::fs::write(out.join(format!("{n:04}.svg")), doc).unwrap();
                n += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        };
        let flash = |app: &mut App, text: &str| app.flash = Some(Flash { text: text.into(), error: false, at: Instant::now() });

        // 1. agents at work in Sessions
        app.cycle_history();
        app.rebuild_rows();
        shoot(&mut app, 18, None);
        // 2. the Ports tab: what's listening, and who started it
        app.set_view(View::Ports);
        shoot(&mut app, 30, Some(("3", "Ports")));
        // 3. a dev server a pi session started
        app.move_sel(2);
        shoot(&mut app, 10, Some(("↓", "move")));
        shoot(&mut app, 22, None);
        flash(&mut app, "Opened http://localhost:5173");
        shoot(&mut app, 18, Some(("o", "open in browser")));
        app.flash = None;
        // 4. the session behind it
        app.show_session();
        shoot(&mut app, 22, Some(("s", "show its session")));
        app.set_view(View::Ports);
        shoot(&mut app, 8, Some(("3", "back to Ports")));
        // 5. a dev server left running after its terminal closed
        app.move_sel(-1);
        shoot(&mut app, 10, Some(("↑", "move")));
        shoot(&mut app, 26, None);
        // 6. close it
        app.ask_close();
        shoot(&mut app, 20, Some(("x", "close port")));
        app.closing = None;
        flash(&mut app, "Closing port 4321 (node)…");
        shoot(&mut app, 8, Some(("k", "end it")));
        app.snap.ports.retain(|p| p.port != 4321);
        app.rebuild_rows();
        flash(&mut app, "Closed port 4321 (ended pid 50977)");
        shoot(&mut app, 30, None);
    }

    /// The README's demo GIF, frame by frame: `cargo test --release demo_gif -- --ignored`
    /// writes target/gif/NNNN.svg plus target/gif/delays.txt (hundredths of a second each).
    #[test]
    #[ignore]
    fn demo_gif() {
        unsafe { std::env::set_var("HOME", "/Users/you") };
        let out = PathBuf::from("target/gif");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        ui::set_light(false);
        let mut app = App::new_demo(Scanner::new(PathBuf::from("/nonexistent"), 24 * 3_600_000));
        app.settings.light = false;
        ui::set_light(false);
        app.settings.notify = true;
        let (w, h) = (140u16, 30u16);
        let mut n = 0usize;
        let mut delays = String::new();
        // `frames` renders of the current state, 100ms apart so the spinners turn
        let mut shoot = |app: &mut App, frames: usize| {
            for _ in 0..frames {
                let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
                t.draw(|f| ui::draw(f, app)).unwrap();
                let p = ui::pal();
                let bg = hex(p.bg.unwrap_or(Color::Rgb(26, 27, 38)), "#1a1b26");
                let fg = hex(p.fg, "#c0caf5");
                let chrome = if ui::is_light() { "#e9ebf2" } else { "#15161f" };
                std::fs::write(out.join(format!("{n:04}.svg")), svg(t.backend().buffer(), &bg, &fg, "whosup", chrome)).unwrap();
                delays.push_str("10\n");
                n += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        };
        let select = |app: &mut App, title: &str| {
            let key = app.snap.sessions.iter().find(|s| s.title() == title).map(|s| s.key.clone());
            app.selected_key = key;
            app.rebuild_rows();
        };
        let flash = |app: &mut App, text: &str| app.flash = Some(Flash { text: text.into(), error: false, at: Instant::now() });

        // 1. the list, walking down a session and its sub-agents
        shoot(&mut app, 14);
        for _ in 0..4 {
            app.move_sel(1);
            shoot(&mut app, 6);
        }
        // 2. the Claude session stops to ask for approval: it jumps up as "needs you"
        select(&mut app, "Fix flaky checkout test");
        shoot(&mut app, 6);
        if let Some(s) = app.snap.sessions.iter_mut().find(|s| s.title() == "Add rate limiting to the public API") {
            s.awaiting_approval = true;
            s.t.last_tool = Some("Edit".into());
        }
        app.snap.sessions.sort_by_key(|s| (!s.live(), !s.needs_you(), std::cmp::Reverse(s.t.started.unwrap_or(0))));
        select(&mut app, "Add rate limiting to the public API");
        flash(&mut app, "Notification: Approve Edit? · claude · s002");
        shoot(&mut app, 22);
        // 3. search
        app.flash = None;
        app.searching = true;
        for c in "redis".chars() {
            app.query.push(c);
            app.rebuild_rows();
            shoot(&mut app, 3);
        }
        shoot(&mut app, 12);
        app.searching = false;
        app.query.clear();
        app.rebuild_rows();
        select(&mut app, "Add rate limiting to the public API");
        // 4. Enter jumps to its tab
        flash(&mut app, "Switched to s002 in Ghostty");
        shoot(&mut app, 16);
        // 5. Terminals, then Ports: close a dev server left running, then Usage
        app.flash = None;
        app.set_view(View::Terminals);
        app.move_sel(1);
        shoot(&mut app, 16);
        app.set_view(View::Ports);
        app.move_sel(2);
        shoot(&mut app, 12);
        flash(&mut app, "Opened http://localhost:5173");
        shoot(&mut app, 12);
        app.flash = None;
        app.move_sel(-1);
        shoot(&mut app, 12);
        app.ask_close();
        shoot(&mut app, 12);
        app.closing = None;
        app.snap.ports.retain(|p| p.port != 4321);
        app.rebuild_rows();
        flash(&mut app, "Closed port 4321 (ended pid 50977)");
        shoot(&mut app, 14);
        app.set_view(View::Usage);
        app.apply_snapshot(demo::snapshot());
        app.flash = None;
        shoot(&mut app, 26);
        // 6. the light theme
        app.set_view(View::Sessions);
        ui::set_light(true);
        flash(&mut app, "Light theme");
        select(&mut app, "Migrate auth to OAuth 2.1");
        shoot(&mut app, 22);
        ui::set_light(false);
        std::fs::write(out.join("delays.txt"), delays).unwrap();
    }

    #[test]
    #[ignore]
    fn screenshots() {
        shot(false, View::Sessions, 1, 150, 27, "whosup-dark.svg");
        shot(false, View::Terminals, 1, 150, 22, "whosup-terminals.svg");
        shot(false, View::Ports, 1, 150, 24, "whosup-ports.svg");
        // the README's title: the header wordmark, for GitHub's dark and light themes
        std::fs::create_dir_all("docs/logo").unwrap();
        for (light, file) in [(false, "docs/logo/whosup-dark.svg"), (true, "docs/logo/whosup-light.svg")] {
            ui::set_light(light);
            std::fs::write(file, ui::wordmark_svg()).unwrap();
        }
        ui::set_light(false);
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    fn demo_app() -> App {
        App::new_demo(Scanner::new(PathBuf::from("/nonexistent"), 0))
    }

    fn titles(app: &App) -> Vec<String> {
        app.rows
            .iter()
            .filter_map(|(_, r)| match r {
                RowRef::Session(i) => Some(app.snap.sessions[*i].title()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn demo_does_not_dispatch_session_actions() {
        let mut app = demo_app();
        for key in ['i', 'k'] {
            app.ask_stop();
            assert!(app.stopping.is_some());
            app.stop(key);
            assert!(app.stopping.is_none());
            assert_eq!(app.flash.take().unwrap().text, "Demo: nothing was stopped");
        }
        app.ask_start();
        assert!(app.starting.is_none());
        app.activate();
        assert_eq!(app.flash.unwrap().text, "Unavailable in demo mode");
    }

    #[test]
    fn filters_by_any_field() {
        let mut app = demo_app();
        // a sub-agent's task
        app.query = "redis".into();
        app.rebuild_rows();
        assert_eq!(titles(&app), vec!["Add rate limiting to the public API"]);
        // agent name
        app.query = "codex".into();
        app.rebuild_rows();
        assert_eq!(titles(&app), vec!["Fix flaky checkout test"]);
        // every word must match; closed sessions are searched too
        app.query = "pi dashboard".into();
        app.rebuild_rows();
        assert_eq!(titles(&app), vec!["Profile the slow dashboard query"]);
        app.query = "nothing like this".into();
        app.rebuild_rows();
        assert!(titles(&app).is_empty());
        app.query.clear();
        app.rebuild_rows();
        assert_eq!(titles(&app).len(), 3, "live ones only when not searching");
    }

    #[test]
    fn filters_terminals() {
        let mut app = demo_app();
        app.set_view(View::Terminals);
        app.query = "cargo".into();
        app.rebuild_rows();
        assert_eq!(app.rows.len(), 1);
        app.query = "vs code".into();
        app.rebuild_rows();
        assert_eq!(app.rows.len(), 1, "the name the list shows");
        app.query = "visual".into();
        app.rebuild_rows();
        assert_eq!(app.rows.len(), 1);
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    #[test]
    fn usage_window_is_temporary_and_follows_the_selected_range() {
        let day = 24 * 3_600_000;
        let mut app = App::new_demo(Scanner::new(PathBuf::from("/nonexistent"), day));
        app.set_view(View::Usage);
        for days in [30, 90, 7] {
            app.usage_days = days;
            assert_eq!(app.requested_window(), days * day);
            app.apply_snapshot(demo::snapshot());
            assert_eq!(app.usage.as_ref().unwrap().range_days, days);
        }
        app.set_view(View::Sessions);
        assert_eq!(app.requested_window(), day);
    }

    #[test]
    fn a_cycles_through_history() {
        let mut app = App::new_demo(Scanner::new(PathBuf::from("/nonexistent"), 24 * 3_600_000));
        assert_eq!(app.history, History::Live);
        app.cycle_history();
        assert_eq!((app.history, app.requested_window()), (History::Recent, 24 * 3_600_000));
        assert_eq!(app.history.label(app.scanner_window()), "24h");
        app.cycle_history();
        assert_eq!((app.history, app.requested_window()), (History::Week, 7 * 24 * 3_600_000));
        app.cycle_history();
        assert_eq!(app.history, History::All);
        assert!(app.requested_window() > 100 * 365 * 24 * 3_600_000);
        app.cycle_history();
        assert_eq!(app.history, History::Live);
        assert!(!app.show_recent);
        assert_eq!(History::Recent.label(72 * 3_600_000), "3 days");
    }

    #[test]
    fn the_window_decides_which_closed_sessions_load() {
        // a copy dated 2020, so no running agent counts as having touched it
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let fixtures = std::env::temp_dir().join(format!("whosup-history-{}", std::process::id()));
        std::process::Command::new("cp").args(["-R"]).arg(&src).arg(&fixtures).status().unwrap();
        std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("find {} -type f -exec touch -t 202001010000 {{}} +", fixtures.display()))
            .status()
            .unwrap();
        let scan = |window: i64| {
            let mut s = Scanner::new(fixtures.join("pi"), window);
            s.claude_dir = fixtures.join("claude");
            s.codex_dir = fixtures.join("codex");
            s.opencode_db = fixtures.join("none.db");
            s.gemini_dir = fixtures.join("none");
            s.scan().sessions.len()
        };
        // the fixture files are older than a second, so a 1 ms window loads none of them
        assert_eq!(scan(1), 0);
        assert_eq!(scan(i64::MAX / 4), 5);
        std::fs::remove_dir_all(&fixtures).ok();
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;

    #[test]
    fn groups_by_project_and_skips_headers() {
        let mut app = App::new_demo(Scanner::new(PathBuf::from("/nonexistent"), 24 * 3_600_000));
        app.cycle_history(); // include closed sessions
        app.group = true;
        app.rebuild_rows();
        let paths: Vec<&str> = app.groups.iter().map(|g| g.path.as_str()).collect();
        assert_eq!(paths.len(), 3, "{paths:?}");
        let api = app.groups.iter().find(|g| g.path.ends_with("code/api")).unwrap();
        assert_eq!((api.live, api.total), (1, 2), "rate limiting (live) + release notes (closed)");
        // the selection never rests on a header
        assert!(!app.rows[app.state.selected().unwrap()].1.is_header());
        for _ in 0..30 {
            app.move_sel(1);
            assert!(!app.rows[app.state.selected().unwrap()].1.is_header());
        }
        for _ in 0..30 {
            app.move_sel(-1);
            assert!(!app.rows[app.state.selected().unwrap()].1.is_header());
        }
        // every session sits under its own project's header
        let mut current = None;
        for (_, r) in &app.rows {
            match r {
                RowRef::Group(g) => current = Some(app.groups[*g].path.clone()),
                RowRef::Session(i) => assert_eq!(current.as_deref(), Some(app.snap.sessions[*i].t.cwd.as_str())),
                _ => {}
            }
        }
    }

    #[test]
    fn a_subfolder_belongs_to_its_repository() {
        let root = std::env::temp_dir().join(format!("whosup-proj-{}", std::process::id()));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("crates/core")).unwrap();
        let mut app = App::new_demo(Scanner::new(PathBuf::from("/nonexistent"), 0));
        assert_eq!(app.project_of(&root.join("crates/core").display().to_string()), root.display().to_string());
        assert_eq!(app.project_of("/no/such/folder"), "/no/such/folder");
        std::fs::remove_dir_all(&root).ok();
    }
}

#[cfg(test)]
mod notify_tests {
    use super::*;

    #[test]
    fn notifies_when_working_turns_into_needing_you() {
        let mut snap = demo::snapshot();
        // at the last refresh every live session was working
        let before: std::collections::HashMap<String, Phase> =
            snap.sessions.iter().filter(|s| s.live()).map(|s| (s.key.clone(), Phase::Busy)).collect();
        let claude = snap.sessions.iter().position(|s| s.title() == "Add rate limiting to the public API").unwrap();
        snap.sessions[claude].awaiting_approval = true;
        let settings = settings::Settings::default();
        let got = notifications(&before, &snap.sessions, &settings);
        let filtered = notifications(&before, &snap.sessions, &settings::Settings::parse("hide=claude"));
        assert!(filtered.iter().all(|(_, subtitle, _)| !subtitle.starts_with("claude")));
        assert!(filtered.iter().any(|(_, _, title)| title == "Fix flaky checkout test"));
        let titles: Vec<(&str, &str)> = got.iter().map(|(t, _, b)| (t.as_str(), b.as_str())).collect();
        assert!(titles.contains(&("Waiting for you", "Fix flaky checkout test")), "{titles:?}");
        assert!(titles.contains(&("Approve Edit?", "Add rate limiting to the public API")), "{titles:?}");
        // the pi session is still working: nothing
        assert!(!titles.iter().any(|(_, b)| *b == "Migrate auth to OAuth 2.1"));
        assert_eq!(got.iter().find(|(t, _, _)| t == "Approve Edit?").unwrap().1, "claude · s002");
        // a session that was already idle doesn't notify again
        let idle_before: std::collections::HashMap<String, Phase> =
            snap.sessions.iter().filter(|s| s.live()).map(|s| (s.key.clone(), Phase::NeedsYou)).collect();
        assert!(notifications(&idle_before, &snap.sessions, &settings).is_empty());
    }
}
