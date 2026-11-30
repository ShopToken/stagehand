//! Deployments screen: a list of deployments with the selected one's address,
//! status and branches beside it, and a form to add or edit one.

use std::net::Ipv4Addr;

use anyhow::{Context, Result};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent},
    layout::{Constraint, Layout, Rect},
    text::Line,
    widgets::{Block, List, ListItem, ListState, Paragraph},
};
use stagehand::deployment::{self, DEFAULT_BRANCH, DEFAULT_NAME, Deployment, DeploymentUpdate};
use stagehand::runner::{self, Output};
use stagehand::service::Service;
use stagehand::{Saved, Store};

use super::{Action, draw_footer, edit_buffer, field_line, keep_selection_valid, selected_style};

const IP_LABEL: &str = "ip";
const STATUS_LABEL: &str = "status";

/// Width of the label column for these labels plus one per service.
fn label_width(services: &[Service]) -> usize {
    services
        .iter()
        .map(|service| service.name.chars().count())
        .chain([IP_LABEL.len(), STATUS_LABEL.len()])
        .max()
        .unwrap_or(0)
}

/// The add/edit form: the address, then one branch field per service.
struct Form {
    name: String,
    creating: bool,
    ip: String,
    /// `(service, branch)`; an empty branch means the default.
    branches: Vec<(String, String)>,
    /// 0 is the address, then one per entry in `branches`.
    focus: usize,
    /// Why the last save was rejected.
    error: Option<String>,
}

impl Form {
    fn new(name: String, existing: Option<&Deployment>, services: &[Service]) -> Self {
        let branch = |service: &Service| {
            existing
                .and_then(|deployment| deployment.branches.get(&service.name))
                .cloned()
                .unwrap_or_default()
        };
        Self {
            name,
            creating: existing.is_none(),
            ip: existing.map(|d| d.ip.to_string()).unwrap_or_default(),
            branches: services
                .iter()
                .map(|service| (service.name.clone(), branch(service)))
                .collect(),
            focus: 0,
            error: None,
        }
    }

    fn field_count(&self) -> usize {
        1 + self.branches.len()
    }

    fn focused_value(&mut self) -> &mut String {
        match self.focus {
            0 => &mut self.ip,
            index => &mut self.branches[index - 1].1,
        }
    }

    fn update(&self) -> Result<DeploymentUpdate> {
        let ip = match self.ip.trim() {
            "" => None,
            text => Some(
                text.parse::<Ipv4Addr>()
                    .with_context(|| format!("`{text}` is not an IPv4 address"))?,
            ),
        };
        Ok(DeploymentUpdate {
            ip,
            branches: self.branches.clone(),
        })
    }
}

/// What the screen is currently doing.
#[derive(Default)]
enum Mode {
    #[default]
    Browse,
    /// Typing the name of a new deployment.
    NewName(String),
    Form(Form),
    /// Waiting for y/n before deleting this deployment.
    ConfirmDelete(String),
}

#[derive(Default)]
pub(super) struct DeploymentsScreen {
    deployments: Vec<Deployment>,
    /// Every service, so each one's branch can be shown and edited.
    services: Vec<Service>,
    state: ListState,
    mode: Mode,
    /// Outcome of the last action, shown under the list.
    message: Option<String>,
}

impl DeploymentsScreen {
    /// Reset transient state when the screen is entered.
    pub(super) fn open(&mut self) {
        self.mode = Mode::Browse;
        self.message = None;
    }

    pub(super) fn refresh(&mut self, store: &Store) -> Result<()> {
        self.deployments = store.deployment_list()?;
        self.services = store.service_list()?;
        keep_selection_valid(&mut self.state, self.deployments.len());
        Ok(())
    }

    fn selected(&self) -> Option<&Deployment> {
        self.state
            .selected()
            .and_then(|index| self.deployments.get(index))
    }

    pub(super) fn handle_key(&mut self, store: &Store, key: KeyEvent) -> Action {
        match std::mem::take(&mut self.mode) {
            Mode::Browse => return self.handle_browse_key(key),
            Mode::NewName(mut buffer) => match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => match deployment::validate_name(&buffer) {
                    Ok(()) => {
                        // Naming an existing deployment edits it instead.
                        let existing = self.deployments.iter().find(|d| d.name == buffer);
                        let form = Form::new(buffer.clone(), existing, &self.services);
                        self.message = None;
                        self.mode = Mode::Form(form);
                    }
                    Err(err) => {
                        self.message = Some(err.to_string());
                        self.mode = Mode::NewName(buffer);
                    }
                },
                code => {
                    edit_buffer(&mut buffer, code);
                    self.mode = Mode::NewName(buffer);
                }
            },
            Mode::Form(mut form) => match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => {
                    let update = form.update();
                    // Shown with the outcome when the chosen address is a poor one.
                    let warning = update
                        .as_ref()
                        .ok()
                        .and_then(|update| update.ip)
                        .and_then(deployment::address_warning)
                        .map(|warning| format!(" (warning: {warning})"))
                        .unwrap_or_default();
                    // Running services whose branch changed are restarted;
                    // their commands' output goes to their logs, not over
                    // the screen.
                    let saved = update.and_then(|update| {
                        runner::deployment_set(store, &form.name, &update, Output::Log)
                    });
                    match saved {
                        Ok((saved, restarted)) => {
                            let verb = match saved {
                                Saved::Created => "created",
                                Saved::Updated => "updated",
                            };
                            let restarted = if restarted.is_empty() {
                                String::new()
                            } else {
                                let names: Vec<&str> = restarted
                                    .iter()
                                    .map(|restart| restart.service.as_str())
                                    .collect();
                                format!(", restarted {}", names.join(", "))
                            };
                            self.message = Some(format!("{verb} {}{restarted}{warning}", form.name))
                        }
                        Err(err) => {
                            form.error = Some(format!("{err:#}"));
                            self.mode = Mode::Form(form);
                        }
                    }
                }
                code => {
                    let count = form.field_count();
                    match code {
                        KeyCode::Down | KeyCode::Tab => form.focus = (form.focus + 1) % count,
                        KeyCode::Up | KeyCode::BackTab => {
                            form.focus = (form.focus + count - 1) % count
                        }
                        code => edit_buffer(form.focused_value(), code),
                    }
                    self.mode = Mode::Form(form);
                }
            },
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

    fn handle_browse_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Action::Back,
            KeyCode::Down | KeyCode::Char('j') => self.state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => self.state.select_previous(),
            KeyCode::Char('a') => {
                self.message = None;
                self.mode = Mode::NewName(String::new());
            }
            KeyCode::Enter | KeyCode::Char('e') => {
                if let Some(deployment) = self.selected() {
                    let form = Form::new(deployment.name.clone(), Some(deployment), &self.services);
                    self.message = None;
                    self.mode = Mode::Form(form);
                }
            }
            KeyCode::Char('d') => {
                if let Some(deployment) = self.selected() {
                    let name = deployment.name.clone();
                    if name == DEFAULT_NAME {
                        self.message = Some(format!("the {name} deployment can't be deleted"));
                    } else {
                        self.message = None;
                        self.mode = Mode::ConfirmDelete(name);
                    }
                }
            }
            _ => {}
        }
        Action::Stay
    }

    pub(super) fn draw(&mut self, frame: &mut Frame) {
        let [main_area, footer_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(3)]).areas(frame.area());
        let [list_area, detail_area] =
            Layout::horizontal([Constraint::Percentage(30), Constraint::Percentage(70)])
                .areas(main_area);

        let items = self.deployments.iter().map(|deployment| {
            ListItem::new(format!(
                "{}  {}  {}",
                deployment.name, deployment.ip, deployment.status
            ))
        });
        let list = List::new(items)
            .block(
                Block::bordered()
                    .title(" stagehand deployments ")
                    .title_bottom(" a add · e edit · d delete · esc back "),
            )
            .highlight_style(selected_style());
        frame.render_stateful_widget(list, list_area, &mut self.state);

        let width = label_width(&self.services);
        match &self.mode {
            Mode::Form(form) => draw_form(frame, detail_area, form, width),
            _ => draw_detail(frame, detail_area, self.selected(), &self.services, width),
        }

        let (title, text, typing) = match &self.mode {
            Mode::Browse => (
                " status ".to_string(),
                self.message.clone().unwrap_or_default(),
                false,
            ),
            Mode::NewName(buffer) => {
                let title = match &self.message {
                    Some(problem) => format!(" name of the new deployment ({problem}) "),
                    None => " name of the new deployment · enter next · esc cancel ".to_string(),
                };
                (title, buffer.clone(), true)
            }
            Mode::Form(form) => match &form.error {
                Some(error) => (" not saved ".to_string(), error.clone(), false),
                None => (
                    " status ".to_string(),
                    format!(
                        "an empty branch means {DEFAULT_BRANCH}; an empty ip picks a free address"
                    ),
                    false,
                ),
            },
            Mode::ConfirmDelete(name) => (
                " confirm ".to_string(),
                format!("delete deployment {name}? y/n"),
                false,
            ),
        };
        draw_footer(frame, footer_area, &title, &text, typing);
    }
}

/// Read-only view of the selected deployment: address, status, and the
/// branch of every service.
fn draw_detail(
    frame: &mut Frame,
    area: Rect,
    deployment: Option<&Deployment>,
    services: &[Service],
    width: usize,
) {
    let Some(deployment) = deployment else {
        let hint =
            Paragraph::new("no deployments yet: press a to add one").block(Block::bordered());
        frame.render_widget(hint, area);
        return;
    };
    let ip = deployment.ip.to_string();
    let branches: Vec<String> = services
        .iter()
        .map(|service| match deployment.branches.get(&service.name) {
            Some(branch) => branch.clone(),
            None => format!("{DEFAULT_BRANCH} (default)"),
        })
        .collect();

    let mut lines = vec![
        field_line(IP_LABEL, &ip, false, width),
        field_line(STATUS_LABEL, deployment.status.as_str(), false, width),
        Line::raw(""),
        Line::raw("branches"),
    ];
    if services.is_empty() {
        lines.push(Line::raw("(no services defined)"));
    }
    for (service, branch) in services.iter().zip(&branches) {
        lines.push(field_line(&service.name, branch, false, width));
    }
    let block = Block::bordered().title(format!(" {} ", deployment.name));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_form(frame: &mut Frame, area: Rect, form: &Form, width: usize) {
    let mut lines = vec![field_line(IP_LABEL, &form.ip, form.focus == 0, width)];
    for (index, (service, branch)) in form.branches.iter().enumerate() {
        lines.push(field_line(service, branch, form.focus == index + 1, width));
    }
    let title = if form.creating {
        format!(" new deployment {} ", form.name)
    } else {
        format!(" edit {} ", form.name)
    };
    let block = Block::bordered()
        .title(title)
        .title_bottom(" ↑/↓ field · enter save · esc cancel ");

    let focused = match form.focus {
        0 => &form.ip,
        index => &form.branches[index - 1].1,
    };
    let typed = Line::from(focused.as_str()).width();
    frame.set_cursor_position((
        area.x + 1 + (width + 1 + typed) as u16,
        area.y + 1 + form.focus as u16,
    ));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}
