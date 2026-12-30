//! The views a tab shows one of, and the keys that switch among a tab's
//! views or its filters: `v` steps to the next and a digit picks one.

use super::{State, Tab};
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;

/// The views of the Inbox tab and of the Files tab, in the order `v` steps
/// through them and their digits number them.
pub(super) const VIEWS: [&[(&str, Tab)]; 2] = [
    &[
        ("Received", Tab::Inbox),
        ("Sent", Tab::Sent),
        ("Steers", Tab::Steers),
    ],
    &[
        ("Their files", Tab::Files),
        ("Downloaded", Tab::Downloaded),
        ("My shares", Tab::Shares),
    ],
];

/// What a switching key shows: another view of the tab, or another of its
/// filters by index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pick {
    Tab(Tab),
    Filter(usize),
}

impl Tab {
    /// The views of the tab this is one view of; `None` for a tab of one view.
    pub(super) fn views(self) -> Option<&'static [(&'static str, Tab)]> {
        VIEWS
            .into_iter()
            .find(|views| views.iter().any(|(_, tab)| *tab == self))
    }
}

impl State {
    /// What `c` switches to on a tab of views or filters: `v` the next, a
    /// digit the one it numbers. `v` switches under the menu and the reading
    /// pane as well; a digit only while the list has the keys, so it never
    /// takes a key from either.
    pub(super) fn pick_view(&self, c: char) -> Option<Pick> {
        let views = self.tab.views();
        let (count, at) = match views {
            Some(views) => (
                views.len(),
                views.iter().position(|(_, tab)| *tab == self.tab)?,
            ),
            None => (self.filters().len(), self.filter),
        };
        if count < 2 {
            return None;
        }
        let to = match c {
            'v' => (at + 1) % count,
            _ if self.menu_open() || self.hub.borrow().detail_open() => return None,
            _ => usize::try_from(c.to_digit(10)?.checked_sub(1)?)
                .ok()
                .filter(|&to| to < count)?,
        };
        Some(match views {
            Some(views) => Pick::Tab(views[to].1),
            None => Pick::Filter(to),
        })
    }
}

/// The keys that switch among `count` views or filters, as the hint row
/// names them.
pub(super) fn switch_hint(count: usize) -> String {
    format!("v/1-{count}")
}

/// Draws `views` on the top row of `header`, over the list, the one
/// `shown` in the accent and the switching keys at the right edge.
pub(super) fn draw_views(
    header: Rect,
    buf: &mut Buffer,
    views: &[(&str, Tab)],
    shown: Tab,
    theme: &Theme,
) {
    let mut x = header.x + 2;
    for &(label, tab) in views {
        let style = if tab == shown {
            theme.your_turn.add_modifier(Modifier::BOLD)
        } else {
            theme.faded
        };
        let room = usize::from(header.right().saturating_sub(x));
        x = buf.set_stringn(x, header.y, label, room, style).0 + 3;
    }
    draw_switch_hint(header, buf, x, views.len(), theme);
}

/// Draws the keys that switch among `count` views or filters at the right
/// edge of `header`'s top row, when they fit from column `from` on.
pub(super) fn draw_switch_hint(
    header: Rect,
    buf: &mut Buffer,
    from: u16,
    count: usize,
    theme: &Theme,
) {
    let hint = switch_hint(count);
    let width = u16::try_from(hint.len()).unwrap_or(u16::MAX);
    if let Some(x) = header.right().checked_sub(width)
        && x >= from
    {
        buf.set_string(x, header.y, hint, theme.faded);
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{CX, loaded};
    use super::super::{PopupKey, fixtures, tabs};
    use super::*;

    const TABS: [Tab; 9] = [
        Tab::Inbox,
        Tab::Sent,
        Tab::Requests,
        Tab::Contacts,
        Tab::Files,
        Tab::Downloaded,
        Tab::Shares,
        Tab::Me,
        Tab::Steers,
    ];

    /// The view, else the filter, the area shows.
    fn shown(state: &State) -> Pick {
        match state.tab.views() {
            Some(_) => Pick::Tab(state.tab),
            None => Pick::Filter(state.filter),
        }
    }

    fn digit(n: usize) -> char {
        char::from_digit(u32::try_from(n).unwrap(), 10).unwrap()
    }

    #[test]
    fn v_steps_through_the_views_or_filters_and_each_digit_picks_its_own() {
        // The last element is the view the menu is opened over, which must
        // have actions to list: Steers and Their files have none.
        let cases = [
            (
                Tab::Inbox,
                vec![
                    Pick::Tab(Tab::Inbox),
                    Pick::Tab(Tab::Sent),
                    Pick::Tab(Tab::Steers),
                ],
                0,
            ),
            (Tab::Requests, (0..4).map(Pick::Filter).collect(), 3),
            (
                Tab::Files,
                vec![
                    Pick::Tab(Tab::Files),
                    Pick::Tab(Tab::Downloaded),
                    Pick::Tab(Tab::Shares),
                ],
                2,
            ),
        ];
        for (tab, picks, menu_on) in cases {
            let mut state = loaded(fixtures::view());
            state.show_tab(tab, &CX);
            for step in 1..=picks.len() {
                state.on_key(PopupKey::Act('v'), &CX);
                assert_eq!(shown(&state), picks[step % picks.len()], "{tab:?} v {step}");
            }
            for (at, pick) in picks.iter().enumerate().rev() {
                state.on_key(PopupKey::Act(digit(at + 1)), &CX);
                assert_eq!(shown(&state), *pick, "{tab:?} {}", at + 1);
            }
            state.on_key(PopupKey::Act(digit(picks.len() + 1)), &CX);
            assert_eq!(shown(&state), picks[0], "{tab:?}: a digit past the last");
            state.on_key(PopupKey::Act(digit(menu_on + 1)), &CX);
            state.on_key(PopupKey::Space, &CX);
            assert!(state.menu_open(), "{tab:?}");
            state.on_key(PopupKey::Act(digit((menu_on + 1) % picks.len() + 1)), &CX);
            assert_eq!(
                shown(&state),
                picks[menu_on],
                "{tab:?}: a digit under the menu"
            );
            state.on_key(PopupKey::Act('v'), &CX);
            assert_eq!(
                shown(&state),
                picks[(menu_on + 1) % picks.len()],
                "{tab:?}: v under the menu"
            );
            assert!(state.menu, "{tab:?}");
        }
    }

    #[test]
    fn a_menu_left_open_over_a_view_without_actions_leaves_the_list_its_keys() {
        let mut state = loaded(fixtures::view());
        state.show_tab(Tab::Shares, &CX);
        state.on_key(PopupKey::Space, &CX);
        assert!(state.menu_open());
        state.on_key(PopupKey::Act('v'), &CX);
        assert_eq!(state.tab, Tab::Files);
        assert!(state.actions.is_empty());
        assert!(!state.menu_open());
        for key in [PopupKey::Down, PopupKey::Up, PopupKey::Enter, PopupKey::Esc] {
            assert!(state.menu_key(key, &CX).is_none(), "{key:?}");
        }
        state.on_key(PopupKey::Act('3'), &CX);
        assert_eq!(
            state.tab,
            Tab::Shares,
            "a digit under a menu that is not up"
        );
        assert!(state.menu_open(), "back on a view with actions");
    }

    #[test]
    fn no_tab_of_views_or_filters_gives_their_keys_to_an_action() {
        for tab in TABS {
            let spec = tabs::spec(tab);
            let views = tab.views().map_or(0, <[_]>::len);
            assert!(
                views == 0 || spec.filters.is_empty(),
                "{tab:?} has views and filters"
            );
            let count = views.max(spec.filters.len());
            assert!(count <= 9, "{tab:?}: a digit for each");
            if count < 2 {
                continue;
            }
            for action in (spec.actions)() {
                let switches = action.key == "v" || action.key.chars().all(|c| c.is_ascii_digit());
                assert!(!switches, "{tab:?}: {} switches the view", action.key);
            }
        }
    }
}
