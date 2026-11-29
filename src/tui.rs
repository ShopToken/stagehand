//! Terminal UI: a home menu, and a config screen (`c`) to view, add, edit
//! and delete configuration values.

use std::time::Duration;

use anyhow::Result;
use maestro::Store;
use maestro::config::{self, ConfigEntry};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph},
};

/// How often to re-read state, so changes made by the CLI show up.
const REFRESH: Duration = Duration::from_secs(1);

pub fn run(store: &Store) -> Result<()> {
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, store);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, store: &Store) -> Result<()> {
    let mut app = App::new(store);
    loop {
        app.refresh()?;
        terminal.draw(|frame| app.draw(frame))?;

        if !event::poll(REFRESH)? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let ctrl_c =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl_c || app.handle_key(key) {
            return Ok(());
        }
    }
}

enum Screen {
    Home,
    Config,
}

/// The home menu: label and shortcut key of each screen it opens.
const MENU: [(&str, char); 1] = [("Config", 'c')];

/// What the config screen is currently doing.
enum Mode {
    Browse,
    /// Typing the name of a new value.
    NewName(String),
    /// Typing the value for `name`.
    EditValue {
        name: String,
        buffer: String,
    },
    /// Waiting for y/n before deleting the stored value for this name.
    ConfirmDelete(String),
}

struct App<'a> {
    store: &'a Store,
    screen: Screen,
    menu_state: ListState,
    entries: Vec<ConfigEntry>,
    config_state: ListState,
    mode: Mode,
    /// Outcome of the last config action, shown under the list.
    message: Option<String>,
}

impl<'a> App<'a> {
    fn new(store: &'a Store) -> Self {
        Self {
            store,
            screen: Screen::Home,
            menu_state: ListState::default().with_selected(Some(0)),
            entries: Vec::new(),
            config_state: ListState::default(),
            mode: Mode::Browse,
            message: None,
        }
    }

    fn refresh(&mut self) -> Result<()> {
        self.entries = self.store.config_list()?;
        keep_selection_valid(&mut self.config_state, self.entries.len());
        Ok(())
    }

    /// Returns true when the app should quit.
    fn handle_key(&mut self, key: KeyEvent) -> bool {
        match self.screen {
            Screen::Home => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => return true,
                KeyCode::Down | KeyCode::Char('j') => self.menu_state.select_next(),
                KeyCode::Up | KeyCode::Char('k') => self.menu_state.select_previous(),
                KeyCode::Enter => {
                    let selected = self.menu_state.selected().and_then(|i| MENU.get(i));
                    if let Some((_, shortcut)) = selected {
                        self.open(*shortcut);
                    }
                }
                KeyCode::Char(shortcut) => self.open(shortcut),
                _ => {}
            },
            Screen::Config => self.handle_config_key(key),
        }
        false
    }

    /// Open the screen with this menu shortcut, if there is one.
    fn open(&mut self, shortcut: char) {
        if shortcut == 'c' {
            self.screen = Screen::Config;
            self.message = None;
        }
    }

    fn handle_config_key(&mut self, key: KeyEvent) {
        match std::mem::replace(&mut self.mode, Mode::Browse) {
            Mode::Browse => self.handle_browse_key(key),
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
                    let result = self.store.config_set(&name, &buffer);
                    self.report(result.map(|()| format!("set {name}")));
                }
                code => {
                    edit_buffer(&mut buffer, code);
                    self.mode = Mode::EditValue { name, buffer };
                }
            },
            Mode::ConfirmDelete(name) => {
                if key.code == KeyCode::Char('y') {
                    let result = self.store.config_delete(&name);
                    self.report(result.map(|_| format!("deleted {name}")));
                }
            }
        }
    }

    fn handle_browse_key(&mut self, key: KeyEvent) {
        let selected = self
            .config_state
            .selected()
            .and_then(|index| self.entries.get(index))
            .cloned();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.screen = Screen::Home,
            KeyCode::Down | KeyCode::Char('j') => self.config_state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => self.config_state.select_previous(),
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
    }

    /// Show the outcome of a store operation instead of crashing the UI on
    /// an error.
    fn report(&mut self, result: Result<String>) {
        self.message = Some(match result {
            Ok(message) => message,
            Err(err) => format!("error: {err:#}"),
        });
    }

    fn draw(&mut self, frame: &mut Frame) {
        match self.screen {
            Screen::Home => self.draw_home(frame),
            Screen::Config => self.draw_config(frame),
        }
    }

    fn draw_home(&mut self, frame: &mut Frame) {
        let items = MENU
            .iter()
            .map(|(label, shortcut)| ListItem::new(format!("{shortcut}  {label}")));
        let list = List::new(items)
            .block(
                Block::bordered()
                    .title(" maestro ")
                    .title_bottom(" ↑/↓ move · enter open · q quit "),
            )
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        frame.render_stateful_widget(list, frame.area(), &mut self.menu_state);
    }

    fn draw_config(&mut self, frame: &mut Frame) {
        let [list_area, footer_area] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(3)]).areas(frame.area());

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
            .block(
                Block::bordered()
                    .title(" maestro config ")
                    .title_bottom(" ↑/↓ move · a add · e edit · d delete · esc back "),
            )
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        frame.render_stateful_widget(list, list_area, &mut self.config_state);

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
        if typing {
            let width = Line::from(text.as_str()).width() as u16;
            frame.set_cursor_position((footer_area.x + 1 + width, footer_area.y + 1));
        }
        frame.render_widget(
            Paragraph::new(text).block(Block::bordered().title(title)),
            footer_area,
        );
    }
}

fn keep_selection_valid(state: &mut ListState, len: usize) {
    match state.selected() {
        _ if len == 0 => state.select(None),
        None => state.select(Some(0)),
        Some(index) if index >= len => state.select(Some(len - 1)),
        Some(_) => {}
    }
}

/// Minimal line editing: append typed characters, backspace removes the last.
fn edit_buffer(buffer: &mut String, code: KeyCode) {
    match code {
        KeyCode::Char(c) => buffer.push(c),
        KeyCode::Backspace => {
            buffer.pop();
        }
        _ => {}
    }
}
