//! Terminal UI. Currently a stub: a read-only, scrollable list of notes.

use std::time::Duration;

use anyhow::Result;
use maestro::{Note, Store};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    style::{Modifier, Style},
    widgets::{Block, List, ListItem, ListState},
};

/// How often to re-read notes, so changes made by the CLI show up.
const REFRESH: Duration = Duration::from_secs(1);

pub fn run(store: &Store) -> Result<()> {
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, store);
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, store: &Store) -> Result<()> {
    let mut state = ListState::default();
    loop {
        let notes = store.list_notes()?;
        if notes.is_empty() {
            state.select(None);
        } else if state.selected().is_none() {
            state.select(Some(0));
        }
        terminal.draw(|frame| draw(frame, &notes, &mut state))?;

        if !event::poll(REFRESH)? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
            KeyCode::Down | KeyCode::Char('j') => state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => state.select_previous(),
            _ => {}
        }
    }
}

fn draw(frame: &mut Frame, notes: &[Note], state: &mut ListState) {
    let items = notes.iter().map(|note| {
        ListItem::new(format!(
            "{:>4}  {}  {}",
            note.id, note.created_at, note.text
        ))
    });
    let list = List::new(items)
        .block(
            Block::bordered()
                .title(" maestro notes ")
                .title_bottom(" ↑/↓ move · q quit "),
        )
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(list, frame.area(), state);
}
