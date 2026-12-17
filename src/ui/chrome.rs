use ratatui::{
    Frame,
    layout::{Alignment, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::app::{App, NicknameEditor};

pub(super) fn panel() -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().dark_gray())
}

pub(super) fn ellipsize(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut left = width - 1;
    let mut short = String::new();
    for grapheme in text.graphemes(true) {
        let Some(rest) = left.checked_sub(grapheme.width()) else {
            break;
        };
        short.push_str(grapheme);
        left = rest;
    }
    short.push('…');
    short
}

pub(super) fn conversation(app: &App, width: u16) -> Block<'static> {
    let selected = app.selected_channel();
    let selected_id = app.selected_channel_id();
    let unread = app
        .channels()
        .iter()
        .filter(|c| Some(c.id) != selected_id && c.unread_messages > 0)
        .count();
    let mut space = width.saturating_sub(4) as usize;
    let mut block = panel();
    if unread > 0 {
        let label = if space >= 28 {
            format!(" ● {unread} unread ")
        } else {
            format!(" ● {unread} ")
        };
        if space >= label.width() + 5 {
            space -= label.width() + 1;
            block = block.title(Line::from(label.light_cyan().bold()).right_aligned());
        }
    }
    let mut title = match selected {
        None => "Gurk".to_owned(),
        Some(c) if c.user_id() == Some(app.user_id) => "Note to self".to_owned(),
        Some(c) => strip_ansi_escapes::strip_str(app.channel_name(c).as_ref()),
    };
    let mut spans = vec![];
    if let Some(c) = selected {
        let status = if c.is_writing() {
            " · typing…"
        } else if c.muted {
            " · muted"
        } else {
            ""
        };
        if title.width() + status.width() <= space {
            spans.push(Span::raw(status).italic().gray());
        }
    }
    title = ellipsize(&title, space);
    spans.insert(0, Span::raw(format!(" {title}")).light_cyan().bold());
    spans.push(Span::raw(" "));
    block.title(Line::from(spans))
}

pub(super) fn draw_nickname(f: &mut Frame, editor: &NicknameEditor) {
    let screen = f.area();
    let width = screen.width.min(56);
    let height = screen.height.min(6);
    let area = Rect::new(
        screen.x + (screen.width - width) / 2,
        screen.y + (screen.height - height) / 2,
        width,
        height,
    );
    f.render_widget(Clear, area);
    let frame = panel().title(" Local nickname ".light_cyan().bold());
    let inner = frame.inner(area);
    f.render_widget(frame, area);
    if inner.width < 3 || inner.height < 1 {
        return;
    }
    let row = |y| Rect::new(inner.x + 1, y, inner.width - 2, 1);
    let field_y = if inner.height >= 3 {
        f.render_widget(
            Line::from(ellipsize(&editor.contact, (inner.width - 2) as usize)).gray(),
            row(inner.y),
        );
        inner.y + 1
    } else {
        inner.y
    };
    let field = row(field_y);
    let input = &editor.input;
    let cursor = input.data[..input.cursor.idx].width();
    let scroll = cursor.saturating_sub(field.width as usize - 1);
    let text = if input.is_empty() {
        Line::from("Default name").dark_gray().italic()
    } else {
        Line::from(input.data.as_str()).bold()
    };
    f.render_widget(Paragraph::new(text).scroll((0, scroll as u16)), field);
    if inner.bottom() > field_y + 1 {
        let hint = match editor.error {
            Some(error) => Line::from(error).light_red(),
            None => Line::from("Enter save · Esc cancel · Clear to reset").gray(),
        };
        f.render_widget(hint.alignment(Alignment::Center), row(inner.bottom() - 1));
    }
    f.set_cursor_position((field.x + (cursor - scroll) as u16, field_y));
}

#[cfg(test)]
mod tests {
    use crate::{app::tests::test_app, ui::draw};
    use ratatui::{Terminal, backend::TestBackend};
    use uuid::Uuid;

    #[tokio::test(flavor = "multi_thread")]
    async fn header_shows_alias_and_other_unread_chats() {
        let (mut app, _, _) = test_app().await;
        let mut other = app.channels()[0].clone();
        let id = other.user_id().unwrap();
        app.config
            .aliases
            .insert(id.to_string(), String::from("Rich").try_into().unwrap());
        other.id = Uuid::new_v4().into();
        other.unread_messages = 8;
        app.store_channel(other);
        for width in [64, 20, 8] {
            let mut terminal = Terminal::new(TestBackend::new(width, 12)).unwrap();
            terminal.draw(|f| draw(f, &mut app)).unwrap();
            let rows: Vec<String> = terminal
                .backend()
                .buffer()
                .content
                .chunks(width as usize)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect())
                .collect();
            assert!(rows.iter().any(|row| row.contains("First")), "{rows:?}");
            assert!(rows[0].contains("Rich"));
            if width == 64 {
                assert!(rows[0].contains("1 unread"));
            }
            if width == 20 {
                assert!(rows[0].contains("● 1"));
            }
        }
    }
}
