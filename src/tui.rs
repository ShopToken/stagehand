//! Terminal UI shell: the event loop, and the home menu that opens the
//! deployments (`d`), services (`s`) and config (`c`) screens.

mod config;
mod deployments;
mod services;

use std::time::Duration;

use anyhow::Result;
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph},
};
use stagehand::{Store, proxy};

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
        let changes = store.changes();
        if ctrl_c || app.handle_key(key) {
            return Ok(());
        }
        if store.changes() != changes {
            // Something was saved: bring a running proxy up to date with it.
            proxy::sync(store)?;
        }
    }
}

/// What a sub-screen wants the app to do after it handled a key.
enum Action {
    Stay,
    /// Return to the home screen.
    Back,
}

enum Screen {
    Home,
    Config,
    Deployments,
    Services,
}

/// The home menu: label, shortcut key, and what it opens.
const MENU: [(&str, char); 3] = [("Deployments", 'd'), ("Services", 's'), ("Config", 'c')];

struct App<'a> {
    store: &'a Store,
    screen: Screen,
    menu_state: ListState,
    config: config::ConfigScreen,
    deployments: deployments::DeploymentsScreen,
    services: services::ServicesScreen,
}

impl<'a> App<'a> {
    fn new(store: &'a Store) -> Self {
        Self {
            store,
            screen: Screen::Home,
            menu_state: ListState::default().with_selected(Some(0)),
            config: config::ConfigScreen::default(),
            deployments: deployments::DeploymentsScreen::default(),
            services: services::ServicesScreen::default(),
        }
    }

    fn refresh(&mut self) -> Result<()> {
        self.config.refresh(self.store)?;
        self.deployments.refresh(self.store)?;
        self.services.refresh(self.store)?;
        Ok(())
    }

    /// Returns true when the app should quit.
    fn handle_key(&mut self, key: KeyEvent) -> bool {
        let action = match self.screen {
            Screen::Home => {
                match key.code {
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
                }
                Action::Stay
            }
            Screen::Config => self.config.handle_key(self.store, key),
            Screen::Deployments => self.deployments.handle_key(self.store, key),
            Screen::Services => self.services.handle_key(self.store, key),
        };
        if let Action::Back = action {
            self.screen = Screen::Home;
        }
        false
    }

    /// Open the screen with this menu shortcut, if there is one.
    fn open(&mut self, shortcut: char) {
        match shortcut {
            'd' => {
                self.deployments.open();
                self.screen = Screen::Deployments;
            }
            's' => {
                self.services.open();
                self.screen = Screen::Services;
            }
            'c' => {
                self.config.open();
                self.screen = Screen::Config;
            }
            _ => {}
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        match self.screen {
            Screen::Home => self.draw_home(frame),
            Screen::Config => self.config.draw(frame),
            Screen::Deployments => self.deployments.draw(frame),
            Screen::Services => self.services.draw(frame),
        }
    }

    fn draw_home(&mut self, frame: &mut Frame) {
        let items = MENU
            .iter()
            .map(|(label, shortcut)| ListItem::new(format!("{shortcut}  {label}")));
        let list = List::new(items)
            .block(
                Block::bordered()
                    .title(" stagehand ")
                    .title_bottom(" ↑/↓ move · enter open · q quit "),
            )
            .highlight_style(selected_style());
        frame.render_stateful_widget(list, frame.area(), &mut self.menu_state);
    }
}

fn selected_style() -> Style {
    Style::new().add_modifier(Modifier::REVERSED)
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

/// The bordered one-line box at the bottom of a screen. It is a status line,
/// or with `typing` an input line with the cursor at the end of `text`.
fn draw_footer(frame: &mut Frame, area: Rect, title: &str, text: &str, typing: bool) {
    if typing {
        let width = Line::from(text).width() as u16;
        frame.set_cursor_position((area.x + 1 + width, area.y + 1));
    }
    frame.render_widget(
        Paragraph::new(text).block(Block::bordered().title(title)),
        area,
    );
}

/// One `label value` row of a detail pane or form, with the label padded to
/// `width`. The focused row of a form has its label highlighted.
fn field_line<'a>(label: &'a str, value: &'a str, focused: bool, width: usize) -> Line<'a> {
    let label_style = if focused {
        selected_style()
    } else {
        Style::new().add_modifier(Modifier::DIM)
    };
    Line::from(vec![
        Span::styled(format!("{label:<width$}"), label_style),
        Span::raw(" "),
        Span::raw(value),
    ])
}
