//! Only display the bounded tool metadata retained by the transcript.
use super::{
    duration_label, safe, styled, Tool, Turn, AMBER, BLUE, GREEN, INK, MUTED, RED, TEAL, VIOLET,
};
use crossterm::event::{Event, KeyCode, KeyModifiers};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Row, Table},
    Frame,
};

#[derive(Clone, Copy)]
enum Outcome {
    Success,
    Active,
    Failure,
    Warning,
}

impl Outcome {
    fn of(status: &str) -> Self {
        match status {
            "ok" | "completed" => Self::Success,
            "Working" | "proposed" | "allow" | "running" | "waiting for approval" => Self::Active,
            "failed" | "Failed" | "error" | "timed out" | "timed_out" | "limit exceeded"
            | "limit_exceeded" => Self::Failure,
            // This includes denied, interrupted, uncertain and unrecognized outcomes.
            _ => Self::Warning,
        }
    }

    fn attention(self) -> bool {
        matches!(self, Self::Failure | Self::Warning)
    }

    fn badge(self, status: &str) -> Span<'static> {
        let (mark, color) = match self {
            Self::Success => ("✓", GREEN),
            Self::Active => ("●", BLUE),
            Self::Failure => ("✗", RED),
            Self::Warning => ("!", AMBER),
        };
        Span::styled(
            format!("{mark} {status}"),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )
    }
}

fn category(name: &str) -> (&'static str, Color) {
    match name {
        "read_file" | "read_batch" | "session_read" => ("📄", BLUE),
        "list_dir" => ("📂", BLUE),
        "search_files" | "session_search" | "memory_recall" => ("🔎", TEAL),
        "write_file" | "edit_file" | "edit_files" => ("📝", AMBER),
        "run_command" | "job_start" | "job_status" | "job_wait" | "job_cancel" => ("💻", VIOLET),
        "ask_operator" => ("💬", AMBER),
        "task_list" => ("📋", TEAL),
        "skill_read" | "skill_activate" => ("📚", BLUE),
        "delegate" | "delegate_group" | "child_start" | "child_status" | "child_wait"
        | "child_cancel" | "a2a_send" | "a2a_get_task" | "a2a_wait" => ("🤝", VIOLET),
        _ if name.starts_with("mcp__") => ("🔌", VIOLET),
        _ => ("🔧", INK),
    }
}

impl Tool {
    fn label(&self, icons: bool) -> Span<'static> {
        let (icon, color) = category(&self.name);
        let name = if icons {
            format!("{icon} {}", self.name)
        } else {
            self.name.clone()
        };
        Span::styled(name, Style::default().fg(color))
    }

    fn duration(&self) -> Option<std::time::Duration> {
        self.elapsed.or_else(|| self.started.map(|a| a.elapsed()))
    }

    fn line(&self, prefix: &str, icons: bool, elapsed: bool) -> Line<'static> {
        let mut line = styled(prefix, MUTED);
        line.push_span(self.label(icons));
        line.push_span("  ");
        line.push_span(Outcome::of(&self.status).badge(&self.status));
        if elapsed {
            let time = duration_label(self.duration());
            line.push_span(Span::styled(time, Style::default().fg(MUTED)));
        }
        line
    }
}

impl Turn {
    pub(super) fn summary(&self, selected: bool, expanded: bool, icons: bool) -> Line<'static> {
        let arrow = if expanded { "▾" } else { "▸" };
        let plural = if self.tool_total == 1 { "" } else { "s" };
        let mut line = styled(
            format!("  {arrow} Activity · {} tool call{plural}", self.tool_total),
            if selected { TEAL } else { MUTED },
        );
        let issues = self
            .tools
            .iter()
            .filter(|t| Outcome::of(&t.status).attention())
            .count();
        if issues > 0 {
            line.push_span(Span::styled(
                format!("  ! {issues} to review"),
                Style::default().fg(AMBER),
            ));
        }
        if !expanded {
            if let Some(tool) = self.tools.last() {
                line.push_span("  ");
                if icons {
                    line.push_span(format!("{} ", category(&tool.name).0));
                }
                line.push_span(Outcome::of(&tool.status).badge(&tool.status));
            }
        }
        if self.tool_total > self.tools.len() {
            line.push_span("  · partial");
        }
        if selected {
            line.push_span(Span::styled("  · F2", Style::default().fg(MUTED)));
        }
        line
    }

    pub(super) fn details(
        &self,
        focus: Option<usize>,
        icons: bool,
        elapsed: bool,
    ) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for (i, tool) in self.tools.iter().enumerate() {
            let branch = if focus == Some(i) {
                "  › "
            } else if i + 1 == self.tool_total {
                "  └ "
            } else {
                "  ├ "
            };
            let mut line = tool.line(branch, icons, elapsed);
            if focus == Some(i) {
                line = line.style(
                    Style::default()
                        .bg(super::HIGHLIGHT)
                        .add_modifier(Modifier::BOLD),
                );
            }
            lines.push(line);
        }
        if self.tool_total > self.tools.len() {
            lines.push(styled("  └ More in the session journal", MUTED));
        }
        lines
    }

    pub(super) fn status_line(&self, elapsed: bool) -> Line<'static> {
        let mut line = styled("  ", MUTED);
        line.push_span(Outcome::of(&self.status).badge(&self.status));
        if elapsed {
            let time = duration_label(self.elapsed.or_else(|| self.started.map(|a| a.elapsed())));
            line.push_span(Span::styled(time, Style::default().fg(MUTED)));
        }
        let usage = &self.usage;
        if usage.requests > 0 && usage.unknown_requests == 0 && self.usage_verified {
            line.push_span(Span::styled(
                format!(
                    "  ·  {} in / {} out",
                    usage.prompt_tokens, usage.completion_tokens
                ),
                Style::default().fg(BLUE),
            ));
        } else if usage.requests > 0 {
            let known = usage.prompt_tokens.saturating_add(usage.completion_tokens);
            if known > 0 {
                line.push_span(Span::styled(
                    format!("  ·  ≥{known} tokens (partial)"),
                    Style::default().fg(AMBER),
                ));
            } else {
                line.push_span(Span::styled(
                    "  ·  tokens unknown",
                    Style::default().fg(AMBER),
                ));
            }
        }
        line
    }
}

#[derive(Default)]
pub(super) struct Browser {
    query: String,
    issues: bool,
    selected: usize,
    page: usize,
    matches: Vec<(usize, usize)>,
}

impl Browser {
    pub(super) fn new(query: &str) -> Self {
        Self {
            query: safe(query, 120, false),
            ..Self::default()
        }
    }

    fn append(&mut self, text: &str) {
        let text = safe(text, 120, false);
        if self.query.len() + text.len() <= 120 {
            self.query.push_str(&text);
            self.selected = 0;
        }
    }

    pub(super) fn input(&mut self, input: &Event) -> super::transcript::Action {
        use super::transcript::Action;
        match input {
            Event::Paste(text) => self.append(text.lines().next().unwrap_or_default()),
            Event::Key(key) => match key.code {
                KeyCode::F(5) | KeyCode::Esc => return Action::Close,
                KeyCode::Enter => {
                    if let Some(&(turn, tool)) = self.matches.get(self.selected) {
                        return Action::Jump(turn, tool);
                    }
                }
                KeyCode::Tab => {
                    self.issues = !self.issues;
                    self.selected = 0;
                }
                KeyCode::Up => self.selected = self.selected.saturating_sub(1),
                KeyCode::Down => self.selected += 1,
                KeyCode::PageUp => self.selected = self.selected.saturating_sub(self.page),
                KeyCode::PageDown => self.selected += self.page,
                KeyCode::Home => self.selected = 0,
                KeyCode::End => self.selected = self.matches.len().saturating_sub(1),
                KeyCode::Backspace => {
                    self.query.pop();
                    self.selected = 0;
                }
                KeyCode::Char(c)
                    if !c.is_control()
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.append(c.encode_utf8(&mut [0; 4]));
                }
                _ => {}
            },
            _ => {}
        }
        Action::Keep
    }

    pub(super) fn render<'a>(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        turns: impl Iterator<Item = &'a Turn>,
        icons: bool,
        elapsed: bool,
    ) {
        let turns: Vec<_> = turns.collect();
        let query = self.query.trim().to_lowercase();
        let anchor = self
            .matches
            .get(self.selected)
            .copied()
            .filter(|_| self.selected > 0);
        self.matches.clear();
        for (i, turn) in turns.iter().enumerate().rev() {
            for (j, tool) in turn.tools.iter().enumerate().rev() {
                if self.issues && !Outcome::of(&tool.status).attention() {
                    continue;
                }
                if query.is_empty()
                    || tool.name.to_lowercase().contains(&query)
                    || tool.status.to_lowercase().contains(&query)
                {
                    self.matches.push((i, j));
                }
            }
        }
        if let Some(index) = anchor.and_then(|key| self.matches.iter().position(|&x| x == key)) {
            self.selected = index;
        }
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
        let [filter, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
        let header = body.height >= 4;
        self.page = usize::from(body.height.saturating_sub(u16::from(header))).max(1);
        let offset = self
            .selected
            .saturating_sub(self.page / 2)
            .min(self.matches.len().saturating_sub(self.page));
        let mode = if self.issues { "Issues" } else { "All" };
        let index = if self.matches.is_empty() {
            0
        } else {
            self.selected + 1
        };
        let mut search = styled(format!(" {mode} {index}/{}  › ", self.matches.len()), TEAL);
        let remaining = usize::from(area.width).saturating_sub(search.width());
        if self.query.is_empty() {
            if remaining >= 24 {
                search.push_span(Span::styled(
                    "Filter by name or status",
                    Style::default().fg(MUTED),
                ));
            }
        } else {
            search.push_span(super::transcript::query_tail(&self.query, remaining));
        }
        frame.render_widget(Paragraph::new(search), filter);
        if self.matches.is_empty() {
            frame.render_widget(
                Paragraph::new(styled(" No matching tool calls.", MUTED)),
                body,
            );
            return;
        }

        // Reserve space for the outcome even with a long MCP tool name.
        let mut widths = vec![
            Constraint::Length(6),
            Constraint::Fill(3),
            Constraint::Fill(2),
        ];
        let mut titles = vec!["  Turn", "Tool", "Status"];
        let timing = elapsed && body.width >= 52;
        if timing {
            widths.push(Constraint::Length(10));
            titles.push("Elapsed");
        }
        let rows = self
            .matches
            .iter()
            .enumerate()
            .skip(offset)
            .take(self.page)
            .map(|(i, &(turn, tool))| {
                let call = &turns[turn].tools[tool];
                let mark = if i == self.selected { "›" } else { " " };
                let mut cells = vec![
                    Span::styled(format!("{mark} T{}", turn + 1), Style::default().fg(MUTED)),
                    call.label(icons),
                    Outcome::of(&call.status).badge(&call.status),
                ];
                if timing {
                    let time = call
                        .duration()
                        .map_or_else(|| "—".into(), |t| format!("{:.1}s", t.as_secs_f64()));
                    cells.push(Span::styled(time, Style::default().fg(MUTED)));
                }
                let row = Row::new(cells);
                if i == self.selected {
                    row.style(
                        Style::default()
                            .bg(super::HIGHLIGHT)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    row
                }
            });
        let mut table = Table::new(rows, widths);
        if header {
            table = table.header(
                Row::new(titles).style(Style::default().fg(MUTED).add_modifier(Modifier::BOLD)),
            );
        }
        frame.render_widget(table, body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_browser_keeps_status_visible_and_pages_to_the_exact_call() {
        use super::super::transcript::{Action, Panel};
        use ratatui::{backend::TestBackend, Terminal};

        let turn = Turn {
            tools: vec![
                Tool::recorded(
                    "a",
                    "mcp__very_long_name_that_would_hide_the_outcome",
                    "error",
                ),
                Tool::recorded("b", "read_file", "ok"),
                Tool::recorded("c", "list_dir", "ok"),
                Tool::recorded("d", "run_command", "ok"),
            ],
            tool_total: 4,
            ..Turn::default()
        };
        let mut panel = Panel::tools("");
        let mut terminal = Terminal::new(TestBackend::new(28, 7)).unwrap();
        let mut draw = |panel: &mut Panel| {
            terminal
                .draw(|frame| {
                    panel.render(frame, frame.area(), [&turn].into_iter(), true, true);
                })
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        let key = |code| Event::Key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE));
        assert!(draw(&mut panel).contains("All 1/4"));
        panel.input(&key(KeyCode::PageDown));
        assert!(draw(&mut panel).contains("All 4/4"));
        panel.input(&key(KeyCode::Tab));
        let screen = draw(&mut panel);
        assert!(
            screen.contains("Issues 1/1") && screen.contains("✗ error"),
            "{screen}"
        );
        assert!(matches!(
            panel.input(&key(KeyCode::Enter)),
            Action::Jump(0, 0)
        ));
        panel.input(&Event::Paste("missing\nignore".into()));
        assert!(draw(&mut panel).contains("No matching tool calls"));
        assert!(matches!(panel.input(&key(KeyCode::Enter)), Action::Keep));
    }

    #[test]
    fn statuses_keep_text_and_distinguish_warning_from_success() {
        for (status, color, attention) in [
            ("ok", GREEN, false),
            ("running", BLUE, false),
            ("error", RED, true),
            ("denied", AMBER, true),
            ("interrupted · effect unknown", AMBER, true),
            ("effect unknown", AMBER, true),
            ("new status", AMBER, true),
        ] {
            let outcome = Outcome::of(status);
            let badge = outcome.badge(status);
            assert_eq!(badge.style.fg, Some(color));
            assert!(badge.content.contains(status));
            assert_eq!(outcome.attention(), attention);
        }
    }

    #[test]
    fn icons_and_timing_are_optional_and_collapsed_calls_keep_names_hidden() {
        let mut tool = Tool::recorded("id", "read_file", "ok");
        tool.elapsed = Some(std::time::Duration::from_secs(2));
        let turn = Turn {
            tools: vec![tool],
            tool_total: 2,
            ..Turn::default()
        };
        let summary = turn.summary(true, false, true).to_string();
        assert!(!summary.contains("read_file"));
        assert!(summary.contains("partial"));
        let rows = turn.details(None, false, false);
        assert_eq!(rows[0].to_string(), "  ├ read_file  ✓ ok");
        assert!(rows[1].to_string().contains("journal"));
        let row = turn.details(None, true, true)[0].to_string();
        assert!(row.contains("📄") && row.contains("2.0s"));
    }

    #[test]
    fn turn_reports_known_tokens_without_inventing_missing_usage() {
        let mut turn = Turn::default();
        turn.usage.add(Some(12), Some(3));
        turn.usage.add(Some(7), Some(2));
        assert!(turn
            .status_line(false)
            .to_string()
            .contains("≥24 tokens (partial)"));
        turn.usage_verified = true;
        assert!(turn
            .status_line(false)
            .to_string()
            .contains("19 in / 5 out"));
        turn.usage.add(None, Some(2));
        assert!(turn
            .status_line(false)
            .to_string()
            .contains("≥26 tokens (partial)"));
        let mut missing = Turn::default();
        missing.usage.add(None, None);
        assert!(!missing.status_line(false).to_string().contains('0'));
    }
}
