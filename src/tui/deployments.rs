//! Deployments screen, the one the TUI opens on: a table of deployments
//! with the selected one's services below it. Deployments are created
//! through popups (a name, then a branch for each service), deleted, and
//! brought up and down; from the lower pane a service's branch is changed,
//! it is started or stopped on its own, and its log is shown.
//!
//! Anything that starts or stops services runs as a `stagehand` command in
//! the background, with a spinner in the status column while it works.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent},
    layout::{Constraint, Layout, Rect},
    text::{Line, Span},
    widgets::{Cell, Clear, List, ListState, Paragraph, Row, Table, TableState, Wrap},
};
use stagehand::deployment::{self, DEFAULT_BRANCH, DEFAULT_NAME, Deployment, DeploymentUpdate};
use stagehand::runner::Health;
use stagehand::service::Service;
use stagehand::{Store, proxy, runner, worktree};

use super::{Action, edit_buffer, selected_style, theme};

const POPUP_WIDTH: u16 = 60;
/// Room for the longest status, such as `degraded 10/12`.
const STATUS_WIDTH: u16 = 14;
/// Most branches a picker shows at once.
const PICKER_ROWS: u16 = 12;

/// A list of one service's branches to choose from, narrowed by typing.
struct Picker {
    branches: Vec<String>,
    filter: String,
    /// Index into the branches that match the filter.
    selected: usize,
    /// Why the branches couldn't be listed.
    error: Option<String>,
}

impl Picker {
    /// The local branches of `service`, with the default branch first and
    /// `current` selected.
    fn new(service: &Service, current: &str) -> Self {
        let (mut branches, error) = match worktree::branches(&service.repo) {
            Ok(branches) => (branches, None),
            Err(err) => (Vec::new(), Some(format!("{err:#}"))),
        };
        branches.retain(|branch| branch != DEFAULT_BRANCH);
        branches.insert(0, DEFAULT_BRANCH.to_string());
        // A recorded branch is offered even if it is gone from the repo.
        if !branches.iter().any(|branch| branch == current) {
            branches.insert(1, current.to_string());
        }
        let selected = branches
            .iter()
            .position(|branch| branch == current)
            .unwrap_or(0);
        Self {
            branches,
            filter: String::new(),
            selected,
            error,
        }
    }

    fn matches(&self) -> Vec<&str> {
        let filter = self.filter.to_lowercase();
        self.branches
            .iter()
            .map(String::as_str)
            .filter(|branch| branch.to_lowercase().contains(&filter))
            .collect()
    }

    /// Returns the branch chosen with enter, if this key chose one.
    fn handle_key(&mut self, code: KeyCode) -> Option<String> {
        let count = self.matches().len();
        match code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down if self.selected + 1 < count => self.selected += 1,
            KeyCode::Enter => return self.matches().get(self.selected).map(|b| b.to_string()),
            KeyCode::Char(_) | KeyCode::Backspace => {
                edit_buffer(&mut self.filter, code);
                self.selected = 0;
            }
            _ => {}
        }
        None
    }
}

/// How much of the end of a log the viewer reads.
const LOG_TAIL: u64 = 256 * 1024;

/// The end of a service's log, followed as it grows.
struct LogView {
    deployment: String,
    service: String,
    path: PathBuf,
    lines: Vec<String>,
    /// Why the log couldn't be read.
    error: Option<String>,
    /// How many screen lines up from the end the view is; 0 follows the log.
    up: usize,
    /// Screen lines in a page and in all, as last drawn.
    page: usize,
    total: usize,
}

impl LogView {
    fn new(store: &Store, deployment: &str, service: &str) -> Self {
        let mut view = Self {
            deployment: deployment.to_string(),
            service: service.to_string(),
            path: runner::log_path(store, deployment, service),
            lines: Vec::new(),
            error: None,
            up: 0,
            page: 1,
            total: 0,
        };
        view.reload();
        view
    }

    fn reload(&mut self) {
        match read_tail(&self.path) {
            Ok(lines) => {
                self.lines = lines;
                self.error = None;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.lines.clear();
                self.error = Some("no log yet: the service has not been started".to_string());
            }
            Err(err) => {
                self.lines.clear();
                self.error = Some(format!("reading {}: {err}", self.path.display()));
            }
        }
    }

    /// Returns false when this key closes the viewer.
    fn handle_key(&mut self, code: KeyCode) -> bool {
        let top = self.total.saturating_sub(self.page);
        match code {
            KeyCode::Esc | KeyCode::Char('q' | 'l' | 'L') => return false,
            KeyCode::Up | KeyCode::Char('k') => self.up += 1,
            KeyCode::Down | KeyCode::Char('j') => self.up = self.up.saturating_sub(1),
            KeyCode::PageUp => self.up += self.page,
            KeyCode::PageDown | KeyCode::Char(' ') => self.up = self.up.saturating_sub(self.page),
            KeyCode::Home | KeyCode::Char('g') => self.up = top,
            KeyCode::End | KeyCode::Char('G') => self.up = 0,
            _ => {}
        }
        self.up = self.up.min(top);
        true
    }
}

/// The last [`LOG_TAIL`] bytes of the file at `path` as lines of plain text.
fn read_tail(path: &Path) -> std::io::Result<Vec<String>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(LOG_TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text.lines().map(plain).collect();
    // Starting mid-file, the first line is the end of one.
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    Ok(lines)
}

/// `line` as a terminal would end up showing it, without the colours:
/// escape sequences dropped, and only what follows the last carriage return.
fn plain(line: &str) -> String {
    let line = line.rsplit('\r').next().unwrap_or(line);
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters, then a final byte.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: up to a bell or the string terminator.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// What the screen is currently doing.
#[derive(Default)]
enum Mode {
    #[default]
    Browse,
    /// Typing the name of a new deployment.
    NewName {
        buffer: String,
        error: Option<String>,
    },
    /// Picking the new deployment's branch for each service in turn: the
    /// one after those already in `chosen`.
    NewBranches {
        name: String,
        /// `(service, branch)`; an empty branch means the default.
        chosen: Vec<(String, String)>,
        picker: Picker,
    },
    /// Picking another branch for one service of an existing deployment.
    EditBranch {
        deployment: String,
        service: String,
        picker: Picker,
    },
    /// Waiting for y/n before deleting this deployment.
    ConfirmDelete(String),
    /// Reading a service's log.
    Logs(LogView),
}

/// Which pane the arrow keys move in.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Focus {
    #[default]
    Deployments,
    Services,
}

/// A `stagehand` command running in the background.
struct Job {
    deployment: String,
    /// The one service it is for; `None` when it is for the deployment.
    service: Option<String>,
    /// Shown with a spinner where the status is, such as `starting`.
    verb: &'static str,
    /// Shown once it succeeds.
    done: String,
    child: Child,
    /// Where its output goes.
    log: PathBuf,
    started: Instant,
}

impl Job {
    /// What the status column shows while this runs.
    fn cell(&self) -> Cell<'static> {
        let frame = (self.started.elapsed().as_millis() / 100) as usize % SPINNER.len();
        Cell::from(format!("{} {}", self.verb, SPINNER[frame])).style(theme::changing())
    }
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// One service of the selected deployment, as the lower pane shows it.
struct ServiceRow {
    name: String,
    branch: String,
    running: bool,
    url: Option<String>,
}

#[derive(Default)]
pub(super) struct DeploymentsScreen {
    deployments: Vec<Deployment>,
    /// How each deployment is really doing, in the same order.
    health: Vec<Health>,
    services: Vec<Service>,
    /// The selected deployment's services.
    rows: Vec<ServiceRow>,
    state: TableState,
    service_state: TableState,
    focus: Focus,
    mode: Mode,
    /// Background commands still running, at most one per deployment.
    jobs: Vec<Job>,
    /// Outcome of the last action, shown in the status line.
    message: Option<String>,
}

fn keep_valid(state: &mut TableState, len: usize) {
    match state.selected() {
        _ if len == 0 => state.select(None),
        None => state.select(Some(0)),
        Some(index) if index >= len => state.select(Some(len - 1)),
        Some(_) => {}
    }
}

/// The last thing a finished command printed, which for a failed one is
/// its error.
fn last_line(log: &Path) -> String {
    read_tail(log)
        .unwrap_or_default()
        .iter()
        .rev()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())
        .unwrap_or("no output")
        .to_string()
}

impl DeploymentsScreen {
    pub(super) fn refresh(&mut self, store: &Store) -> Result<()> {
        self.poll_jobs();
        if let Mode::Logs(view) = &mut self.mode {
            view.reload();
        }
        self.deployments = store.deployment_list()?;
        self.services = store.service_list()?;
        self.health = self
            .deployments
            .iter()
            .map(|deployment| runner::health(store, deployment, &self.services))
            .collect();
        keep_valid(&mut self.state, self.deployments.len());

        // A proxy port that can't be read only costs the URLs.
        let port = proxy::port(store).ok();
        let routes = proxy::routes(store)?;
        self.rows = match self.selected() {
            Some(deployment) => self
                .services
                .iter()
                .map(|service| ServiceRow {
                    name: service.name.clone(),
                    branch: deployment.branch(&service.name).to_string(),
                    running: runner::running(store, &deployment.name, &service.name).is_some(),
                    url: routes
                        .iter()
                        .find(|route| {
                            route.deployment == deployment.name && route.service == service.name
                        })
                        .zip(port)
                        .map(|(route, port)| route.url(port)),
                })
                .collect(),
            None => Vec::new(),
        };
        keep_valid(&mut self.service_state, self.rows.len());
        if self.rows.is_empty() {
            self.focus = Focus::Deployments;
        }
        Ok(())
    }

    /// Whether a background command is running, so its spinner needs
    /// redrawing.
    pub(super) fn working(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Report the background commands that have finished. Returns whether
    /// any just did.
    pub(super) fn poll_jobs(&mut self) -> bool {
        let mut finished = false;
        let mut index = 0;
        while index < self.jobs.len() {
            let job = &mut self.jobs[index];
            let what = match &job.service {
                Some(service) => format!("{} {service} in {}", job.verb, job.deployment),
                None => format!("{} {}", job.verb, job.deployment),
            };
            let message = match job.child.try_wait() {
                Ok(None) => {
                    index += 1;
                    continue;
                }
                Ok(Some(status)) if status.success() => job.done.clone(),
                Ok(Some(_)) => format!(
                    "{what} failed: {} (see {})",
                    last_line(&job.log),
                    job.log.display()
                ),
                Err(err) => format!("{what} failed: {err}"),
            };
            self.message = Some(message);
            self.jobs.remove(index);
            finished = true;
        }
        finished
    }

    /// The background command for `deployment` as a whole (`service` is
    /// `None`) or for one of its services, if one is running.
    fn job(&self, deployment: &str, service: Option<&str>) -> Option<&Job> {
        self.jobs
            .iter()
            .find(|job| job.deployment == deployment && job.service.as_deref() == service)
    }

    /// Run `stagehand <args>` on this database in the background, with its
    /// output collected in the deployment's state directory. One at a time
    /// for each deployment.
    fn start_job(
        &mut self,
        store: &Store,
        deployment: &str,
        service: Option<&str>,
        args: &[&str],
        verb: &'static str,
        done: String,
    ) {
        if let Some(job) = self.jobs.iter().find(|job| job.deployment == deployment) {
            self.message = Some(format!(
                "{deployment} is still {}: try again when it is done",
                job.verb
            ));
            return;
        }
        let spawn = || -> Result<(Child, PathBuf)> {
            let dir = store.dir().join("deployments").join(deployment);
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            // Not a name a service can have, so not a service's log.
            let log = dir.join("_tui.log");
            let output =
                File::create(&log).with_context(|| format!("creating {}", log.display()))?;
            let program = std::env::current_exe().context("finding the stagehand program")?;
            let child = Command::new(program)
                .arg("--db")
                .arg(store.path())
                .args(args)
                .stdin(Stdio::null())
                .stdout(output.try_clone()?)
                .stderr(output)
                .spawn()
                .context("running stagehand")?;
            Ok((child, log))
        };
        match spawn() {
            Ok((child, log)) => {
                self.message = None;
                self.jobs.push(Job {
                    deployment: deployment.to_string(),
                    service: service.map(str::to_string),
                    verb,
                    done,
                    child,
                    log,
                    started: Instant::now(),
                });
            }
            Err(err) => self.message = Some(format!("error: {err:#}")),
        }
    }

    fn selected(&self) -> Option<&Deployment> {
        self.state
            .selected()
            .and_then(|index| self.deployments.get(index))
    }

    fn select_name(&mut self, name: &str) {
        if let Some(index) = self.deployments.iter().position(|d| d.name == name) {
            self.state.select(Some(index));
        }
    }

    pub(super) fn handle_key(&mut self, store: &Store, key: KeyEvent) -> Action {
        match std::mem::take(&mut self.mode) {
            Mode::Browse => return self.handle_browse_key(store, key),
            Mode::NewName { mut buffer, .. } => match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => {
                    let problem = match deployment::validate_name(&buffer) {
                        Err(err) => Some(err.to_string()),
                        Ok(()) if self.deployments.iter().any(|d| d.name == buffer) => {
                            Some(format!("there is already a deployment named `{buffer}`"))
                        }
                        Ok(()) => None,
                    };
                    match problem {
                        Some(error) => {
                            self.mode = Mode::NewName {
                                buffer,
                                error: Some(error),
                            }
                        }
                        None => self.next_new_branch(store, buffer, Vec::new()),
                    }
                }
                code => {
                    edit_buffer(&mut buffer, code);
                    self.mode = Mode::NewName {
                        buffer,
                        error: None,
                    };
                }
            },
            Mode::NewBranches {
                name,
                mut chosen,
                mut picker,
            } => match key.code {
                KeyCode::Esc => self.message = Some(format!("{name} was not created")),
                code => match picker.handle_key(code) {
                    Some(branch) => {
                        // Gone if the service was deleted meanwhile.
                        let Some(service) = self.services.get(chosen.len()) else {
                            self.message = Some(format!("{name} was not created"));
                            return Action::Stay;
                        };
                        let service = service.name.clone();
                        let branch = if branch == DEFAULT_BRANCH {
                            String::new()
                        } else {
                            branch
                        };
                        chosen.push((service, branch));
                        self.next_new_branch(store, name, chosen);
                    }
                    None => {
                        self.mode = Mode::NewBranches {
                            name,
                            chosen,
                            picker,
                        }
                    }
                },
            },
            Mode::EditBranch {
                deployment,
                service,
                mut picker,
            } => match key.code {
                KeyCode::Esc => {}
                code => match picker.handle_key(code) {
                    Some(branch) => self.set_branch(store, &deployment, &service, &branch),
                    None => {
                        self.mode = Mode::EditBranch {
                            deployment,
                            service,
                            picker,
                        }
                    }
                },
            },
            Mode::Logs(mut view) => {
                if view.handle_key(key.code) {
                    self.mode = Mode::Logs(view);
                }
            }
            Mode::ConfirmDelete(name) => {
                if key.code == KeyCode::Char('y') {
                    self.message = Some(match store.deployment_delete(&name) {
                        Ok(_) => format!("deleted {name}"),
                        Err(err) => format!("error: {err:#}"),
                    });
                }
            }
        }
        Action::Stay
    }

    /// Ask for the new deployment's branch of the next service, or create
    /// it once every service has one.
    fn next_new_branch(&mut self, store: &Store, name: String, chosen: Vec<(String, String)>) {
        if let Some(service) = self.services.get(chosen.len()) {
            let picker = Picker::new(service, DEFAULT_BRANCH);
            self.mode = Mode::NewBranches {
                name,
                chosen,
                picker,
            };
            return;
        }
        let update = DeploymentUpdate {
            ip: None,
            branches: chosen,
        };
        let created = store
            .deployment_set(&name, &update)
            .and_then(|_| self.refresh(store));
        self.message = Some(match created {
            Ok(()) => {
                self.select_name(&name);
                match self.selected() {
                    Some(deployment) => format!("created {name} on {}", deployment.ip),
                    None => format!("created {name}"),
                }
            }
            Err(err) => format!("error: {err:#}"),
        });
    }

    /// Record `branch` for `service`. A running service has to be restarted
    /// on it, which is left to a background command.
    fn set_branch(&mut self, store: &Store, deployment: &str, service: &str, branch: &str) {
        let current = self
            .deployments
            .iter()
            .find(|d| d.name == deployment)
            .map(|d| d.branch(service).to_string());
        if current.as_deref() == Some(branch) {
            return;
        }
        // The default branch is the absence of a recorded one.
        let recorded = if branch == DEFAULT_BRANCH { "" } else { branch };
        if runner::running(store, deployment, service).is_some() {
            self.start_job(
                store,
                deployment,
                Some(service),
                &[
                    "deployment",
                    "set",
                    deployment,
                    "--branch",
                    &format!("{service}={recorded}"),
                ],
                "restarting",
                format!("{service} restarted on {branch}"),
            );
            return;
        }
        let update = DeploymentUpdate {
            ip: None,
            branches: vec![(service.to_string(), recorded.to_string())],
        };
        self.message = Some(match store.deployment_set(deployment, &update) {
            Ok(_) => format!("{service} is now on {branch} in {deployment}"),
            Err(err) => format!("error: {err:#}"),
        });
    }

    fn handle_browse_key(&mut self, store: &Store, key: KeyEvent) -> Action {
        if self.focus == Focus::Services {
            match key.code {
                KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab | KeyCode::Left => {
                    self.focus = Focus::Deployments
                }
                KeyCode::Char('q') => return Action::Quit,
                KeyCode::Down | KeyCode::Char('j') => self.service_state.select_next(),
                KeyCode::Up | KeyCode::Char('k') => self.service_state.select_previous(),
                KeyCode::Char('l' | 'L') => {
                    let row = self.service_state.selected().and_then(|i| self.rows.get(i));
                    if let (Some(row), Some(deployment)) = (row, self.selected()) {
                        let view = LogView::new(store, &deployment.name, &row.name);
                        self.mode = Mode::Logs(view);
                    }
                }
                KeyCode::Char(key @ ('u' | 'd')) => {
                    let row = self.service_state.selected().and_then(|i| self.rows.get(i));
                    if let (Some(row), Some(deployment)) = (row, self.selected()) {
                        let (service, name) = (row.name.clone(), deployment.name.clone());
                        let (command, verb, done) = match key {
                            'u' => ("up", "starting", "up"),
                            _ => ("down", "stopping", "down"),
                        };
                        self.start_job(
                            store,
                            &name,
                            Some(&service),
                            &["deployment", command, &name, &service],
                            verb,
                            format!("{service} is {done} in {name}"),
                        );
                    }
                }
                KeyCode::Enter => {
                    let row = self.service_state.selected().and_then(|i| self.rows.get(i));
                    let service =
                        row.and_then(|row| self.services.iter().find(|s| s.name == row.name));
                    if let (Some(row), Some(service), Some(deployment)) =
                        (row, service, self.selected())
                    {
                        let mode = Mode::EditBranch {
                            deployment: deployment.name.clone(),
                            service: service.name.clone(),
                            picker: Picker::new(service, &row.branch),
                        };
                        self.message = None;
                        self.mode = mode;
                    }
                }
                _ => {}
            }
            return Action::Stay;
        }

        let selected = self.selected().map(|deployment| deployment.name.clone());
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('x') => return Action::Settings,
            KeyCode::Down | KeyCode::Char('j') => self.state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => self.state.select_previous(),
            KeyCode::Enter | KeyCode::Tab | KeyCode::Right if !self.rows.is_empty() => {
                self.focus = Focus::Services
            }
            KeyCode::Char('n') => {
                self.message = None;
                self.mode = Mode::NewName {
                    buffer: String::new(),
                    error: None,
                };
            }
            KeyCode::Delete | KeyCode::Backspace => {
                if let Some(name) = selected {
                    if name == DEFAULT_NAME {
                        self.message = Some(format!("the {name} deployment can't be deleted"));
                    } else {
                        self.message = None;
                        self.mode = Mode::ConfirmDelete(name);
                    }
                }
            }
            KeyCode::Char('u') => {
                if let Some(name) = selected {
                    self.start_job(
                        store,
                        &name,
                        None,
                        &["deployment", "up", &name],
                        "starting",
                        format!("{name} is up"),
                    );
                }
            }
            KeyCode::Char('d') => {
                if let Some(name) = selected {
                    self.start_job(
                        store,
                        &name,
                        None,
                        &["deployment", "down", &name],
                        "stopping",
                        format!("{name} is down"),
                    );
                }
            }
            _ => {}
        }
        Action::Stay
    }

    pub(super) fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        // The table is as tall as its rows, up to half the screen.
        let table_height = (self.deployments.len() as u16 + 3).clamp(4, (area.height / 2).max(4));
        let [table_area, detail_area, footer_area] = Layout::vertical([
            Constraint::Length(table_height),
            Constraint::Min(3),
            Constraint::Length(3),
        ])
        .areas(area);

        let header = theme::header();
        let selected = self.state.selected();
        let rows = self
            .deployments
            .iter()
            .enumerate()
            .map(|(index, deployment)| {
                let selected = selected == Some(index);
                let row = Row::new([
                    Cell::from(deployment.name.as_str()),
                    Cell::from(deployment.ip.to_string()),
                    match self.job(&deployment.name, None) {
                        Some(job) => job.cell(),
                        None => health_cell(self.health[index], selected),
                    },
                ]);
                highlighted(row, selected)
            });
        let widths = [
            Constraint::Fill(2),
            Constraint::Length(15),
            Constraint::Length(STATUS_WIDTH),
        ];
        let table = Table::new(rows, widths)
            .header(Row::new(["Deployment", "Address", "Status"]).style(header))
            .block(theme::block().title(" stagehand deployments "));
        frame.render_stateful_widget(table, table_area, &mut self.state);

        self.draw_detail(frame, detail_area);

        let keys = match (&self.mode, self.focus) {
            (Mode::Browse, Focus::Deployments) => {
                " n new · del delete · u up · d down · enter services · x settings · q quit "
            }
            (Mode::Browse, Focus::Services) => {
                " ↑/↓ service · u up · d down · enter change branch · l logs · esc back "
            }
            _ => "",
        };
        let status = self.message.clone().unwrap_or_default();
        frame.render_widget(
            Paragraph::new(status).block(
                theme::block()
                    .title(" status ")
                    .title_bottom(theme::keys(keys)),
            ),
            footer_area,
        );

        match &mut self.mode {
            Mode::Browse => {}
            Mode::Logs(view) => draw_logs(frame, area, view),
            Mode::NewName { buffer, error } => {
                let block = theme::block()
                    .title(" name of the new deployment ")
                    .title_bottom(theme::keys(" enter next · esc cancel "));
                // A rejected name gets its reason underneath, wrapped.
                let mut lines = vec![Line::from(buffer.as_str())];
                let mut height = 3;
                if let Some(error) = error {
                    lines.push(Line::styled(error.as_str(), theme::error()));
                    height += 2;
                }
                let popup = popup(area, POPUP_WIDTH, height);
                let width = Line::from(buffer.as_str()).width() as u16;
                frame.set_cursor_position((popup.x + 1 + width, popup.y + 1));
                frame.render_widget(Clear, popup);
                let text = Paragraph::new(lines).wrap(Wrap { trim: true });
                frame.render_widget(text.block(block), popup);
            }
            Mode::NewBranches {
                name,
                chosen,
                picker,
            } => {
                let service = match self.services.get(chosen.len()) {
                    Some(service) => service.name.as_str(),
                    None => "",
                };
                let title = format!(
                    " new deployment {name} · branch of {service} ({}/{}) ",
                    chosen.len() + 1,
                    self.services.len()
                );
                draw_picker(frame, area, &title, picker);
            }
            Mode::EditBranch {
                deployment,
                service,
                picker,
            } => {
                let title = format!(" {deployment} · branch of {service} ");
                draw_picker(frame, area, &title, picker);
            }
            Mode::ConfirmDelete(name) => {
                let block = theme::block()
                    .title(" confirm ")
                    .title_bottom(theme::keys(" y yes · n no "));
                let popup = popup(area, POPUP_WIDTH, 3);
                frame.render_widget(Clear, popup);
                frame.render_widget(
                    Paragraph::new(format!("delete deployment {name}?")).block(block),
                    popup,
                );
            }
        }
    }

    /// The selected deployment's services: branch, whether each is running,
    /// and where a published one is served.
    fn draw_detail(&mut self, frame: &mut Frame, area: Rect) {
        let Some(deployment) = self.selected() else {
            frame.render_widget(theme::block(), area);
            return;
        };
        let block = theme::block().title(format!(" services of {} ", deployment.name));
        if self.rows.is_empty() {
            let hint = "no services yet: press x to add one in settings";
            frame.render_widget(Paragraph::new(hint).block(block), area);
            return;
        }
        let header = theme::header();
        // Only the pane with the keyboard shows its selection.
        let selected = match self.focus {
            Focus::Services => self.service_state.selected(),
            Focus::Deployments => None,
        };
        let rows = self.rows.iter().enumerate().map(|(index, row)| {
            let selected = selected == Some(index);
            let cells = Row::new([
                Cell::from(row.name.as_str()),
                Cell::from(row.branch.as_str()),
                match self.job(&deployment.name, Some(&row.name)) {
                    Some(job) => job.cell(),
                    None => state_cell(row.running, selected),
                },
                match (&row.url, selected) {
                    (Some(url), false) => Cell::from(url.as_str()).style(theme::url()),
                    (Some(url), true) => Cell::from(url.as_str()),
                    (None, _) => Cell::from("-"),
                },
            ]);
            highlighted(cells, selected)
        });
        let widths = [
            Constraint::Fill(1),
            Constraint::Fill(1),
            Constraint::Length(STATUS_WIDTH),
            Constraint::Fill(3),
        ];
        let table = Table::new(rows, widths)
            .header(Row::new(["Service", "Branch", "Status", "URL"]).style(header))
            .block(block);
        frame.render_stateful_widget(table, area, &mut self.service_state);
    }
}

/// A status cell. On the selected row it takes the row's colours, so the
/// highlight is one colour throughout.
fn state_cell(running: bool, selected: bool) -> Cell<'static> {
    match (running, selected) {
        (true, true) => Cell::from("running"),
        (false, true) => Cell::from("stopped"),
        (true, false) => Cell::from("running").style(theme::running()),
        (false, false) => Cell::from("stopped").style(theme::dim()),
    }
}

/// A deployment's status cell. One whose services don't match it stands
/// out, selected or not.
fn health_cell(health: Health, selected: bool) -> Cell<'static> {
    match health {
        Health::Running => state_cell(true, selected),
        Health::Stopped => state_cell(false, selected),
        Health::Degraded { .. } => Cell::from(health.to_string()).style(theme::error()),
        Health::Partial { .. } => Cell::from(health.to_string()).style(theme::warning()),
    }
}

/// `row` with the selection colours when it is the selected one. They are
/// set on the row, not as the table's highlight, so that a cell's own
/// colour (a status that is changing) still shows on it.
fn highlighted(row: Row<'_>, selected: bool) -> Row<'_> {
    if selected {
        row.style(selected_style())
    } else {
        row
    }
}

/// A box of at most `width` by `height` in the middle of `area`.
fn popup(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

/// The log viewer, over the whole screen: as much of the end of the log as
/// fits, with long lines wrapped.
fn draw_logs(frame: &mut Frame, area: Rect, view: &mut LogView) {
    let following = if view.up == 0 { " · following" } else { "" };
    let block = theme::block()
        .title(format!(
            " {} · {} log{following} ",
            view.deployment, view.service
        ))
        .title_bottom(theme::keys(
            " ↑/↓ pgup/pgdn scroll · g top · G end · esc close ",
        ));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    if let Some(error) = &view.error {
        let dim = theme::dim();
        frame.render_widget(Paragraph::new(error.as_str()).style(dim), inner);
        return;
    }

    let width = (inner.width as usize).max(1);
    let mut wrapped: Vec<String> = Vec::new();
    for line in &view.lines {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            wrapped.push(String::new());
        }
        for chunk in chars.chunks(width) {
            wrapped.push(chunk.iter().collect());
        }
    }
    view.page = (inner.height as usize).max(1);
    view.total = wrapped.len();
    view.up = view.up.min(view.total.saturating_sub(view.page));
    let end = view.total - view.up;
    let start = end.saturating_sub(view.page);
    let lines: Vec<Line> = wrapped[start..end]
        .iter()
        .map(|line| Line::from(line.as_str()))
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The branch picker popup: the filter being typed, then the branches that
/// match it.
fn draw_picker(frame: &mut Frame, area: Rect, title: &str, picker: &Picker) {
    let matches = picker.matches();
    let rows = (matches.len() as u16).clamp(1, PICKER_ROWS);
    let popup = popup(area, POPUP_WIDTH, rows + 3);
    let block = theme::block().title(title).title_bottom(theme::keys(
        " ↑/↓ select · type to filter · enter choose · esc cancel ",
    ));
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    let [filter_area, list_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(inner);

    let label = "filter: ";
    let dim = theme::dim();
    let filter = Line::from(vec![
        Span::styled(label, dim),
        Span::raw(picker.filter.as_str()),
    ]);
    frame.set_cursor_position((filter_area.x + filter.width() as u16, filter_area.y));
    frame.render_widget(Paragraph::new(filter), filter_area);

    if matches.is_empty() {
        let text = match &picker.error {
            Some(error) => error.as_str(),
            None => "no branch matches",
        };
        frame.render_widget(Paragraph::new(text).style(dim), list_area);
        return;
    }
    let mut state = ListState::default().with_selected(Some(picker.selected));
    let list = List::new(matches).highlight_style(selected_style());
    frame.render_stateful_widget(list, list_area, &mut state);
}
