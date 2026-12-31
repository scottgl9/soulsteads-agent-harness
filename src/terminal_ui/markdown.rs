use super::{safe, AMBER, BLUE, EDGE, GREEN, INK, MUTED, RED, TEAL, VIOLET};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

const CODE_BG: Color = Color::Rgb(30, 44, 62);

/// Line-local highlighting keeps streamed, incomplete fences readable. Tokenize
/// only the sanitized display text, never the source used for clipboard copy.
fn code_line(input: &str, language: &str) -> Line<'static> {
    use regex::Regex;
    use std::sync::LazyLock;
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?x)
            "(?:\\.|[^"\\])*" | '(?:\\.|[^'\\])*' | //.* | \#.* |
            \b(?:[0-9]+(?:\.[0-9]+)? | true|false|null|None|True|False |
                let|mut|fn|impl|pub|use|struct|enum|trait|type|match|if|else|elif |
                while|for|in|loop|break|continue|return|async|await|const|var |
                function|export|import|from|class|def|new|try|catch|except|raise |
                throw|with|as|do|done|then|fi)\b
        "#,
        )
        .unwrap()
    });
    let text = safe(input, 16 * 1024, false);
    let mut row = Line::from(Span::styled("  │ ", Style::default().fg(EDGE)));
    let style = Style::default().fg(INK).bg(CODE_BG);
    match language {
        "diff" | "patch" => {
            let color = if text.starts_with("@@") || text.starts_with("diff ") {
                BLUE
            } else if text.starts_with('+') {
                GREEN
            } else if text.starts_with('-') {
                RED
            } else {
                INK
            };
            row.push_span(Span::styled(text, style.fg(color)));
        }
        "rs" | "rust" | "py" | "python" | "sh" | "bash" | "js" | "javascript" | "ts"
        | "typescript" | "go" | "c" | "cpp" | "java" | "json" | "toml" | "yaml" | "yml" => {
            let mut start = 0;
            for token in TOKENS.find_iter(&text).take(256) {
                if token.start() > start {
                    row.push_span(Span::styled(text[start..token.start()].to_owned(), style));
                }
                let word = token.as_str();
                let color = match word.as_bytes()[0] {
                    b'"' | b'\'' => GREEN,
                    b'#' | b'/' => MUTED,
                    b'0'..=b'9' => AMBER,
                    _ => VIOLET,
                };
                row.push_span(Span::styled(word.to_owned(), style.fg(color)));
                start = token.end();
            }
            if start < text.len() {
                row.push_span(Span::styled(text[start..].to_owned(), style));
            }
        }
        _ => row.push_span(Span::styled(text, style)),
    }
    row
}

/// Render CommonMark as terminal widgets, not colored Markdown source. Raw
/// HTML is inert text; links don't emit terminal hyperlinks or open anything.
pub(super) fn render(input: &str) -> Vec<Line<'static>> {
    let mut out = Transcript::default();
    for event in Parser::new_ext(
        input,
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES,
    ) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { .. } => {
                    out.blank();
                    out.push_style(Style::default().fg(TEAL).add_modifier(Modifier::BOLD));
                }
                Tag::Emphasis => out.push_style(Style::default().add_modifier(Modifier::ITALIC)),
                Tag::Strong => out.push_style(Style::default().add_modifier(Modifier::BOLD)),
                Tag::Strikethrough => {
                    out.push_style(Style::default().add_modifier(Modifier::CROSSED_OUT))
                }
                Tag::Link { .. } => {
                    out.push_style(Style::default().fg(EDGE).add_modifier(Modifier::UNDERLINED))
                }
                Tag::Image { .. } => {
                    out.write("Image: ", Style::default().fg(MUTED));
                }
                Tag::BlockQuote(_) => {
                    out.blank();
                    out.quote += 1;
                }
                Tag::List(start) => {
                    out.finish();
                    out.lists.push(start);
                }
                Tag::Item => {
                    out.finish();
                    let marker = if let Some(Some(n)) = out.lists.last_mut() {
                        let marker = format!("{n}. ");
                        *n = n.saturating_add(1);
                        marker
                    } else {
                        "• ".into()
                    };
                    out.write(&marker, Style::default().fg(TEAL));
                }
                Tag::CodeBlock(kind) => {
                    out.blank();
                    let label = match kind {
                        CodeBlockKind::Fenced(info) => {
                            safe(info.split_whitespace().next().unwrap_or("code"), 32, false)
                        }
                        CodeBlockKind::Indented => "code".into(),
                    };
                    out.lines.push(Line::styled(
                        format!("  ╭─ {label} "),
                        Style::default().fg(EDGE),
                    ));
                    out.code = Some(label.to_ascii_lowercase());
                }
                Tag::Table(_) => out.blank(),
                Tag::TableRow | Tag::TableHead => {
                    out.finish();
                    out.write("│ ", Style::default().fg(MUTED));
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Heading(_) => {
                    out.styles.pop();
                    out.blank();
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link => {
                    out.styles.pop();
                }
                TagEnd::Paragraph => {
                    if out.lists.is_empty() {
                        out.blank();
                    } else {
                        out.finish();
                    }
                }
                TagEnd::Item => out.finish(),
                TagEnd::List(_) => {
                    out.finish();
                    out.lists.pop();
                    if out.lists.is_empty() {
                        out.blank();
                    }
                }
                TagEnd::BlockQuote(_) => {
                    out.finish();
                    out.quote = out.quote.saturating_sub(1);
                    out.blank();
                }
                TagEnd::CodeBlock => {
                    out.code = None;
                    out.lines
                        .push(Line::styled("  ╰─", Style::default().fg(EDGE)));
                    out.blank();
                }
                TagEnd::TableCell => out.write(" │ ", Style::default().fg(MUTED)),
                TagEnd::TableRow | TagEnd::TableHead => out.finish(),
                TagEnd::Table => out.blank(),
                _ => {}
            },
            Event::Text(text) if out.code.is_some() => {
                let language = out.code.as_deref().unwrap_or_default();
                out.lines
                    .extend(text.lines().map(|line| code_line(line, language)));
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                for (i, line) in text.split('\n').enumerate() {
                    if i != 0 {
                        out.finish();
                    }
                    out.write(line, Style::default());
                }
            }
            Event::Code(text) => out.write(&text, Style::default().fg(AMBER).bg(CODE_BG)),
            Event::SoftBreak => out.write(" ", Style::default()),
            Event::HardBreak => out.finish(),
            Event::Rule => {
                out.blank();
                out.write("────────────────", Style::default().fg(MUTED));
                out.blank();
            }
            Event::TaskListMarker(done) => {
                out.write(if done { "☑ " } else { "☐ " }, Style::default().fg(TEAL))
            }
            _ => {}
        }
    }
    out.finish();
    while out.lines.last().is_some_and(|l| l.spans.is_empty()) {
        out.lines.pop();
    }
    out.lines
}

#[derive(Default)]
struct Transcript {
    lines: Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    styles: Vec<Style>,
    lists: Vec<Option<u64>>,
    quote: usize,
    code: Option<String>,
}

impl Transcript {
    fn push_style(&mut self, style: Style) {
        let current = self.styles.last().copied().unwrap_or_default();
        self.styles.push(current.patch(style));
    }

    fn write(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        if self.current.is_empty() {
            self.current
                .push(Span::raw("  ".repeat(self.lists.len().max(1))));
            if self.quote > 0 {
                self.current.push(Span::styled(
                    "│ ".repeat(self.quote),
                    Style::default().fg(MUTED),
                ));
            }
        }
        self.current.push(Span::styled(
            safe(text, 16 * 1024, false),
            self.styles.last().copied().unwrap_or_default().patch(style),
        ));
    }

    fn finish(&mut self) {
        if !self.current.is_empty() {
            self.lines
                .push(Line::from(std::mem::take(&mut self.current)));
        }
    }

    fn blank(&mut self) {
        self.finish();
        if self.lines.last().is_some_and(|l| !l.spans.is_empty()) {
            self.lines.push(Line::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_code_and_diffs_without_changing_literal_text() {
        let row = code_line("let n = 42; // 例", "rust");
        assert_eq!(row.to_string(), "  │ let n = 42; // 例");
        for (token, color) in [("let", VIOLET), ("42", AMBER), ("// 例", MUTED)] {
            assert!(row
                .spans
                .iter()
                .any(|s| s.content == token && s.style.fg == Some(color)));
        }
        for (text, color) in [("+ hello", GREEN), ("- goodbye", RED), ("@@ context", BLUE)] {
            assert_eq!(code_line(text, "diff").spans[1].style.fg, Some(color));
        }
        assert!(!code_line("x\x1b[0m", "js").to_string().contains('\x1b'));
    }

    #[test]
    fn renders_structure_instead_of_markers_and_keeps_literal_code() {
        let lines = render("## Release notes\n\n- **Bold** and *emphasis*, with `thing_id`.\n- [docs](https://example.org)\n\n```rust\n    let foo_bar = \"**literal**\";\n```");
        let text = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("  Release notes"));
        assert!(text.contains("• Bold and emphasis, with thing_id."));
        assert!(text.contains("• docs"));
        assert!(text.contains("╭─ rust"));
        assert!(text.contains("│     let foo_bar = \"**literal**\";"));
        assert!(!text.contains("##") && !text.contains("```") && !text.contains("https://"));
        assert!(lines
            .iter()
            .flat_map(|l| &l.spans)
            .any(|s| s.content == "Bold" && s.style.add_modifier.contains(Modifier::BOLD)));
    }
}
