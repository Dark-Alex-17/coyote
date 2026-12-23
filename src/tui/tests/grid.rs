//! A drawn screen as a grid of one letter per cell naming the design token
//! of the cell's colour, so a snapshot pins colours as well as text.

use crate::render::RenderOptions;
use crate::tui::Renderer;
use crate::tui::theme::{Theme, Token};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

fn letter(token: Token) -> char {
    match token {
        Token::Base => 'b',
        Token::Raised => 'R',
        Token::Chrome => 'c',
        Token::Text => 't',
        Token::Faded => 'f',
        Token::Selection => 'S',
        Token::Accent => 'a',
        Token::Soft => 's',
        Token::Orange => 'o',
        Token::Green => 'g',
        Token::Red => 'r',
        Token::Rule => 'u',
        Token::Separator => 'p',
    }
}

/// One row of `buf` per line: a blank cell is a space, any other the
/// letter of the token whose colour its foreground is, or `?` for none.
/// The letter comes from the cell's foreground only, as the mockup grids
/// record it, so a background colour never shows (text on a raised or
/// selected row reads `t`).
pub(crate) fn token_grid(buf: &Buffer, theme: &Theme) -> String {
    let tokens = theme.tokens();
    let area = buf.area;
    (area.top()..area.bottom())
        .map(|y| {
            (area.left()..area.right())
                .map(|x| {
                    let cell = &buf[(x, y)];
                    if cell.symbol() == " " {
                        return ' ';
                    }
                    tokens
                        .iter()
                        .find(|(_, colour)| *colour == Some(cell.fg))
                        .map_or('?', |(token, _)| letter(*token))
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The theme whose tokens all have distinct colours, so a token grid
/// tells them apart.
pub(crate) fn dark_truecolor_theme() -> Theme {
    let options = RenderOptions {
        truecolor: true,
        ..RenderOptions::default()
    };
    let renderer = Renderer::new(options).expect("a plain renderer");
    Theme::new(renderer.markdown_render(), false, false)
}

#[test]
fn each_cell_names_the_token_of_its_foreground() {
    let theme = dark_truecolor_theme();
    let tokens = theme.tokens();
    let mut buf = Buffer::empty(Rect::new(0, 0, 13, 2));
    for (x, (_, colour)) in (0..).zip(tokens) {
        let colour = colour.expect("every token has a colour");
        buf.set_string(x, 0, "x", Style::new().fg(colour));
    }
    buf.set_string(1, 1, "x", Style::new().fg(Color::Magenta));
    let raised = theme.surface_raised.bg.expect("a raised background");
    let selection = theme.selection.bg.expect("a selection background");
    buf.set_string(2, 1, "x", Style::new().bg(raised));
    buf.set_string(3, 1, "x", Style::new().bg(selection));
    assert_eq!(token_grid(&buf, &theme), "bRctfSasogrup\n ?tt         ");
}

#[test]
fn the_dark_truecolor_tokens_have_distinct_colours() {
    let colours = dark_truecolor_theme().tokens().map(|(_, colour)| colour);
    assert!(colours.iter().all(Option::is_some), "{colours:?}");
    for (i, colour) in colours.iter().enumerate() {
        assert!(!colours[i + 1..].contains(colour), "{colours:?}");
    }
}
