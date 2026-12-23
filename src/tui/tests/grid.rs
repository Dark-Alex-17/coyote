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

#[test]
fn each_cell_names_the_token_of_its_colour() {
    let options = RenderOptions {
        truecolor: true,
        ..RenderOptions::default()
    };
    let renderer = Renderer::new(options).expect("a plain renderer");
    let theme = Theme::new(renderer.markdown_render(), false, false);
    let mut buf = Buffer::empty(Rect::new(0, 0, 4, 2));
    buf.set_string(0, 0, "ab", theme.your_turn);
    buf.set_string(3, 0, "c", theme.thread_running);
    buf.set_string(0, 1, "d", Style::new().fg(Color::Magenta));
    buf.set_string(1, 1, "x", Style::new());
    buf.set_string(2, 1, "e", theme.faded);
    assert_eq!(token_grid(&buf, &theme), "aa o\n?tf ");
}
