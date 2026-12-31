use crossterm::style::{style, Color::AnsiValue, Stylize};
use std::sync::LazyLock;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
pub(super) enum Tone {
    Normal,
    Question,
    Reply,
    Accent,
    Brand,
    Success,
    Star,
    Muted,
    Title,
    Heading,
    Selected,
}

// Keep the terminal's foreground and background for the text people read
// longest. Only the input, user turns and current selection get a surface.
enum Palette {
    Plain,
    Ansi,
    Dark,
    Light,
}

static PALETTE: LazyLock<Palette> = LazyLock::new(|| {
    let term = std::env::var("TERM").unwrap_or_default();
    if std::env::var_os("NO_COLOR").is_some() || term == "dumb" {
        return Palette::Plain;
    }
    if !(term.contains("256color")
        || term.ends_with("-direct")
        || matches!(
            std::env::var("COLORTERM").as_deref(),
            Ok("truecolor" | "24bit")
        )
        || std::env::var_os("WT_SESSION").is_some())
    {
        return Palette::Ansi;
    }
    let background = std::env::var("COLORFGBG").unwrap_or_default();
    match background
        .rsplit(';')
        .next()
        .and_then(|n| n.parse::<u8>().ok())
    {
        Some(7 | 15 | 231 | 250..=255) => Palette::Light,
        _ => Palette::Dark,
    }
});

pub(super) fn paint(tone: Tone, value: impl std::fmt::Display) -> String {
    if matches!(*PALETTE, Palette::Plain) || matches!(tone, Tone::Normal) {
        return value.to_string();
    }
    let text = style(value);
    let (accent, brand, success, note, muted) = match *PALETTE {
        Palette::Dark => (110, 147, 114, 222, 248),
        Palette::Light => (24, 61, 28, 130, 240),
        _ => {
            return match tone {
                Tone::Accent => text.cyan(),
                Tone::Brand => text.cyan().bold(),
                Tone::Success => text.green(),
                Tone::Star => text.yellow(),
                Tone::Muted => text.dim(),
                Tone::Title | Tone::Heading => text.bold(),
                Tone::Selected => text.bold().underlined(),
                Tone::Normal | Tone::Question | Tone::Reply => text,
            }
            .to_string()
        }
    };
    match tone {
        Tone::Normal | Tone::Question | Tone::Reply => text,
        Tone::Accent => text.with(AnsiValue(accent)),
        Tone::Brand => text.with(AnsiValue(brand)).bold(),
        Tone::Success => text.with(AnsiValue(success)),
        Tone::Star => text.with(AnsiValue(note)),
        Tone::Muted => text.with(AnsiValue(muted)),
        Tone::Title => text.bold(),
        Tone::Heading => text.with(AnsiValue(accent)).bold(),
        Tone::Selected => match *PALETTE {
            Palette::Light => text.with(AnsiValue(24)).on(AnsiValue(254)).bold(),
            _ => text.with(AnsiValue(159)).on(AnsiValue(237)).bold(),
        },
    }
    .to_string()
}

pub(super) fn selected(text: &str) -> String {
    paint(Tone::Selected, text)
}

pub(super) fn surface(text: &str) -> String {
    match *PALETTE {
        Palette::Dark => style(text)
            .with(AnsiValue(255))
            .on(AnsiValue(236))
            .to_string(),
        Palette::Light => style(text)
            .with(AnsiValue(234))
            .on(AnsiValue(254))
            .to_string(),
        _ => text.to_owned(),
    }
}

pub(super) fn composer(label: &str, input: &str, width: usize, placeholder: bool) -> String {
    let (label, room) = clip_with_room(label, width);
    let (input, pad) = clip_with_room(input, room);
    let (bg, marker, fg) = match *PALETTE {
        Palette::Dark => (237, 159, if placeholder { 251 } else { 255 }),
        Palette::Light => (254, 24, if placeholder { 240 } else { 232 }),
        _ => {
            return paint(Tone::Brand, label)
                + &paint(
                    if placeholder {
                        Tone::Muted
                    } else {
                        Tone::Normal
                    },
                    input,
                )
        }
    };
    format!(
        "{}{}",
        style(label)
            .with(AnsiValue(marker))
            .on(AnsiValue(bg))
            .bold(),
        style(input + &" ".repeat(pad))
            .with(AnsiValue(fg))
            .on(AnsiValue(bg))
    )
}

pub(super) fn clip(value: &str, width: usize) -> String {
    clip_with_room(value, width).0
}

fn clip_with_room(value: &str, width: usize) -> (String, usize) {
    let mut room = width;
    let mut text = String::new();
    // Keep the last complete prefix that still has space for an ellipsis.
    let mut prefix = (0, room);
    for g in value
        .graphemes(true)
        .filter(|g| !g.starts_with(char::is_control))
    {
        let Some(left) = room.checked_sub(g.width()) else {
            if width > 0 {
                text.truncate(prefix.0);
                text.push('…');
                room = prefix.1 - 1;
            }
            break;
        };
        room = left;
        text.push_str(g);
        if room > 0 {
            prefix = (text.len(), room);
        }
    }
    (text, room)
}
