//! The tree of people, their sessions and their items that the tabs share.

use super::Tab;
use super::glyphs;
use super::view::{
    MeshView, MessageId, Presence, RequestKey, RequestKind, SentState, Session, SessionId,
    Standing, UserId,
};
use crate::tui::fold::FoldTree;
use std::collections::HashSet;
use std::time::SystemTime;

const STANDINGS: [Standing; 5] = [
    Standing::Me,
    Standing::Trusted,
    Standing::Known,
    Standing::Untrusted,
    Standing::Blocked,
];
/// The note on a session of the user's other than this one.
const OTHER_SESSION: &str = "your other session";

/// What a row of the tree stands for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum RowKey {
    Group(Standing),
    /// A person under one standing; one whose sessions sit at several
    /// standings has a row under each.
    User {
        standing: Standing,
        id: UserId,
    },
    Session(SessionId),
    Received(MessageId),
    Request(RequestKey),
    Sent(MessageId),
}

/// How a piece of a row is coloured; the area maps each onto the theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tone {
    Standing(Standing),
    Presence(Presence),
    Text,
    /// A person's or a session's name.
    Name,
    Faded,
    /// The mark of an item the user has not read.
    New,
    /// The mark of an item's kind.
    Kind,
    /// Waiting on the user's answer.
    Attention,
    /// Something the user's envoy did.
    Envoy,
}

/// A piece of a row's text and how it is coloured.
pub(super) type Segment = (String, Tone);

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Row {
    pub(super) key: RowKey,
    depth: usize,
    descendants: usize,
    /// What the filter matches and the selection follows; no two rows share it.
    pub(super) label: String,
    /// The marks before the text: presence, or new and kind.
    lead: Vec<Segment>,
    pub(super) text: String,
    tone: Tone,
    /// Faded words after the text: a short id, a group's count, or what
    /// marks one of the user's own other sessions.
    note: String,
    /// The text at the row's right edge.
    pub(super) tag: Vec<Segment>,
}

impl Row {
    /// The row's pieces indented to its depth behind its fold mark. An item
    /// never folds, so it has no fold mark and its new mark takes that place.
    pub(super) fn segments(&self, folded: bool) -> Vec<Segment> {
        let fold = match (self.descendants, folded) {
            (0, _) => " ",
            (_, false) => glyphs::OPEN,
            (_, true) => glyphs::FOLDED,
        };
        let fold_tone = match self.key {
            RowKey::Group(_) => self.tone,
            _ => Tone::Faded,
        };
        let item = matches!(
            self.key,
            RowKey::Received(_) | RowKey::Request(_) | RowKey::Sent(_)
        );
        let mut parts = Vec::new();
        if !item {
            parts.push((fold.to_string(), fold_tone));
        }
        parts.extend(self.lead.iter().cloned());
        parts.push((self.text.clone(), self.tone));
        if !self.note.is_empty() {
            parts.push((self.note.clone(), Tone::Faded));
        }
        let mut segments = vec![("  ".repeat(self.depth), Tone::Text)];
        segments.extend(spaced(parts));
        while segments
            .last()
            .is_some_and(|(text, _)| text.trim_end().is_empty())
        {
            segments.pop();
        }
        if let Some((text, _)) = segments.last_mut() {
            text.truncate(text.trim_end().len());
        }
        segments
    }

    #[cfg(test)]
    pub(super) fn line(&self, folded: bool) -> String {
        self.segments(folded)
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    }
}

/// `parts` with a blank between each two.
fn spaced(parts: Vec<Segment>) -> Vec<Segment> {
    let mut segments = Vec::new();
    for part in parts {
        if !segments.is_empty() {
            segments.push((" ".to_string(), Tone::Text));
        }
        segments.push(part);
    }
    segments
}

/// Every row in order, folded or not, so unfolding a row finds its first child.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Tree(Vec<Row>);

impl Tree {
    pub(super) fn position(&self, key: &RowKey) -> Option<usize> {
        self.0.iter().position(|row| row.key == *key)
    }

    pub(super) fn row(&self, at: usize) -> &Row {
        &self.0[at]
    }

    pub(super) fn has_children(&self, at: usize) -> bool {
        self.0[at].descendants > 0
    }

    /// The rows no folded row hides.
    pub(super) fn visible<'a>(
        &'a self,
        folds: &'a HashSet<RowKey>,
    ) -> impl Iterator<Item = &'a Row> + 'a {
        let mut skip_until = 0;
        self.0.iter().enumerate().filter_map(move |(at, row)| {
            if at < skip_until {
                return None;
            }
            if folds.contains(&row.key) {
                skip_until = at + 1 + row.descendants;
            }
            Some(row)
        })
    }
}

impl FoldTree for Tree {
    type At = usize;
    type Key = RowKey;

    fn fold_key(&self, at: usize) -> RowKey {
        self.0[at].key.clone()
    }

    /// The nearest earlier row with a smaller depth.
    fn parent(&self, at: usize) -> Option<usize> {
        let depth = self.0[at].depth;
        (0..at).rev().find(|&i| self.0[i].depth < depth)
    }

    fn first_child(&self, at: usize) -> Option<usize> {
        self.has_children(at).then_some(at + 1)
    }
}

/// One item a tab lists under the session it came from or went to.
struct Item {
    key: RowKey,
    session: SessionId,
    at: SystemTime,
    new: bool,
    glyph: &'static str,
    text: String,
    tone: Tone,
    tag: Option<(&'static str, Tone)>,
    model_unread: bool,
}

/// The tree `tab` shows of `view`, ages read against `now`. The Inbox, Sent and
/// Requests tabs list only the sessions with items; the others list every session.
pub(super) fn build(view: &MeshView, tab: Tab, now: SystemTime) -> Tree {
    let items = items_of(view, tab);
    let only_with_items = matches!(tab, Tab::Inbox | Tab::Sent | Tab::Requests);
    let mut rows = Vec::new();
    for standing in STANDINGS {
        let mut group = Vec::new();
        let mut count = 0;
        for person in &view.people {
            let sessions: Vec<(&Session, Vec<&Item>)> = person
                .sessions
                .iter()
                .filter(|session| session.standing == standing)
                .map(|session| (session, items_for(&items, &session.id)))
                .filter(|(_, items)| !only_with_items || !items.is_empty())
                .collect();
            if sessions.is_empty() {
                continue;
            }
            let session_depth = if standing == Standing::Me {
                1
            } else {
                group.push(plain_row(
                    RowKey::User {
                        standing,
                        id: person.id.clone(),
                    },
                    1,
                    printable(&person.name),
                    person.id.short().to_string(),
                    &format!("{} {}", person.id.as_str(), standing_label(standing)),
                ));
                2
            };
            for (session, items) in sessions {
                count += if only_with_items { items.len() } else { 1 };
                group.push(session_row(session, standing, session_depth, &items));
                group.extend(
                    items
                        .into_iter()
                        .map(|item| item_row(item, session_depth + 1, now)),
                );
            }
        }
        if group.is_empty() {
            continue;
        }
        rows.push(Row {
            tone: Tone::Standing(standing),
            ..plain_row(
                RowKey::Group(standing),
                0,
                standing_label(standing).to_string(),
                format!("({count})"),
                standing_label(standing),
            )
        });
        rows.extend(group);
    }
    count_descendants(&mut rows);
    Tree(rows)
}

fn standing_label(standing: Standing) -> &'static str {
    match standing {
        Standing::Me => "ME",
        Standing::Trusted => "TRUSTED",
        Standing::Known => "KNOWN",
        Standing::Untrusted => "UNTRUSTED",
        Standing::Blocked => "BLOCKED",
    }
}

fn plain_row(key: RowKey, depth: usize, text: String, note: String, id: &str) -> Row {
    let label = [text.as_str(), note.as_str(), id]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Row {
        label,
        key,
        depth,
        descendants: 0,
        lead: Vec::new(),
        text,
        tone: Tone::Name,
        note,
        tag: Vec::new(),
    }
}

fn session_row(session: &Session, standing: Standing, depth: usize, items: &[&Item]) -> Row {
    let note = match (standing, session.presence) {
        (Standing::Me, Presence::ThisSession) => String::new(),
        (Standing::Me, _) => OTHER_SESSION.to_string(),
        _ => session.id.short().to_string(),
    };
    let new = items.iter().filter(|item| item.new).count();
    Row {
        lead: vec![(
            glyphs::presence(session.presence).to_string(),
            Tone::Presence(session.presence),
        )],
        tag: (new > 0)
            .then(|| (format!("{new} new"), Tone::Attention))
            .into_iter()
            .collect(),
        ..plain_row(
            RowKey::Session(session.id.clone()),
            depth,
            printable(&session.name),
            note,
            session.id.as_str(),
        )
    }
}

fn item_row(item: &Item, depth: usize, now: SystemTime) -> Row {
    let new = if item.new { glyphs::NEW } else { " " };
    let mut tag: Vec<Segment> = Vec::new();
    tag.extend(item.tag.map(|(text, tone)| (text.to_string(), tone)));
    if item.model_unread {
        tag.push((glyphs::MODEL_UNREAD.to_string(), Tone::Faded));
    }
    tag.push((age(item.at, now), Tone::Faded));
    let id = match &item.key {
        RowKey::Received(id) | RowKey::Sent(id) | RowKey::Request(RequestKey::Inbound(id)) => {
            id.as_str()
        }
        RowKey::Request(RequestKey::Knock(session)) => session.as_str(),
        RowKey::Group(_) | RowKey::User { .. } | RowKey::Session(_) => "",
    };
    let kind_tone = if item.tone == Tone::Attention {
        Tone::Attention
    } else {
        Tone::Kind
    };
    Row {
        label: format!("{} {id}", item.text),
        key: item.key.clone(),
        depth,
        descendants: 0,
        lead: vec![
            (new.to_string(), Tone::New),
            (item.glyph.to_string(), kind_tone),
        ],
        text: item.text.clone(),
        tone: item.tone,
        note: String::new(),
        tag: spaced(tag),
    }
}

/// Newest first.
fn items_for<'a>(items: &'a [Item], session: &SessionId) -> Vec<&'a Item> {
    let mut items: Vec<&Item> = items
        .iter()
        .filter(|item| item.session == *session)
        .collect();
    items.sort_by_key(|item| std::cmp::Reverse(item.at));
    items
}

fn items_of(view: &MeshView, tab: Tab) -> Vec<Item> {
    match tab {
        Tab::Inbox => received_items(view).chain(request_items(view)).collect(),
        Tab::Requests => request_items(view).collect(),
        Tab::Sent => view
            .sent
            .iter()
            .map(|sent| Item {
                key: RowKey::Sent(sent.id.clone()),
                session: sent.to.clone(),
                at: sent.at,
                new: false,
                glyph: glyphs::sent(sent.kind),
                text: printable(&sent.text),
                tone: Tone::Text,
                tag: Some(match sent.state {
                    SentState::Open => ("open", Tone::Faded),
                    SentState::Escalated => ("asked their human", Tone::Faded),
                    SentState::Answered => ("answered", Tone::Envoy),
                }),
                model_unread: false,
            })
            .collect(),
        Tab::Contacts | Tab::Files | Tab::Shares | Tab::Me => Vec::new(),
    }
}

fn received_items(view: &MeshView) -> impl Iterator<Item = Item> + '_ {
    view.received.iter().map(|received| Item {
        key: RowKey::Received(received.id.clone()),
        session: received.from.clone(),
        at: received.at,
        new: received.new,
        glyph: glyphs::received(received.kind),
        text: printable(&received.text),
        tone: Tone::Text,
        tag: received
            .envoy_reply
            .is_some()
            .then_some(("envoy replied", Tone::Envoy)),
        model_unread: received.model_unread,
    })
}

/// Every request waits on the user, so each is new and needs them.
fn request_items(view: &MeshView) -> impl Iterator<Item = Item> + '_ {
    view.requests.iter().map(|request| Item {
        key: RowKey::Request(request.key.clone()),
        session: request.from.clone(),
        at: request.at,
        new: true,
        glyph: glyphs::request(&request.kind),
        text: printable(&match &request.kind {
            RequestKind::Question { envoy_question, .. } => envoy_question.clone(),
            RequestKind::Files { paths, .. } => paths.join(", "),
            RequestKind::Contact { intro } => intro.clone().unwrap_or_default(),
        }),
        tone: Tone::Attention,
        tag: Some(("needs you", Tone::Attention)),
        model_unread: false,
    })
}

fn count_descendants(rows: &mut [Row]) {
    for at in 0..rows.len() {
        let depth = rows[at].depth;
        rows[at].descendants = rows[at + 1..]
            .iter()
            .take_while(|row| row.depth > depth)
            .count();
    }
}

/// How long before `now` `at` was, in its largest whole unit.
fn age(at: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(at).map_or(0, |age| age.as_secs());
    match secs {
        0..60 => "now".to_string(),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// `text` from a peer with its control characters dropped, so an escape
/// sequence in it never reaches the terminal; line breaks and tabs become
/// blanks, as a row is one line.
pub(super) fn printable(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{self, now, session_id, user_id};
    use super::*;
    use crate::tui::fold::{fold, unfold};

    fn keys(tree: &Tree, folds: &HashSet<RowKey>) -> Vec<RowKey> {
        tree.visible(folds).map(|row| row.key.clone()).collect()
    }

    fn user(standing: Standing, name: &str) -> RowKey {
        RowKey::User {
            standing,
            id: user_id(name),
        }
    }

    #[test]
    fn the_inbox_groups_items_by_standing_then_user_then_session() {
        let tree = build(&fixtures::view(), Tab::Inbox, now());
        let shown = keys(&tree, &HashSet::new());
        assert_eq!(
            shown[..8],
            [
                RowKey::Group(Standing::Me),
                RowKey::Session(session_id("docs-rewrite")),
                RowKey::Received(MessageId::new("m-docs")),
                RowKey::Group(Standing::Trusted),
                user(Standing::Trusted, "Maki"),
                RowKey::Session(session_id("ephemeris")),
                RowKey::Request(RequestKey::Inbound(MessageId::new("q3"))),
                RowKey::Received(MessageId::new("m-ci")),
            ]
        );
        let groups: Vec<&RowKey> = shown
            .iter()
            .filter(|key| matches!(key, RowKey::Group(_)))
            .collect();
        assert_eq!(
            groups,
            [
                &RowKey::Group(Standing::Me),
                &RowKey::Group(Standing::Trusted),
                &RowKey::Group(Standing::Known),
            ]
        );
        assert!(!shown.contains(&RowKey::Session(session_id("parser-fix"))));
    }

    #[test]
    fn contacts_list_every_session_and_no_items() {
        let tree = build(&fixtures::view(), Tab::Contacts, now());
        let shown = keys(&tree, &HashSet::new());
        let sessions = shown
            .iter()
            .filter(|key| matches!(key, RowKey::Session(_)))
            .count();
        assert_eq!(sessions, 8);
        assert!(shown.iter().all(|key| matches!(
            key,
            RowKey::Group(_) | RowKey::User { .. } | RowKey::Session(_)
        )));
        assert_eq!(shown.last(), Some(&RowKey::Session(session_id("0bad5e55"))));
    }

    #[test]
    fn a_folded_row_hides_its_rows_and_unfolds_back() {
        let tree = build(&fixtures::view(), Tab::Inbox, now());
        let mut folds = HashSet::new();
        let trusted = tree.position(&RowKey::Group(Standing::Trusted)).unwrap();
        let all = keys(&tree, &folds).len();
        assert_eq!(fold(&tree, &mut folds, trusted), None);
        let shown = keys(&tree, &folds);
        assert!(shown.contains(&RowKey::Group(Standing::Trusted)));
        assert!(!shown.contains(&user(Standing::Trusted, "Maki")));
        assert!(shown.contains(&RowKey::Group(Standing::Known)));
        assert!(tree.row(trusted).line(true).contains(glyphs::FOLDED));
        assert_eq!(unfold(&tree, &mut folds, trusted), None);
        assert_eq!(keys(&tree, &folds).len(), all);

        let item = tree
            .position(&RowKey::Received(MessageId::new("m-ci")))
            .unwrap();
        let session = tree
            .position(&RowKey::Session(session_id("ephemeris")))
            .unwrap();
        assert_eq!(fold(&tree, &mut folds, item), Some(session));
        assert_eq!(unfold(&tree, &mut folds, session), Some(session + 1));
    }

    #[test]
    fn only_the_users_other_sessions_carry_a_faded_note_after_the_name() {
        let tree = build(&fixtures::view(), Tab::Contacts, now());
        let row = |name: &str| tree.row(tree.position(&RowKey::Session(session_id(name))).unwrap());
        let other = row("docs-rewrite");
        assert!(!other.note.is_empty());
        let segments = other.segments(false);
        let name = segments
            .iter()
            .position(|(text, _)| *text == other.text)
            .unwrap();
        assert!(
            segments[name + 1..].contains(&(other.note.clone(), Tone::Faded)),
            "{segments:?}"
        );
        assert_eq!(row("parser-fix").note, "");
        let theirs = row("ephemeris");
        assert_ne!(theirs.note, other.note);
        assert_eq!(theirs.note, session_id("ephemeris").short());
    }

    #[test]
    fn every_row_label_is_its_own() {
        for tab in [Tab::Inbox, Tab::Sent, Tab::Requests, Tab::Contacts] {
            let tree = build(&fixtures::view(), tab, now());
            let labels: HashSet<&str> = tree.0.iter().map(|row| row.label.as_str()).collect();
            assert_eq!(labels.len(), tree.0.len(), "{tab:?}");
        }
    }

    #[test]
    fn a_person_at_two_standings_has_a_row_of_their_own_under_each() {
        let mut view = fixtures::view();
        let review = &mut view.people[1].sessions[1];
        assert_eq!(review.id, session_id("review"));
        review.standing = Standing::Known;
        let tree = build(&view, Tab::Contacts, now());
        let trusted = tree.position(&user(Standing::Trusted, "Maki")).unwrap();
        let known = tree.position(&user(Standing::Known, "Maki")).unwrap();
        assert_ne!(tree.row(trusted).label, tree.row(known).label);
        let keys: HashSet<&RowKey> = tree.0.iter().map(|row| &row.key).collect();
        let labels: HashSet<&str> = tree.0.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(keys.len(), tree.0.len());
        assert_eq!(labels.len(), tree.0.len());
    }

    #[test]
    fn each_piece_of_a_row_carries_its_own_tone() {
        let tree = build(&fixtures::view(), Tab::Inbox, now());
        let tones = |key: RowKey| -> Vec<(String, Tone)> {
            let at = tree.position(&key).unwrap();
            tree.row(at)
                .segments(false)
                .into_iter()
                .filter(|(text, _)| !text.trim().is_empty())
                .collect()
        };
        let session = tones(RowKey::Session(session_id("ephemeris")));
        assert_eq!(
            session,
            [
                (glyphs::OPEN.to_string(), Tone::Faded),
                (
                    glyphs::presence(Presence::Online).to_string(),
                    Tone::Presence(Presence::Online)
                ),
                ("ephemeris".to_string(), Tone::Name),
                (session_id("ephemeris").short().to_string(), Tone::Faded),
            ]
        );
        let question = tones(RowKey::Request(RequestKey::Inbound(MessageId::new("q3"))));
        assert_eq!(question[0], (glyphs::NEW.to_string(), Tone::New));
        assert_eq!(question[1], ("?".to_string(), Tone::Attention));
        let trusted = tones(RowKey::Group(Standing::Trusted));
        assert_eq!(
            trusted[1],
            ("TRUSTED".to_string(), Tone::Standing(Standing::Trusted))
        );
        assert_eq!(trusted[2].1, Tone::Faded);
    }

    #[test]
    fn ages_count_back_from_the_read_time() {
        let tree = build(&fixtures::view(), Tab::Inbox, now());
        let docs = tree
            .position(&RowKey::Received(MessageId::new("m-docs")))
            .unwrap();
        let age = |at: usize| tree.row(at).tag.last().map(|(text, _)| text.clone());
        assert_eq!(age(docs).as_deref(), Some("40m"), "{:?}", tree.row(docs));
        let bulletin = tree
            .position(&RowKey::Received(MessageId::new("m-bul")))
            .unwrap();
        assert_eq!(age(bulletin).as_deref(), Some("3h"));
    }

    #[test]
    fn control_characters_in_peer_text_never_reach_the_row() {
        let mut view = fixtures::view();
        view.received[0].text = "pushed\u{1b}[2J\u{1b}]0;owned\u{7}\u{9b}31m\nnext".to_string();
        view.people[1].name = "Ma\u{1b}[31mki".to_string();
        let tree = build(&view, Tab::Inbox, now());
        for row in &tree.0 {
            let line = row.line(false);
            assert!(!line.chars().any(char::is_control), "{line:?}");
        }
        let docs = tree
            .position(&RowKey::Received(MessageId::new("m-docs")))
            .unwrap();
        assert!(
            tree.row(docs)
                .line(false)
                .ends_with("pushed[2J]0;owned31m next")
        );
    }
}
