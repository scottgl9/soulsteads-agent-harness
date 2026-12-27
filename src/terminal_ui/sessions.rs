use super::{block, safe, styled, EDGE, INK, MUTED, TEAL};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::Line,
    widgets::Paragraph,
    Frame,
};
use soulsteads_harness::journal::RecentSessions;
use std::time::{Duration, SystemTime};

struct Entry {
    id: String,
    title: String,
    model: String,
    age: String,
    searchable: String,
}

pub(super) struct Picker {
    entries: Vec<Entry>,
    query: String,
    selected: usize,
    page_size: usize,
    current: Option<String>,
    limited: bool,
}

pub(super) enum KeyAction {
    Keep,
    Close,
    Open(String),
}

impl Picker {
    pub(super) fn new(recent: RecentSessions, current: Option<&str>) -> Self {
        let now = SystemTime::now();
        Self {
            entries: recent
                .sessions
                .into_iter()
                .map(|session| {
                    let title = safe(
                        session.title.as_deref().unwrap_or("Untitled session"),
                        200,
                        false,
                    );
                    let model = safe(&session.model, 120, false);
                    let searchable = format!("{} {title} {model}", session.id).to_lowercase();
                    Entry {
                        id: session.id,
                        title,
                        model,
                        age: age(now.duration_since(session.modified).unwrap_or_default()),
                        searchable,
                    }
                })
                .collect(),
            query: String::new(),
            selected: 0,
            page_size: 0,
            current: current.map(str::to_owned),
            limited: recent.limited,
        }
    }

    fn matching(&self) -> impl Iterator<Item = &Entry> {
        let query = self.query.to_lowercase();
        self.entries.iter().filter(move |entry| {
            query
                .split_whitespace()
                .all(|word| entry.searchable.contains(word))
        })
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> KeyAction {
        match key.code {
            KeyCode::Esc | KeyCode::F(6) => return KeyAction::Close,
            KeyCode::Enter if self.page_size != 0 => {
                return self
                    .matching()
                    .nth(self.selected)
                    .map_or(KeyAction::Keep, |entry| KeyAction::Open(entry.id.clone()));
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = (self.selected + 1).min(self.matching().count().saturating_sub(1))
            }
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(self.page_size),
            KeyCode::PageDown => {
                self.selected =
                    (self.selected + self.page_size).min(self.matching().count().saturating_sub(1));
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.selected = 0;
            }
            KeyCode::Char(c)
                if !(c.is_control()
                    || key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT))
                    && self.query.len() + c.len_utf8() <= 128 =>
            {
                self.query.push(c);
                self.selected = 0;
            }
            _ => {}
        }
        KeyAction::Keep
    }

    pub(super) fn render(&mut self, frame: &mut Frame<'_>, area: Rect, compact: bool) {
        let [filter, items, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(if compact { 2 } else { 1 }),
        ])
        .areas(area);
        frame.render_widget(
            Paragraph::new(format!(" Filter: {}▏", safe(&self.query, 128, false)))
                .style(Style::default().fg(INK)),
            filter,
        );
        let row_height = if compact { 1 } else { 2 };
        self.page_size = usize::from(items.height.saturating_sub(2) / row_height);
        let entries: Vec<_> = self.matching().collect();
        let mut lines = Vec::new();
        if entries.is_empty() {
            lines.push(styled(
                if self.query.is_empty() {
                    "  No saved sessions"
                } else {
                    "  No matching sessions"
                },
                MUTED,
            ));
        }
        let first = self
            .selected
            .saturating_sub(self.page_size.saturating_sub(1));
        for (position, entry) in entries.iter().enumerate().skip(first).take(self.page_size) {
            let selected = position == self.selected;
            let active = self.current.as_deref() == Some(entry.id.as_str());
            let marker = if selected { "›" } else { " " };
            let current = if active { " · current" } else { "" };
            let label = format!(" {marker} {}{current}", entry.title);
            lines.push(if selected {
                Line::styled(
                    label,
                    Style::default().fg(TEAL).add_modifier(Modifier::BOLD),
                )
            } else {
                styled(label, INK)
            });
            if !compact {
                lines.push(styled(
                    format!("   {} · {} · {}", entry.age, entry.model, entry.id),
                    MUTED,
                ));
            }
        }
        let title = if self.limited {
            " Recent sessions "
        } else {
            " Saved sessions "
        };
        frame.render_widget(Paragraph::new(lines).block(block(title, EDGE)), items);
        let shortcuts = if compact {
            " ↑↓ · Enter open · Esc back"
        } else {
            "  ↑/↓ select · Enter open · Esc back · /resume ID for older sessions"
        };
        let mut hints = Vec::new();
        if compact {
            hints.push(styled(
                entries
                    .get(self.selected)
                    .map_or_else(String::new, |entry| {
                        let short_id = entry.id.chars().take(8).collect::<String>();
                        format!(" {} · {}", short_id, entry.model)
                    }),
                MUTED,
            ));
        }
        hints.push(styled(shortcuts, MUTED));
        frame.render_widget(Paragraph::new(hints), footer);
    }
}

fn age(duration: Duration) -> String {
    let minutes = duration.as_secs() / 60;
    match minutes {
        0 => "Now".into(),
        1..=59 => format!("{minutes}m ago"),
        60..=1439 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1440),
    }
}
