//! The legend of the marks the area draws, held as data and checked against
//! the marks and colours the area's rows are drawn with.

use super::super::glyphs;
use super::super::tree::Segment;
use super::super::view::{MessageKind, Presence, RequestKind, SentKind};
use super::super::views::VIEWS;
use super::super::{STRIP, fixtures, tabs, tone_style, tree};
use crate::tui::tests::grid::dark_truecolor_theme;
use crate::tui::theme::Token;
use std::collections::HashSet;

/// One legend row: the mark, the name it is explained under, and the
/// design token it is drawn in.
struct Entry {
    glyph: &'static str,
    name: &'static str,
    token: Token,
}

const LEGEND: [Entry; 20] = [
    Entry {
        glyph: "ME",
        name: "Me",
        token: Token::Accent,
    },
    Entry {
        glyph: "TRUSTED",
        name: "Trusted",
        token: Token::Green,
    },
    Entry {
        glyph: "KNOWN",
        name: "Known",
        token: Token::Soft,
    },
    Entry {
        glyph: "UNTRUSTED",
        name: "Untrusted",
        token: Token::Faded,
    },
    Entry {
        glyph: "BLOCKED",
        name: "Blocked",
        token: Token::Red,
    },
    Entry {
        glyph: "●", // debris-exempt: the glyph is drawn
        name: "New to you",
        token: Token::Orange,
    },
    Entry {
        glyph: "◌", // debris-exempt: the glyph is drawn
        name: "Assistant hasn't read it",
        token: Token::Faded,
    },
    Entry {
        glyph: "★", // debris-exempt: the glyph is drawn
        name: "Pinned",
        token: Token::Orange,
    },
    Entry {
        glyph: "●", // debris-exempt: the glyph is drawn
        name: "Online",
        token: Token::Green,
    },
    Entry {
        glyph: "◐", // debris-exempt: the glyph is drawn
        name: "Quiet",
        token: Token::Soft,
    },
    Entry {
        glyph: "○", // debris-exempt: the glyph is drawn
        name: "Left",
        token: Token::Faded,
    },
    Entry {
        glyph: "✉", // debris-exempt: the glyph is drawn
        name: "Message",
        token: Token::Accent,
    },
    Entry {
        glyph: "?",
        name: "Question",
        token: Token::Accent,
    },
    Entry {
        glyph: "»", // debris-exempt: the glyph is drawn
        name: "Broadcast",
        token: Token::Accent,
    },
    Entry {
        glyph: "↩", // debris-exempt: the glyph is drawn
        name: "Reply",
        token: Token::Accent,
    },
    Entry {
        glyph: "?",
        name: "Envoy needs you",
        token: Token::Orange,
    },
    Entry {
        glyph: "⚑", // debris-exempt: the glyph is drawn
        name: "Contact request",
        token: Token::Orange,
    },
    Entry {
        glyph: "▣", // debris-exempt: the glyph is drawn
        name: "File request",
        token: Token::Orange,
    },
    Entry {
        glyph: "✉", // debris-exempt: the glyph is drawn
        name: "Sent",
        token: Token::Accent,
    },
    Entry {
        glyph: "▫", // debris-exempt: the glyph is drawn
        name: "File",
        token: Token::Accent,
    },
];

fn entry(name: &str) -> &'static Entry {
    LEGEND
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("the legend has no {name}"))
}

/// Every piece of every row of every tab and view, on a view where each
/// mark has a row to sit on: a pinned card and downloaded files besides the
/// fixtures' people, messages and requests.
fn drawn_segments() -> Vec<Segment> {
    let view = fixtures::view_with(|view| {
        view.pinned = vec![fixtures::session_id("ephemeris")];
        fixtures::with_downloads(view);
    });
    let views = VIEWS.iter().flat_map(|views| views.iter());
    let mut segments = Vec::new();
    for (_, tab) in STRIP.iter().chain(views) {
        let tree = tree::build(&view, tabs::spec(*tab), fixtures::now());
        for row in tree.visible(&HashSet::new()) {
            segments.extend(row.segments(false));
            segments.extend(row.tag.iter().cloned());
        }
    }
    segments
}

#[test]
fn each_legend_mark_is_drawn_in_its_token() {
    let theme = dark_truecolor_theme();
    let tokens = theme.tokens();
    let segments = drawn_segments();
    for entry in &LEGEND {
        let (_, colour) = tokens
            .iter()
            .find(|(token, _)| *token == entry.token)
            .expect("every token has a colour");
        let drawn = segments
            .iter()
            .any(|(text, tone)| text == entry.glyph && tone_style(*tone, &theme).fg == *colour);
        assert!(
            drawn,
            "{}: no row draws {} in {:?}",
            entry.name, entry.glyph, entry.token
        );
    }
}

#[test]
fn the_legend_marks_are_the_ones_the_glyph_table_holds() {
    let question = RequestKind::Question {
        text: String::new(),
        envoy_question: String::new(),
    };
    let contact = RequestKind::Contact { intro: None };
    let files = RequestKind::Files {
        paths: Vec::new(),
        reason: String::new(),
    };
    for (name, drawn) in [
        ("New to you", glyphs::NEW),
        ("Assistant hasn't read it", glyphs::MODEL_UNREAD),
        ("Online", glyphs::presence(Presence::Online)),
        ("Quiet", glyphs::presence(Presence::Quiet)),
        ("Left", glyphs::presence(Presence::Left)),
        ("Message", glyphs::received(MessageKind::Message)),
        ("Question", glyphs::received(MessageKind::Question)),
        ("Broadcast", glyphs::received(MessageKind::Bulletin)),
        ("Reply", glyphs::received(MessageKind::Reply)),
        ("Envoy needs you", glyphs::request(&question)),
        ("Contact request", glyphs::request(&contact)),
        ("File request", glyphs::request(&files)),
        ("Sent", glyphs::sent(SentKind::Message)),
    ] {
        assert_eq!(entry(name).glyph, drawn, "{name}");
    }
}
