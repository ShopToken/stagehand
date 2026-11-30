//! Config screen: view, add, edit and delete configuration values.

use anyhow::Result;
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent},
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{List, ListItem, ListState},
};
use stagehand::Store;
use stagehand::config::{self, ConfigEntry};

use super::{Action, draw_footer, edit_buffer, keep_selection_valid, pane_block, selected_style};

/// What the screen is currently doing.
#[derive(Default)]
enum Mode {
    #[default]
    Browse,
    /// Typing the name of a new value.
    NewName(String),
    /// Typing the value for `name`.
    EditValue { name: String, buffer: String },
    /// Waiting for y/n before deleting the stored value for this name.
    ConfirmDelete(String),
}

#[derive(Default)]
pub(super) struct ConfigScreen {
    entries: Vec<ConfigEntry>,
    state: ListState,
    mode: Mode,
    /// Outcome of the last action, shown under the list.
    message: Option<String>,
}

impl ConfigScreen {
    /// Reset transient state when the screen is entered.
    pub(super) fn open(&mut self) {
        self.mode = Mode::Browse;
        self.message = None;
    }

    pub(super) fn refresh(&mut self, store: &Store) -> Result<()> {
        self.entries = store.config_list()?;
        keep_selection_valid(&mut self.state, self.entries.len());
        Ok(())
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
                KeyCode::Enter => match config::validate_name(&buffer) {
                    Ok(()) => {
                        // Naming an existing value edits it instead.
                        let value = self
                            .entries
                            .iter()
                            .find(|entry| entry.name == buffer)
                            .map(|entry| entry.value.clone())
                            .unwrap_or_default();
                        self.message = None;
                        self.mode = Mode::EditValue {
                            name: buffer,
                            buffer: value,
                        };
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
            Mode::EditValue { name, mut buffer } => match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => {
                    let result = store.config_set(&name, &buffer);
                    self.report(result.map(|()| format!("set {name}")));
                }
                code => {
                    edit_buffer(&mut buffer, code);
                    self.mode = Mode::EditValue { name, buffer };
                }
            },
            Mode::ConfirmDelete(name) => {
                if key.code == KeyCode::Char('y') {
                    let result = store.config_delete(&name);
                    self.report(result.map(|_| format!("deleted {name}")));
                }
            }
        }
        Action::Stay
    }

    fn handle_browse_key(&mut self, key: KeyEvent) -> Action {
        let selected = self
            .state
            .selected()
            .and_then(|index| self.entries.get(index))
            .cloned();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Action::Back,
            KeyCode::Down | KeyCode::Char('j') => self.state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => self.state.select_previous(),
            KeyCode::Char('a') => {
                self.message = None;
                self.mode = Mode::NewName(String::new());
            }
            KeyCode::Enter | KeyCode::Char('e') => {
                if let Some(entry) = selected {
                    self.message = None;
                    self.mode = Mode::EditValue {
                        name: entry.name,
                        buffer: entry.value,
                    };
                }
            }
            KeyCode::Char('d') => {
                if let Some(entry) = selected {
                    if entry.is_default {
                        self.message = Some(format!("{} is already at its default", entry.name));
                    } else {
                        self.message = None;
                        self.mode = Mode::ConfirmDelete(entry.name);
                    }
                }
            }
            _ => {}
        }
        Action::Stay
    }

    /// Show the outcome of a store operation instead of crashing the UI on
    /// an error.
    fn report(&mut self, result: Result<String>) {
        self.message = Some(match result {
            Ok(message) => message,
            Err(err) => format!("error: {err:#}"),
        });
    }

    /// Draw the pane in `area`. Only the focused pane shows its keys.
    pub(super) fn draw(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let [list_area, footer_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(3)]).areas(area);

        let items = self.entries.iter().map(|entry| {
            let mut spans = vec![Span::raw(format!("{} = {}", entry.name, entry.value))];
            if entry.is_default {
                spans.push(Span::styled(
                    "  (default)",
                    Style::new().add_modifier(Modifier::DIM),
                ));
            }
            ListItem::new(Line::from(spans))
        });
        let list = List::new(items)
            .block(pane_block("config", focused))
            .highlight_style(selected_style());
        frame.render_stateful_widget(list, list_area, &mut self.state);

        // The footer is the status line while browsing, and the input line
        // while typing.
        let (title, text, typing) = match &self.mode {
            Mode::Browse => (
                " status ".to_string(),
                self.message.clone().unwrap_or_default(),
                false,
            ),
            Mode::NewName(buffer) => {
                let title = match &self.message {
                    Some(problem) => format!(" name of the new value ({problem}) "),
                    None => " name of the new value · enter next · esc cancel ".to_string(),
                };
                (title, buffer.clone(), true)
            }
            Mode::EditValue { name, buffer } => (
                format!(" value for {name} · enter save · esc cancel "),
                buffer.clone(),
                true,
            ),
            Mode::ConfirmDelete(name) => (
                " confirm ".to_string(),
                format!("delete the stored value for {name}? y/n"),
                false,
            ),
        };
        let keys = if focused && self.browsing() {
            " a add · e edit · d delete · tab services · esc back "
        } else {
            ""
        };
        draw_footer(frame, footer_area, &title, &text, typing, keys);
    }
}
