//! Services screen: a list of services with the selected one's settings
//! beside it, and a form to add or edit one.

use std::path::PathBuf;

use anyhow::Result;
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent},
    layout::{Constraint, Layout, Rect},
    text::Line,
    widgets::{List, ListItem, ListState, Paragraph},
};
use stagehand::service::{self, Service, ServiceUpdate};
use stagehand::{Saved, Store};

use super::{
    Action, draw_footer, edit_buffer, field_line, keep_selection_valid, pane_block, selected_style,
    theme,
};

/// The editable fields, in display order.
const FIELDS: [&str; 6] = [
    "repo",
    "deps start",
    "start",
    "stop",
    "deps stop",
    "publish port",
];
const REPO: usize = 0;
/// Width of the label column: the longest label.
const LABEL_WIDTH: usize = 12;

fn field_values(service: &Service) -> [String; 6] {
    [
        service.repo.display().to_string(),
        service.deps_start.clone().unwrap_or_default(),
        service.start.clone(),
        service.stop.clone().unwrap_or_default(),
        service.deps_stop.clone().unwrap_or_default(),
        service
            .publish_port
            .map(|port| port.to_string())
            .unwrap_or_default(),
    ]
}

/// The add/edit form: one line of text per field.
struct Form {
    name: String,
    creating: bool,
    values: [String; 6],
    /// The repo as it was when the form opened, so an untouched repo isn't
    /// re-validated on save.
    original_repo: String,
    /// Index into `FIELDS` of the field being typed into.
    focus: usize,
    /// Why the last save was rejected.
    error: Option<String>,
}

impl Form {
    fn new(name: String, existing: Option<&Service>) -> Self {
        let values = existing.map(field_values).unwrap_or_default();
        Self {
            name,
            creating: existing.is_none(),
            original_repo: values[REPO].clone(),
            values,
            focus: 0,
            error: None,
        }
    }

    fn update(&self) -> Result<ServiceUpdate> {
        let [repo, deps_start, start, stop, deps_stop, publish_port] = self.values.clone();
        Ok(ServiceUpdate {
            repo: (repo != self.original_repo).then(|| PathBuf::from(repo.trim())),
            deps_start: Some(deps_start),
            start: Some(start),
            stop: Some(stop),
            deps_stop: Some(deps_stop),
            publish_port: Some(service::parse_publish_port(&publish_port)?),
        })
    }
}

/// What the screen is currently doing.
#[derive(Default)]
enum Mode {
    #[default]
    Browse,
    /// Typing the name of a new service.
    NewName(String),
    Form(Box<Form>),
    /// Waiting for y/n before deleting this service.
    ConfirmDelete(String),
}

#[derive(Default)]
pub(super) struct ServicesScreen {
    services: Vec<Service>,
    state: ListState,
    mode: Mode,
    /// Outcome of the last action, shown under the list.
    message: Option<String>,
}

impl ServicesScreen {
    /// Reset transient state when the screen is entered.
    pub(super) fn open(&mut self) {
        self.mode = Mode::Browse;
        self.message = None;
    }

    pub(super) fn refresh(&mut self, store: &Store) -> Result<()> {
        self.services = store.service_list()?;
        keep_selection_valid(&mut self.state, self.services.len());
        Ok(())
    }

    fn selected(&self) -> Option<&Service> {
        self.state
            .selected()
            .and_then(|index| self.services.get(index))
    }

    /// Whether the pane is idle, rather than in the middle of an edit.
    pub(super) fn browsing(&self) -> bool {
        matches!(self.mode, Mode::Browse)
    }

    pub(super) fn handle_key(&mut self, store: &Store, key: KeyEvent) -> Action {
        match std::mem::take(&mut self.mode) {
            Mode::Browse => return self.handle_browse_key(key),
            Mode::NewName(mut buffer) => match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => match service::validate_name(&buffer) {
                    Ok(()) => {
                        // Naming an existing service edits it instead.
                        let existing = self.services.iter().find(|s| s.name == buffer);
                        let form = Form::new(buffer.clone(), existing);
                        self.message = None;
                        self.mode = Mode::Form(Box::new(form));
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
                KeyCode::Enter => match form
                    .update()
                    .and_then(|update| store.service_set(&form.name, &update))
                {
                    Ok(Saved::Created) => self.message = Some(format!("created {}", form.name)),
                    Ok(Saved::Updated) => self.message = Some(format!("updated {}", form.name)),
                    Err(err) => {
                        form.error = Some(format!("{err:#}"));
                        self.mode = Mode::Form(form);
                    }
                },
                code => {
                    match code {
                        KeyCode::Down | KeyCode::Tab => {
                            form.focus = (form.focus + 1) % FIELDS.len()
                        }
                        KeyCode::Up | KeyCode::BackTab => {
                            form.focus = (form.focus + FIELDS.len() - 1) % FIELDS.len()
                        }
                        code => edit_buffer(&mut form.values[form.focus], code),
                    }
                    self.mode = Mode::Form(form);
                }
            },
            Mode::ConfirmDelete(name) => {
                if key.code == KeyCode::Char('y') {
                    self.message = Some(match store.service_delete(&name) {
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
                if let Some(service) = self.selected() {
                    let form = Form::new(service.name.clone(), Some(service));
                    self.message = None;
                    self.mode = Mode::Form(Box::new(form));
                }
            }
            KeyCode::Char('d') => {
                if let Some(service) = self.selected() {
                    let name = service.name.clone();
                    self.message = None;
                    self.mode = Mode::ConfirmDelete(name);
                }
            }
            _ => {}
        }
        Action::Stay
    }

    /// Draw the pane in `area`. Only the focused pane shows its keys.
    pub(super) fn draw(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let [main_area, footer_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(3)]).areas(area);
        let [list_area, detail_area] =
            Layout::horizontal([Constraint::Percentage(30), Constraint::Percentage(70)])
                .areas(main_area);

        let items = self
            .services
            .iter()
            .map(|service| ListItem::new(service.name.as_str()));
        let list = List::new(items)
            .block(pane_block("services", focused))
            .highlight_style(selected_style());
        frame.render_stateful_widget(list, list_area, &mut self.state);

        match &self.mode {
            Mode::Form(form) => draw_form(frame, detail_area, form),
            _ => draw_detail(frame, detail_area, self.selected()),
        }

        let (title, text, typing) = match &self.mode {
            Mode::Browse => (
                " status ".to_string(),
                self.message.clone().unwrap_or_default(),
                false,
            ),
            Mode::NewName(buffer) => {
                let title = match &self.message {
                    Some(problem) => format!(" name of the new service ({problem}) "),
                    None => " name of the new service · enter next · esc cancel ".to_string(),
                };
                (title, buffer.clone(), true)
            }
            Mode::Form(form) => match &form.error {
                Some(error) => (" not saved ".to_string(), error.clone(), false),
                None => (
                    " status ".to_string(),
                    "repo and start are required; leave the others empty if unused".to_string(),
                    false,
                ),
            },
            Mode::ConfirmDelete(name) => (
                " confirm ".to_string(),
                format!("delete service {name}? y/n"),
                false,
            ),
        };
        let keys = if focused && self.browsing() {
            " a add · e edit · d delete · tab config · esc back "
        } else {
            ""
        };
        draw_footer(frame, footer_area, &title, &text, typing, keys);
    }
}

/// Read-only view of the selected service.
fn draw_detail(frame: &mut Frame, area: Rect, service: Option<&Service>) {
    let Some(service) = service else {
        let hint = Paragraph::new("no services yet: press a to add one").block(theme::block());
        frame.render_widget(hint, area);
        return;
    };
    let values = field_values(service);
    let lines: Vec<Line> = FIELDS
        .iter()
        .zip(&values)
        .map(|(label, value)| {
            field_line(
                label,
                if value.is_empty() { "-" } else { value },
                false,
                LABEL_WIDTH,
            )
        })
        .collect();
    let block = theme::block().title(format!(" {} ", service.name));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_form(frame: &mut Frame, area: Rect, form: &Form) {
    let lines: Vec<Line> = FIELDS
        .iter()
        .zip(&form.values)
        .enumerate()
        .map(|(index, (label, value))| field_line(label, value, index == form.focus, LABEL_WIDTH))
        .collect();
    let title = if form.creating {
        format!(" new service {} ", form.name)
    } else {
        format!(" edit {} ", form.name)
    };
    let block = theme::block()
        .title(title)
        .title_bottom(theme::keys(" ↑/↓ field · enter save · esc cancel "));

    let typed = Line::from(form.values[form.focus].as_str()).width();
    frame.set_cursor_position((
        area.x + 1 + (LABEL_WIDTH + 1 + typed) as u16,
        area.y + 1 + form.focus as u16,
    ));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}
