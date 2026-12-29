use ratatui::{prelude::*, widgets::*};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Panel};
use crate::ui::components::sql_highlight::{highlight_sql, highlight_sql_with_prefix};

/// Most text lines the query box shows before it scrolls.
const MAX_INPUT_LINES: usize = 6;

pub fn render(frame: &mut Frame, app: &App) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(frame.area());

    render_title_bar(frame, outer[0]);
    let popup_anchor = render_main(frame, app, outer[1]);
    render_status_bar(frame, app, outer[2]);
    render_key_hints(frame, app, outer[3]);
    // Last, so no panel is drawn over it.
    if let (Some(c), Some((x, y))) = (&app.completion, popup_anchor) {
        render_completion_popup(frame, c, x, y);
    }
}

fn render_title_bar(frame: &mut Frame, area: Rect) {
    let title = Line::from(vec![
        Span::styled(
            " QueryWise ",
            Style::default().fg(Color::Black).bg(Color::Cyan).bold(),
        ),
        Span::styled(
            " AI-Powered Database Client ",
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    frame.render_widget(Paragraph::new(title).bg(Color::DarkGray), area);
}

/// Returns where the completion popup hangs from (column, input row), if the
/// query box has the cursor.
fn render_main(frame: &mut Frame, app: &App, area: Rect) -> Option<(u16, u16)> {
    let main_layout = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(30), Constraint::Min(0)])
        .split(area);

    render_schema_panel(frame, app, main_layout[0]);

    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(40),
            Constraint::Length(6),
            Constraint::Min(0),
        ])
        .split(main_layout[1]);

    let anchor = render_chat_panel(frame, app, right[0]);
    render_sql_panel(frame, app, right[1]);
    render_results_panel(frame, app, right[2]);
    anchor
}

fn render_schema_panel(frame: &mut Frame, app: &App, area: Rect) {
    let active = app.active_panel == Panel::Schema;
    let border = if active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let items: Vec<ListItem> = app
        .schema
        .tables
        .iter()
        .enumerate()
        .flat_map(|(i, t)| {
            let mut items = vec![];
            let ts = if i == app.selected_table {
                Style::default().fg(Color::Cyan).bold()
            } else {
                Style::default().fg(Color::White)
            };
            items.push(ListItem::new(Line::from(vec![
                Span::styled(" ", Style::default()),
                Span::styled(app.schema.display_name(t), ts),
                Span::styled(
                    match (t.kind, t.row_count) {
                        (_, Some(n)) => format!(" (~{n})"),
                        (crate::db::TableKind::View, None) => " (view)".to_string(),
                        (_, None) => String::new(),
                    },
                    Style::default().fg(Color::DarkGray),
                ),
            ])));
            if i == app.selected_table {
                // Hidden columns of a virtual table are not columns to show.
                for col in t.columns.iter().filter(|c| !c.hidden) {
                    let tc = if col.is_primary_key {
                        Color::Yellow
                    } else {
                        Color::DarkGray
                    };
                    let pk = if col.is_primary_key {
                        " PK"
                    } else if col.generated {
                        " (generated)"
                    } else {
                        ""
                    };
                    items.push(ListItem::new(Line::from(vec![
                        Span::styled("   ", Style::default()),
                        Span::styled(&col.name, Style::default().fg(Color::Gray)),
                        Span::styled(format!(" {}{}", col.data_type, pk), Style::default().fg(tc)),
                    ])));
                }
            }
            items
        })
        .collect();
    let mut items = items;
    if let Some(notice) = app.schema.notice() {
        items.push(ListItem::new(Line::from(Span::styled(
            format!(" ! {notice}"),
            Style::default().fg(Color::Yellow),
        ))));
        if let Some(e) = app.schema.error_line() {
            items.push(ListItem::new(Line::from(Span::styled(
                format!("   {e}"),
                Style::default().fg(Color::Yellow),
            ))));
        }
    }

    frame.render_widget(
        List::new(items).block(
            Block::default()
                .title(" Schema [F1] ")
                .borders(Borders::ALL)
                .border_style(border),
        ),
        area,
    );
}

fn render_chat_panel(frame: &mut Frame, app: &App, area: Rect) -> Option<(u16, u16)> {
    let active = app.active_panel == Panel::AiChat;
    let border = if active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    // The box grows with the text up to MAX_INPUT_LINES, plus the border.
    let input_lines = app.query_input.line_count().min(MAX_INPUT_LINES);
    let input_height = (input_lines as u16 + 2).min(area.height.saturating_sub(3).max(3));
    let view = app
        .query_input
        .view(input_height.saturating_sub(2).max(1) as usize);

    let inner = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(input_height)])
        .split(area);

    let messages: Vec<ListItem> = app
        .chat_messages
        .iter()
        .map(|m| {
            let line = match m.role.as_str() {
                "user" => {
                    // The box can hold several lines; show each on its own row.
                    let style = Style::default().fg(Color::White).bold();
                    let lines: Vec<Line> = m
                        .content
                        .split('\n')
                        .enumerate()
                        .map(|(i, l)| {
                            let prefix = if i == 0 { "> " } else { "  " };
                            Line::from(Span::styled(format!("{prefix}{l}"), style))
                        })
                        .collect();
                    return ListItem::new(Text::from(lines));
                }
                "sql" => {
                    let lines: Vec<Line> = m
                        .content
                        .split('\n')
                        .enumerate()
                        .map(|(i, l)| {
                            highlight_sql_with_prefix(if i == 0 { " SQL: " } else { "      " }, l)
                        })
                        .collect();
                    return ListItem::new(Text::from(lines));
                }
                "result" => Line::from(Span::styled(
                    format!(" \u{2713} {}", m.content),
                    Style::default().fg(Color::Cyan),
                )),
                "error" => Line::from(Span::styled(
                    format!(" ERR: {}", m.content),
                    Style::default().fg(Color::Red),
                )),
                "info" => {
                    // Info messages (plans, bookmark lists, explanations) can span
                    // several lines; a single Line would not break on '\n'.
                    let style = Style::default().fg(Color::Yellow);
                    let lines: Vec<Line> = m
                        .content
                        .lines()
                        .enumerate()
                        .map(|(i, l)| {
                            let prefix = if i == 0 { " \u{2139} " } else { "   " };
                            Line::from(Span::styled(format!("{}{}", prefix, l), style))
                        })
                        .collect();
                    return ListItem::new(Text::from(lines));
                }
                _ => Line::from(Span::styled(format!(" {}", m.content), Style::default())),
            };
            ListItem::new(line)
        })
        .collect();

    frame.render_widget(
        List::new(messages).block(
            Block::default()
                .title(" AI Chat [F2] ")
                .borders(Borders::ALL)
                .border_style(border),
        ),
        inner[0],
    );

    // Input title changes when navigating history
    let search_title;
    let input_title = if let Some(hs) = &app.history_search {
        let found = !app.query_history.matching_inputs(&hs.query).is_empty();
        search_title = format!(
            " (reverse-search){}: {}  [Ctrl+R older, Enter accept, Esc cancel] ",
            if found || hs.query.is_empty() {
                ""
            } else {
                " (no match)"
            },
            hs.query
        );
        search_title.as_str()
    } else if app.query_history.is_navigating() {
        " History (\u{2191}\u{2193} navigate, Enter to run) "
    } else {
        " Ask a question, enter SQL, or :explain "
    };

    let input_border = if active {
        if app.history_search.is_some() || app.query_history.is_navigating() {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::Green)
        }
    } else {
        Style::default().fg(Color::DarkGray)
    };

    frame.render_widget(
        Paragraph::new(view.lines.join("\n"))
            .block(
                Block::default()
                    .title(input_title)
                    .borders(Borders::ALL)
                    .border_style(input_border),
            )
            .style(Style::default().fg(Color::White)),
        inner[1],
    );

    if !active {
        return None;
    }
    if let Some(hs) = &app.history_search {
        // The typed search text lives in the title, so the cursor goes there.
        // Title is " (reverse-search)[ (no match)]: <query>  [hints] ".
        let prefix = input_title
            .find(": ")
            .map_or(0, |i| input_title[..i + 2].width());
        let x = cursor_x(prefix + hs.query.width(), inner[1].width);
        frame.set_cursor_position((inner[1].x + 1 + x, inner[1].y));
        return None;
    }
    let x = cursor_x(view.cursor_col, inner[1].width);
    let line_y = inner[1].y + view.cursor_row as u16 + 1;
    frame.set_cursor_position((inner[1].x + x + 1, line_y));
    let word =
        crate::ui::components::autocomplete::word_before_cursor(app.query_input.before_cursor());
    let frag = crate::ui::components::autocomplete::fragment(word);
    Some((
        (inner[1].x + x + 1).saturating_sub(frag.width() as u16),
        line_y,
    ))
}

/// Cursor column inside a box `width` cells wide, kept off the border. Clamps
/// before narrowing, so a very long line cannot wrap around u16.
fn cursor_x(col: usize, width: u16) -> u16 {
    col.min(usize::from(width.saturating_sub(3))) as u16
}

/// The completion list for the cursor line at screen row `line_y`, starting
/// at column `x`, kept inside the frame. It sits one row clear of the cursor
/// line (on a one-line box, that is just outside the border).
fn render_completion_popup(frame: &mut Frame, c: &crate::app::Completion, x: u16, line_y: u16) {
    let area = frame.area();
    let rows = c.items.len().min(8);
    let height = rows as u16 + 2;
    let widest = c.items.iter().map(|i| i.width()).max().unwrap_or(0) as u16;
    let width = (widest + 4).min(area.width);
    let x = x.min(area.right().saturating_sub(width)).max(area.x);
    // Above the cursor line when it fits, else below it.
    let y = if line_y >= area.y + 1 + height {
        line_y - 1 - height
    } else {
        (line_y + 2)
            .min(area.bottom().saturating_sub(height))
            .max(area.y)
    };
    let popup = Rect::new(x, y, width, height.min(area.height));
    // Keep the chosen row in view.
    let first = (c.selected + 1).saturating_sub(rows);
    let items: Vec<ListItem> = c
        .items
        .iter()
        .skip(first)
        .take(rows)
        .enumerate()
        .map(|(i, name)| {
            let style = if first + i == c.selected {
                Style::default().fg(Color::Black).bg(Color::Cyan)
            } else {
                Style::default().fg(Color::White)
            };
            ListItem::new(format!(" {name} ")).style(style)
        })
        .collect();
    frame.render_widget(Clear, popup);
    frame.render_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        popup,
    );
}

fn render_sql_panel(frame: &mut Frame, app: &App, area: Rect) {
    let active = app.active_panel == Panel::SqlPreview;
    let border = if active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let sql_content = if app.generated_sql.is_empty() {
        Text::from(Line::from(Span::styled(
            "No query generated yet",
            Style::default().fg(Color::DarkGray),
        )))
    } else {
        Text::from(
            app.generated_sql
                .split('\n')
                .map(highlight_sql)
                .collect::<Vec<_>>(),
        )
    };

    frame.render_widget(
        Paragraph::new(sql_content)
            .block(
                Block::default()
                    .title(" SQL [F3] ")
                    .borders(Borders::ALL)
                    .border_style(border),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_results_panel(frame: &mut Frame, app: &App, area: Rect) {
    let active = app.active_panel == Panel::Results;
    let border = if active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    if app.result_columns.is_empty() {
        frame.render_widget(
            Paragraph::new("Execute a query to see results")
                .block(
                    Block::default()
                        .title(" Results [F4] ")
                        .borders(Borders::ALL)
                        .border_style(border),
                )
                .style(Style::default().fg(Color::DarkGray)),
            area,
        );
        return;
    }

    let header = Row::new(
        app.result_columns
            .iter()
            .map(|h| Cell::from(h.as_str()).style(Style::default().fg(Color::Cyan).bold())),
    )
    .height(1)
    .bottom_margin(1);

    let widths: Vec<Constraint> = app
        .result_columns
        .iter()
        .map(|_| Constraint::Min(12))
        .collect();

    let rows: Vec<Row> = app
        .result_rows
        .iter()
        .skip(app.result_scroll)
        .take(area.height.saturating_sub(4) as usize)
        .map(|row| {
            Row::new(
                row.iter()
                    .map(|c| {
                        let s = if c == "NULL" {
                            Style::default().fg(Color::DarkGray).italic()
                        } else {
                            Style::default().fg(Color::White)
                        };
                        Cell::from(c.as_str()).style(s)
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect();

    let title = format!(
        " Results [F4] | {} ",
        if app.result_info.is_empty() {
            "No data"
        } else {
            &app.result_info
        }
    );

    frame.render_widget(
        Table::new(rows, &widths)
            .header(header)
            .block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(border),
            )
            .row_highlight_style(Style::default().bg(Color::DarkGray)),
        area,
    );
}

fn render_status_bar(frame: &mut Frame, app: &App, area: Rect) {
    let safe = if app.safe_mode() {
        Span::styled(" SAFE ", Style::default().fg(Color::Black).bg(Color::Green))
    } else {
        Span::styled(" UNSAFE ", Style::default().fg(Color::Black).bg(Color::Red))
    };

    let mask = if app.masks_off() {
        Span::styled(
            " MASK OFF ",
            Style::default().fg(Color::Black).bg(Color::Yellow),
        )
    } else if app.masks_active() {
        Span::styled(
            " MASKED ",
            Style::default().fg(Color::Black).bg(Color::Cyan),
        )
    } else {
        Span::styled("", Style::default())
    };

    let hist = if !app.query_history.is_empty() {
        Span::styled(
            format!(" {} queries ", app.query_history.len()),
            Style::default().fg(Color::DarkGray),
        )
    } else {
        Span::styled("", Style::default())
    };

    let status = Line::from(vec![
        safe,
        mask,
        Span::styled(
            format!(" {} ", app.status_line()),
            Style::default().fg(Color::Gray),
        ),
        hist,
    ]);
    frame.render_widget(Paragraph::new(status).bg(Color::DarkGray), area);
}

fn render_key_hints(frame: &mut Frame, app: &App, area: Rect) {
    let hints = if app.active_panel == Panel::Results {
        Line::from(vec![
            Span::styled(" Tab", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Switch ", Style::default().fg(Color::DarkGray)),
            Span::styled(" \u{2191}\u{2193}", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Scroll ", Style::default().fg(Color::DarkGray)),
            Span::styled(" Ctrl+E", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Export ", Style::default().fg(Color::DarkGray)),
            Span::styled(" Ctrl+S", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Safe ", Style::default().fg(Color::DarkGray)),
            Span::styled(" Ctrl+Q", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Quit ", Style::default().fg(Color::DarkGray)),
        ])
    } else {
        Line::from(vec![
            Span::styled(" Tab", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Switch ", Style::default().fg(Color::DarkGray)),
            Span::styled(" Enter", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Run ", Style::default().fg(Color::DarkGray)),
            Span::styled(" \u{2191}\u{2193}", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" History ", Style::default().fg(Color::DarkGray)),
            Span::styled(" Ctrl+S", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Safe ", Style::default().fg(Color::DarkGray)),
            Span::styled(" Ctrl+U", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Masks ", Style::default().fg(Color::DarkGray)),
            Span::styled(" Ctrl+L", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Clear ", Style::default().fg(Color::DarkGray)),
            Span::styled(" Ctrl+Q", Style::default().fg(Color::Cyan).bold()),
            Span::styled(" Quit ", Style::default().fg(Color::DarkGray)),
        ])
    };
    frame.render_widget(Paragraph::new(hints), area);
}

#[cfg(test)]
mod tests {
    #[test]
    fn cursor_x_clamps_before_narrowing() {
        assert_eq!(cursor_x(65541, 40), 37);
        assert_eq!(cursor_x(5, 40), 5);
        assert_eq!(cursor_x(10, 2), 0);
    }

    use super::*;
    use crate::app::ChatMessage;
    use ratatui::{backend::TestBackend, Terminal};

    #[tokio::test]
    async fn multi_line_text_is_shown_on_separate_rows() {
        let mut app = App::new("sqlite::memory:".to_string(), "none".to_string())
            .await
            .unwrap();
        let sql = "SELECT 1\n+ 1 AS n";
        for (role, content) in [("user", sql), ("sql", sql)] {
            app.chat_messages.push(ChatMessage {
                role: role.to_string(),
                content: content.to_string(),
            });
        }
        app.generated_sql = sql.to_string();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|f| render(f, &app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let rows: Vec<String> = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        let count = |needle: &str| rows.iter().filter(|r| r.contains(needle)).count();
        // Chat echo, chat SQL line and the SQL preview each show both lines
        // on rows of their own, never joined as "SELECT 1+ 1".
        assert_eq!(count("SELECT 1+"), 0, "{rows:#?}");
        assert_eq!(count("> SELECT 1"), 1, "{rows:#?}");
        assert_eq!(count("SQL: SELECT 1"), 1, "{rows:#?}");
        assert!(count("+ 1 AS n") >= 3, "{rows:#?}");
        assert!(
            rows.iter()
                .any(|r| r.contains("│SELECT 1") && !r.contains("+ 1")),
            "{rows:#?}"
        );
    }
}
