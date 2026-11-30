//! Terminal UI shell: the event loop, the deployments screen it opens on,
//! and the settings screen (`x`) with the services and config panes.

mod config;
mod deployments;
mod services;
mod theme;

use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Block, ListState, Paragraph},
};
use stagehand::{Store, proxy};

/// How often to re-read state, so changes made by the CLI show up.
const REFRESH: Duration = Duration::from_secs(1);
/// How often to redraw while something is animated.
const TICK: Duration = Duration::from_millis(100);

pub fn run(store: &Store) -> Result<()> {
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, store);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, store: &Store) -> Result<()> {
    let mut app = App::new(store);
    // When state was last re-read; `None` to do it before the next draw.
    let mut refreshed: Option<Instant> = None;
    loop {
        // A finished background command changed things too.
        let stale = refreshed.is_none_or(|at| at.elapsed() >= REFRESH);
        if app.deployments.poll_jobs() || stale {
            app.refresh()?;
            refreshed = Some(Instant::now());
        }
        terminal.draw(|frame| app.draw(frame))?;

        let wait = if app.deployments.working() {
            TICK
        } else {
            REFRESH
        };
        if !event::poll(wait)? {
            continue;
        }
        refreshed = None;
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

/// What a screen wants the app to do after it handled a key.
enum Action {
    Stay,
    /// Return to the deployments screen.
    Back,
    /// Open the settings screen.
    Settings,
    Quit,
}

enum Screen {
    Deployments,
    Settings,
}

/// The pane of the settings screen that has the keyboard.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Services,
    Config,
}

struct App<'a> {
    store: &'a Store,
    screen: Screen,
    pane: Pane,
    config: config::ConfigScreen,
    deployments: deployments::DeploymentsScreen,
    services: services::ServicesScreen,
}

impl<'a> App<'a> {
    fn new(store: &'a Store) -> Self {
        Self {
            store,
            screen: Screen::Deployments,
            pane: Pane::Services,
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
            Screen::Deployments => self.deployments.handle_key(self.store, key),
            Screen::Settings => self.handle_settings_key(key),
        };
        match action {
            Action::Stay => {}
            Action::Back => self.screen = Screen::Deployments,
            Action::Settings => {
                self.config.open();
                self.services.open();
                self.pane = Pane::Services;
                self.screen = Screen::Settings;
            }
            Action::Quit => return true,
        }
        false
    }

    /// Tab moves between the panes, unless the focused one is in the middle
    /// of an edit (where tab moves between fields); other keys go to it.
    fn handle_settings_key(&mut self, key: KeyEvent) -> Action {
        let browsing = match self.pane {
            Pane::Services => self.services.browsing(),
            Pane::Config => self.config.browsing(),
        };
        if browsing && matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.pane = match self.pane {
                Pane::Services => Pane::Config,
                Pane::Config => Pane::Services,
            };
            return Action::Stay;
        }
        match self.pane {
            Pane::Services => self.services.handle_key(self.store, key),
            Pane::Config => self.config.handle_key(self.store, key),
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        // The theme's background, wherever nothing else is drawn.
        frame.render_widget(Block::new().style(theme::base()), frame.area());
        match self.screen {
            Screen::Deployments => self.deployments.draw(frame),
            Screen::Settings => {
                let [services_area, config_area] =
                    Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)])
                        .areas(frame.area());
                let pane = self.pane;
                self.services
                    .draw(frame, services_area, pane == Pane::Services);
                self.config.draw(frame, config_area, pane == Pane::Config);
            }
        }
    }
}

/// The bordered block around a settings pane's list. The focused pane has
/// its title highlighted.
fn pane_block(title: &str, focused: bool) -> Block<'static> {
    let title = Span::raw(format!(" {title} "));
    if focused {
        theme::block().title(title.style(selected_style()))
    } else {
        theme::block().title(title)
    }
}

/// The selected row of a list or table.
fn selected_style() -> Style {
    theme::selected()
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
/// `keys` are listed along its bottom edge.
fn draw_footer(frame: &mut Frame, area: Rect, title: &str, text: &str, typing: bool, keys: &str) {
    if typing {
        let width = Line::from(text).width() as u16;
        frame.set_cursor_position((area.x + 1 + width, area.y + 1));
    }
    frame.render_widget(
        Paragraph::new(text).block(theme::block().title(title).title_bottom(theme::keys(keys))),
        area,
    );
}

/// One `label value` row of a detail pane or form, with the label padded to
/// `width`. The focused row of a form has its label highlighted.
fn field_line<'a>(label: &'a str, value: &'a str, focused: bool, width: usize) -> Line<'a> {
    let label_style = if focused {
        selected_style()
    } else {
        theme::dim()
    };
    Line::from(vec![
        Span::styled(format!("{label:<width$}"), label_style),
        Span::raw(" "),
        Span::raw(value),
    ])
}
