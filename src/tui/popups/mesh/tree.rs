//! The tree of people, their sessions and their items that the tabs share.

use super::glyphs;
use super::tabs::{Rows, TabSpec};
use super::view::{
    DownloadId, MeshView, MessageId, Person, Presence, RequestKey, RequestKind, Session, SessionId,
    Standing, UserId, WIDER_NETWORK, WiderNetwork, wider_network,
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
/// The note on the session the user is in, for a tab that names it.
const THIS_SESSION: &str = "this session";
const EVERY_SESSION: &str = "every session";
const ASKS_FOR_TRUST: &str = "asks for trust";
/// The tag of a session that has not yet accepted the reply code you sent it.
const AWAITING: &str = "waiting for them to accept";
/// The tag of a person who may steer the user's sessions.
const STEERS: &str = "steers";
/// The tag of a session kept out of steering the user's.
const NO_STEERING: &str = "no steering";
/// What a tab in a peer's text becomes on a line of its own.
const TAB: &str = "    ";
/// Kept in a peer's text only between two emoji, as in a family emoji.
const ZERO_WIDTH_JOINER: char = '\u{200d}';
/// Ends an emoji, so it counts as one for a joiner beside it.
const VARIATION_SELECTOR: char = '\u{fe0f}';
/// Breaks a line of a peer's text the way a newline does.
const LINE_SEPARATOR: char = '\u{2028}';
/// Breaks a line of a peer's text the way a newline does.
const PARAGRAPH_SEPARATOR: char = '\u{2029}';
/// The only base of an emoji tag sequence, as in a subdivision flag.
const BLACK_FLAG: char = '\u{1f3f4}';
const CANCEL_TAG: char = '\u{e007f}';
/// The most tag characters a subdivision flag carries before its cancel tag.
const MOST_FLAG_TAGS: usize = 6;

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
    Downloaded(DownloadId),
    /// A share rule by its place in the view's rules; `None` is the built-in deny list.
    Share(Option<usize>),
    /// A settled steer by its place in the view's settled steers.
    Steer(usize),
    /// A task this session sent, by its place in the view's sent tasks.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TASK-1999: the Tasks Sent tab lists it")
    )]
    SentTask(usize),
    /// A task this machine's worker holds, by its place in the view's queue.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TASK-2000: the Tasks Here tab lists it")
    )]
    HereTask(usize),
    /// Whoever sent this machine's worker tasks; they need not be a known person.
    HereRequester(UserId),
    Me(MeRow),
}

/// The rows of the Me tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MeRow {
    OnMesh,
    Card,
    Envoy,
    Steering,
    Settings,
    Key,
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
    /// What shuts a peer out.
    Danger,
    /// What a peer may do on the user's behalf.
    Delegated,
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
            RowKey::Received(_)
                | RowKey::Request(_)
                | RowKey::Sent(_)
                | RowKey::Downloaded(_)
                | RowKey::Steer(_)
                | RowKey::SentTask(_)
                | RowKey::HereTask(_)
        );
        let mut parts = Vec::new();
        if !item {
            parts.push((fold.to_string(), fold_tone));
        }
        parts.extend(self.lead.iter().cloned());
        parts.push((self.text.clone(), self.tone));
        // A session named by its short id would otherwise show the id twice.
        if !self.note.is_empty() && self.note != self.text {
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
    pub(super) fn of(rows: Vec<Row>) -> Self {
        Self(rows)
    }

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
pub(super) struct Item {
    pub(super) key: RowKey,
    pub(super) session: SessionId,
    pub(super) at: SystemTime,
    pub(super) new: bool,
    pub(super) glyph: &'static str,
    pub(super) text: String,
    pub(super) tone: Tone,
    pub(super) tag: Option<(&'static str, Tone)>,
    /// Faded words between the tag and the age.
    pub(super) column: Option<String>,
    pub(super) model_unread: bool,
}

/// The tree the tab `spec` serves shows of `view`, ages read against `now`.
pub(super) fn build(view: &MeshView, spec: &TabSpec, now: SystemTime) -> Tree {
    match &spec.rows {
        Rows::ByPerson {
            items,
            only_with_items,
        } => people(view, &items(view), *only_with_items, now),
        Rows::Tree(tree) => tree(view, now),
    }
}

/// What a tab adds to the people tree beyond names, presence and items.
pub(super) struct PeopleOptions {
    /// How far each person is trusted, and when each session was last
    /// heard or asked for trust, at the row's right edge; also who may steer
    /// the user's sessions and which sessions are kept out of it.
    pub(super) tags: bool,
    /// Whether the session the user is in is noted as such.
    pub(super) this_session_note: bool,
    /// A mark after a session's presence.
    pub(super) lead: fn(&MeshView, &Session) -> Option<Segment>,
}

impl PeopleOptions {
    pub(super) const PLAIN: PeopleOptions = PeopleOptions {
        tags: false,
        this_session_note: false,
        lead: |_, _| None,
    };
}

/// `items` under the sessions they belong to, by standing then person; with
/// `only_with_items` the sessions holding none are left out and a group counts
/// items rather than sessions.
pub(super) fn people(
    view: &MeshView,
    items: &[Item],
    only_with_items: bool,
    now: SystemTime,
) -> Tree {
    people_with(view, items, only_with_items, now, &PeopleOptions::PLAIN)
}

/// `people`, with what `options` adds.
pub(super) fn people_with(
    view: &MeshView,
    items: &[Item],
    only_with_items: bool,
    now: SystemTime,
    options: &PeopleOptions,
) -> Tree {
    let mut rows = Vec::new();
    for standing in STANDINGS {
        let mut group = Vec::new();
        let mut count = 0;
        for person in &view.people {
            let sessions: Vec<(&Session, Vec<&Item>)> = person
                .sessions
                .iter()
                .filter(|session| session.standing == standing)
                .map(|session| (session, items_for(items, &session.id)))
                .filter(|(_, items)| !only_with_items || !items.is_empty())
                .collect();
            if sessions.is_empty() {
                continue;
            }
            let session_depth = if standing == Standing::Me {
                1
            } else {
                let key = RowKey::User {
                    standing,
                    id: person.id.clone(),
                };
                let mut row = user_row(key, printable(&person.name), &person.id, standing);
                if options.tags {
                    row.tag = user_tag(view, person, standing, sessions.len());
                }
                group.push(row);
                2
            };
            for (session, items) in sessions {
                count += if only_with_items { items.len() } else { 1 };
                let mut row = session_row(session, standing, session_depth, &items);
                if options.this_session_note && session.presence == Presence::ThisSession {
                    row.note = THIS_SESSION.to_string();
                }
                row.lead.extend((options.lead)(view, session));
                if options.tags && row.tag.is_empty() {
                    row.tag = session_tag(view, session, now);
                }
                group.push(row);
                group.extend(
                    items
                        .into_iter()
                        .map(|item| item_row_in(view, item, session_depth + 1, now)),
                );
            }
        }
        if group.is_empty() {
            continue;
        }
        rows.push(group_row(standing, count));
        rows.extend(group);
    }
    count_descendants(&mut rows);
    Tree(rows)
}

/// `groups` of tasks under the person row of the requester each came from, by
/// standing; the tag `requesters` gives a requester sits at their row's right
/// edge. A requester the view does not list stands where the view puts an
/// identity it does not list, named by their short id. Every requester gets a
/// person row, under ME too, so the tree always has three levels.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2000: the Tasks Here tab builds it")
)]
pub(super) fn people_by_requester(
    view: &MeshView,
    requesters: &[(UserId, Vec<Segment>)],
    groups: &[(UserId, Vec<Item>)],
    now: SystemTime,
) -> Tree {
    let mut rows = Vec::new();
    for standing in STANDINGS {
        let mut group = Vec::new();
        let mut count = 0;
        for (id, items) in groups {
            let person = view.people.iter().find(|person| person.id == *id);
            // Standing orders as `STANDINGS` does, so the least is the first any
            // session holds.
            let held = person
                .and_then(|person| person.sessions.iter().map(|session| session.standing).min());
            if held.unwrap_or(Standing::Untrusted) != standing {
                continue;
            }
            let name =
                person.map_or_else(|| id.short().to_string(), |person| printable(&person.name));
            let mut row = user_row(RowKey::HereRequester(id.clone()), name, id, standing);
            row.tag = requesters
                .iter()
                .find(|(requester, _)| requester == id)
                .map(|(_, tag)| tag.clone())
                .unwrap_or_default();
            group.push(row);
            count += items.len();
            group.extend(items.iter().map(|item| item_row_in(view, item, 2, now)));
        }
        if group.is_empty() {
            continue;
        }
        rows.push(group_row(standing, count));
        rows.extend(group);
    }
    count_descendants(&mut rows);
    Tree(rows)
}

fn group_row(standing: Standing, count: usize) -> Row {
    Row {
        tone: Tone::Standing(standing),
        ..plain_row(
            RowKey::Group(standing),
            0,
            standing_label(standing).to_string(),
            format!("({count})"),
            standing_label(standing),
        )
    }
}

/// A person's row under a standing, `name` followed by their short id.
fn user_row(key: RowKey, name: String, id: &UserId, standing: Standing) -> Row {
    plain_row(
        key,
        1,
        name,
        id.short().to_string(),
        &format!("{} {}", id.as_str(), standing_label(standing)),
    )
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

/// Whether a person may steer the user's sessions, else how far a trusted
/// person is trusted: for every session, or for the `sessions` listed under them.
fn user_tag(view: &MeshView, person: &Person, standing: Standing, sessions: usize) -> Vec<Segment> {
    if view.grant(person).is_some() {
        return vec![(STEERS.to_string(), Tone::Delegated)];
    }
    match (standing, person.every_session, sessions) {
        (Standing::Trusted, true, _) => {
            vec![(EVERY_SESSION.to_string(), Tone::Standing(standing))]
        }
        (Standing::Trusted, false, 1) => vec![("1 session".to_string(), Tone::Faded)],
        (Standing::Trusted, false, n) => vec![(format!("{n} sessions"), Tone::Faded)],
        _ => Vec::new(),
    }
}

/// Whether a session waits on the user's trust or on accepting the user's reply
/// code and since when, else when it left or was last heard, after whether it is
/// kept out of steering; nothing for the user's own. A session asking for trust
/// or awaited shows that in place of the steering tag.
fn session_tag(view: &MeshView, session: &Session, now: SystemTime) -> Vec<Segment> {
    if session.standing == Standing::Me {
        return Vec::new();
    }
    let knock = view.requests.iter().find(|request| {
        request.from == session.id && matches!(request.kind, RequestKind::Contact { .. })
    });
    if let Some(knock) = knock {
        return spaced(vec![
            (ASKS_FOR_TRUST.to_string(), Tone::Attention),
            (age(knock.at, now), Tone::Faded),
        ]);
    }
    if let Some(&since) = view.awaiting.get(&session.id) {
        return spaced(vec![
            (AWAITING.to_string(), Tone::Attention),
            (age(since, now), Tone::Faded),
        ]);
    }
    let seen = match (session.left_at, session.last_heard) {
        (Some(left), _) if session.presence == Presence::Left => {
            vec![(format!("left {}", age(left, now)), Tone::Faded)]
        }
        (_, Some(heard)) => vec![(age(heard, now), Tone::Faded)],
        _ => Vec::new(),
    };
    match session.kept_out {
        Some(_) => spaced(
            std::iter::once((NO_STEERING.to_string(), Tone::Faded))
                .chain(seen)
                .collect(),
        ),
        None => seen,
    }
}

/// How many invites are open; nothing when there are none or the store could not
/// be read.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1949: the Invites row"))]
pub(super) fn invites_tag(view: &MeshView) -> Vec<Segment> {
    if view.invites.is_empty() || view.invites_refusal.is_some() {
        return Vec::new();
    }
    vec![(format!("{} open", view.invites.len()), Tone::Faded)]
}

/// Says the wider network is reached while an added public entry is connected;
/// nothing otherwise, or when the entries could not be read.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1952: the Network row"))]
pub(super) fn network_tag(view: &MeshView) -> Vec<Segment> {
    if view.network_refusal.is_some() {
        return Vec::new();
    }
    let (entries, states): (Vec<_>, Vec<_>) = view
        .network
        .entries
        .iter()
        .map(|added| (added.entry.clone(), added.state))
        .unzip();
    match wider_network(&entries, &states) {
        WiderNetwork::Connected(_) => {
            vec![(WIDER_NETWORK.to_string(), Tone::Presence(Presence::Online))]
        }
        WiderNetwork::OnlyThis | WiderNetwork::NoneConnected { .. } | WiderNetwork::NotKnown => {
            Vec::new()
        }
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

/// A top-level row with nothing under it, for a tab that lays out its own tree.
pub(super) fn leaf_row(
    key: RowKey,
    lead: Vec<Segment>,
    text: &str,
    tone: Tone,
    tag: Vec<Segment>,
) -> Row {
    Row {
        lead,
        tone,
        tag,
        ..plain_row(key, 0, text.to_string(), String::new(), "")
    }
}

fn session_row(session: &Session, standing: Standing, depth: usize, items: &[&Item]) -> Row {
    let note = match (standing, session.presence) {
        (Standing::Me, Presence::ThisSession) => String::new(),
        (Standing::Me, _) => OTHER_SESSION.to_string(),
        _ => session.id.short().to_string(),
    };
    let new = items.iter().filter(|item| item.new).count();
    let new_tone = if items
        .iter()
        .any(|item| item.new && item.tone == Tone::Attention)
    {
        Tone::Attention
    } else {
        Tone::Faded
    };
    Row {
        lead: vec![(
            glyphs::presence(session.presence).to_string(),
            Tone::Presence(session.presence),
        )],
        tag: (new > 0)
            .then(|| (format!("{new} new"), new_tone))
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

/// A task key has only its index to show here; `item_row_in` shows its task id.
fn item_row(item: &Item, depth: usize, now: SystemTime) -> Row {
    let index;
    let id = match &item.key {
        RowKey::Received(id) | RowKey::Sent(id) | RowKey::Request(RequestKey::Inbound(id)) => {
            id.as_str()
        }
        RowKey::Request(RequestKey::Knock(session)) => session.as_str(),
        RowKey::Downloaded(id) => id.as_str(),
        RowKey::Steer(at) | RowKey::SentTask(at) | RowKey::HereTask(at) => {
            index = at.to_string();
            index.as_str()
        }
        RowKey::Group(_) | RowKey::User { .. } | RowKey::Session(_) | RowKey::Me(_) => "",
        RowKey::Share(_) | RowKey::HereRequester(_) => "",
    };
    item_row_with_id(item, id, depth, now)
}

/// `item_row`, with a task key's row found by the id of the task it points at
/// in `view`.
fn item_row_in(view: &MeshView, item: &Item, depth: usize, now: SystemTime) -> Row {
    match task_id(view, &item.key) {
        Some(id) => item_row_with_id(item, id, depth, now),
        None => item_row(item, depth, now),
    }
}

fn task_id<'a>(view: &'a MeshView, key: &RowKey) -> Option<&'a str> {
    match *key {
        RowKey::SentTask(at) => view.tasks_sent.get(at).map(|task| task.id.as_str()),
        RowKey::HereTask(at) => (view.tasks_here.tasks.get(at)).map(|task| task.id.as_str()),
        _ => None,
    }
}

/// `item_row` with `id` as what the filter matches after the item's text, for a
/// key whose index means nothing to the reader.
fn item_row_with_id(item: &Item, id: &str, depth: usize, now: SystemTime) -> Row {
    let new = if item.new { glyphs::NEW } else { " " };
    let mut tag: Vec<Segment> = Vec::new();
    tag.extend(item.tag.map(|(text, tone)| (text.to_string(), tone)));
    tag.extend(
        item.column
            .iter()
            .map(|column| (column.clone(), Tone::Faded)),
    );
    if item.model_unread {
        tag.push((glyphs::MODEL_UNREAD.to_string(), Tone::Faded));
    }
    tag.push((age(item.at, now), Tone::Faded));
    // Every request's kind mark is in the attention colour, an open steer's
    // too, though the model holds it and its text is plain.
    let kind_tone = if item.tone == Tone::Attention || matches!(item.key, RowKey::Request(_)) {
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

/// One row of a list that names no people.
pub(super) struct FlatRow {
    pub(super) key: RowKey,
    /// What the filter matches; no two rows share it.
    pub(super) label: String,
    pub(super) lead: Segment,
    pub(super) text: String,
    /// Faded words after the text.
    pub(super) note: String,
    /// The text at the row's right edge.
    pub(super) tag: Vec<Segment>,
}

/// `rows` in order at the top level, none folding.
pub(super) fn flat(rows: Vec<FlatRow>) -> Tree {
    Tree(
        rows.into_iter()
            .map(|row| Row {
                key: row.key,
                depth: 0,
                descendants: 0,
                label: row.label,
                lead: vec![row.lead],
                text: row.text,
                tone: Tone::Text,
                note: row.note,
                tag: row.tag,
            })
            .collect(),
    )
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
    sanitised(text)
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            c => c,
        })
        .collect()
}

/// `text` from a peer cleaned as `printable` cleans it, one entry per line:
/// `\r\n` and a lone `\r` break a line as `\n` does, blank lines are kept
/// and a tab becomes blanks. A message ending in a line break draws no
/// blank line after it, and an empty message is one empty line.
pub(super) fn printable_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = sanitised(text)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|line| line.replace('\t', TAB))
        .collect();
    if lines.len() > 1 && lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// `text` without control characters other than line breaks and tabs, and
/// without the format characters that reorder or hide the text around
/// them; a zero-width joiner stays where it joins two emoji, and tag
/// characters stay only as a whole subdivision flag sequence, any other run
/// of them being dropped whole. The Unicode line and paragraph separators
/// become `\n`.
fn sanitised(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let joins_emoji = |at: usize| {
        at.checked_sub(1)
            .and_then(|before| chars.get(before))
            .is_some_and(|&c| emoji(c))
            && chars.get(at + 1).is_some_and(|&c| emoji(c))
    };
    let mut kept = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(&c) = chars.get(at) {
        if tag(c) {
            let run = chars[at..].iter().take_while(|&&c| tag(c)).count();
            let led_by_flag =
                at.checked_sub(1).and_then(|before| chars.get(before)) == Some(&BLACK_FLAG);
            if led_by_flag && flag_tags(&chars[at..at + run]) {
                kept.extend(&chars[at..at + run]);
            }
            at += run;
            continue;
        }
        match c {
            '\n' | '\r' | '\t' => kept.push(c),
            LINE_SEPARATOR | PARAGRAPH_SEPARATOR => kept.push('\n'),
            ZERO_WIDTH_JOINER if joins_emoji(at) => kept.push(c),
            c if !c.is_control() && !hides_text(c) => kept.push(c),
            _ => {}
        }
        at += 1;
    }
    kept
}

/// Whether `run` is the tag part of a subdivision flag: one to
/// `MOST_FLAG_TAGS` printable-ASCII tags, then the cancel tag.
fn flag_tags(run: &[char]) -> bool {
    match run.split_last() {
        Some((&CANCEL_TAG, tags)) => {
            (1..=MOST_FLAG_TAGS).contains(&tags.len())
                && tags.iter().all(|c| ('\u{e0020}'..='\u{e007e}').contains(c))
        }
        _ => false,
    }
}

/// Bidirectional controls, which reorder what follows them, and the
/// zero-width, invisible operator and annotation characters, which draw
/// nothing. The zero-width non-joiner is not one: Persian and Indic words
/// need it.
fn hides_text(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'
            | '\u{200d}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
    )
}

/// Emoji, and the variation selector that ends one.
fn emoji(c: char) -> bool {
    matches!(
        c,
        '\u{2600}'..='\u{27bf}'
            | '\u{2b00}'..='\u{2bff}'
            | VARIATION_SELECTOR
            | '\u{1f000}'..='\u{1faff}'
    )
}

/// The tag characters, invisible on their own.
fn tag(c: char) -> bool {
    matches!(c, '\u{e0000}'..='\u{e007f}')
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{self, now, session_id, user_id};
    use super::super::test_support::{open_on, press, select, state_of};
    use super::super::view::KeptOut;
    use super::super::{Tab, tabs};
    use super::*;
    use crate::tui::fold::{fold, unfold};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn build(view: &MeshView, tab: Tab, now: SystemTime) -> Tree {
        super::build(view, tabs::spec(tab), now)
    }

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
        let tree = people(&fixtures::view(), &[], false, now());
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

    fn tag_text(row: &Row) -> String {
        row.tag.iter().map(|(text, _)| text.as_str()).collect()
    }

    fn new_tag(tones: &[(bool, Tone)]) -> Vec<Segment> {
        let view = fixtures::view();
        let session = view
            .people
            .iter()
            .flat_map(|person| &person.sessions)
            .find(|session| session.id == session_id("ephemeris"))
            .unwrap();
        let items: Vec<Item> = tones
            .iter()
            .enumerate()
            .map(|(at, &(new, tone))| Item {
                key: RowKey::Received(MessageId::new(&format!("m{at}"))),
                session: session.id.clone(),
                at: now(),
                new,
                glyph: "",
                text: String::new(),
                tone,
                tag: None,
                column: None,
                model_unread: false,
            })
            .collect();
        let items: Vec<&Item> = items.iter().collect();
        session_row(session, Standing::Trusted, 2, &items).tag
    }

    #[test]
    fn new_items_are_tagged_orange_when_a_question_among_them_needs_the_user() {
        assert_eq!(
            new_tag(&[
                (true, Tone::Text),
                (true, Tone::Attention),
                (false, Tone::Text)
            ]),
            [("2 new".to_string(), Tone::Attention)]
        );
    }

    #[test]
    fn new_items_that_need_nothing_from_the_user_are_tagged_faded() {
        assert_eq!(
            new_tag(&[(true, Tone::Text), (false, Tone::Attention)]),
            [("1 new".to_string(), Tone::Faded)]
        );
    }

    const TAGGED: PeopleOptions = PeopleOptions {
        tags: true,
        ..PeopleOptions::PLAIN
    };

    #[test]
    fn a_person_who_may_steer_is_tagged_steers_in_place_of_their_trust() {
        let tree = people_with(&fixtures::steer_view(), &[], false, now(), &TAGGED);
        let row = |key: RowKey| tree.row(tree.position(&key).unwrap());
        assert_eq!(
            row(user(Standing::Trusted, "Maki")).tag,
            [(STEERS.to_string(), Tone::Delegated)]
        );
        assert_eq!(tag_text(row(user(Standing::Trusted, "Bea"))), "1 session");
    }

    #[test]
    fn a_session_kept_out_of_steering_says_so_before_its_age() {
        let tree = people_with(&fixtures::steer_view(), &[], false, now(), &TAGGED);
        let session =
            |name: &str| tree.row(tree.position(&RowKey::Session(session_id(name))).unwrap());
        assert_eq!(
            session("review").tag,
            [
                (NO_STEERING.to_string(), Tone::Faded),
                (" ".to_string(), Tone::Text),
                ("3h".to_string(), Tone::Faded),
            ]
        );
        assert_eq!(tag_text(session("ephemeris")), "1m");
    }

    #[test]
    fn a_session_kept_out_only_here_is_tagged_the_same() {
        let view = fixtures::view_with(|view| {
            for session in view
                .people
                .iter_mut()
                .flat_map(|person| &mut person.sessions)
            {
                if session.name == "laptop" {
                    session.kept_out = Some(KeptOut::ThisSession);
                }
            }
        });
        let tree = people_with(&view, &[], false, now(), &TAGGED);
        let laptop = tree.row(
            tree.position(&RowKey::Session(session_id("laptop")))
                .unwrap(),
        );
        assert_eq!(tag_text(laptop), "no steering left 2h");
    }

    #[test]
    fn plain_options_show_no_steering_tags() {
        let tree = people(&fixtures::steer_view(), &[], false, now());
        assert!(tree.0.iter().all(|row| row.tag.is_empty()));
    }

    #[test]
    fn a_session_awaited_on_your_reply_code_says_so_and_since_when_on_contacts() {
        let view = fixtures::awaiting_view();
        let main = view.awaiting.keys().next().unwrap().clone();
        let tree = build(&view, Tab::Contacts, now());
        let row = tree.row(tree.position(&RowKey::Session(main)).unwrap());
        assert_eq!(row.tag[0], (AWAITING.to_string(), Tone::Attention));
        assert_eq!(row.tag.last(), Some(&("3m".to_string(), Tone::Faded)));
        assert_eq!(tag_text(row), "waiting for them to accept 3m");
    }

    #[test]
    fn the_awaiting_tag_is_the_start_of_the_commands_wording() {
        assert!(
            super::super::view::AWAITING_REPLY.starts_with(AWAITING),
            "{}",
            super::super::view::AWAITING_REPLY
        );
    }

    /// The area open on `view` with the Contacts tab shown.
    fn on_contacts(width: u16, height: u16, view: MeshView) -> Harness {
        let mut harness = open_on(width, height, view);
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Tab);
        harness.draw();
        assert_eq!(state_of(&mut harness).tab, Tab::Contacts);
        harness
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme
    /// whose tokens are all told apart.
    fn token_screen(harness: &mut Harness, width: u16, height: u16) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    #[test]
    fn an_awaited_session_on_contacts_snapshots() {
        let view = fixtures::awaiting_view();
        let main = RowKey::Session(view.awaiting.keys().next().unwrap().clone());
        for (width, height) in [(120, 36), (80, 24), (160, 48)] {
            let mut harness = on_contacts(width, height, view.clone());
            let state = state_of(&mut harness);
            state.folds.insert(user(Standing::Trusted, "Maki"));
            state.folds.insert(user(Standing::Trusted, "Bea"));
            state.folds.insert(RowKey::Group(Standing::Known));
            state.folds.insert(RowKey::Group(Standing::Untrusted));
            select(state, &main);
            let text = harness.draw();
            assert!(text.contains(AWAITING), "{text}");
            insta::assert_snapshot!(format!("contacts_awaiting_{width}x{height}"), text);
            if width == 120 {
                insta::assert_snapshot!(
                    format!("contacts_awaiting_tokens_{width}x{height}"),
                    token_screen(&mut harness, width, height)
                );
            }
        }
    }

    #[test]
    fn the_invites_tag_counts_the_open_invites_and_is_empty_without_any() {
        assert!(invites_tag(&fixtures::view()).is_empty());
        let open = vec![("2 open".to_string(), Tone::Faded)];
        assert_eq!(invites_tag(&fixtures::invites_view()), open);
        let mut refused = fixtures::invites_view();
        refused.invites_refusal = fixtures::refused_view().invites_refusal;
        assert!(invites_tag(&refused).is_empty());
    }

    #[test]
    fn the_network_tag_shows_only_while_an_added_entry_is_connected() {
        use super::super::view::EntryState;

        let connected = fixtures::network_view();
        let want = vec![(
            "wider network".to_string(),
            Tone::Presence(Presence::Online),
        )];
        assert_eq!(network_tag(&connected), want);
        assert!(network_tag(&fixtures::view()).is_empty());
        for state in [EntryState::NotConnected, EntryState::NotKnown] {
            let mut view = connected.clone();
            for added in &mut view.network.entries {
                added.state = state;
            }
            assert!(network_tag(&view).is_empty(), "{state:?}");
        }
        let mut refused = connected;
        refused.network_refusal = fixtures::refused_view().network_refusal;
        assert!(network_tag(&refused).is_empty());
    }

    #[test]
    fn options_tag_trust_and_last_word_note_this_session_and_lead_a_mark() {
        let view = fixtures::view();
        let options = PeopleOptions {
            tags: true,
            this_session_note: true,
            lead: |_, session| (session.name == "review").then(|| ("*".to_string(), Tone::New)),
        };
        let tree = people_with(&view, &[], false, now(), &options);
        let row = |key: RowKey| tree.row(tree.position(&key).unwrap());
        let session = |name: &str| row(RowKey::Session(session_id(name)));

        assert_eq!(
            row(user(Standing::Trusted, "Maki")).tag,
            [(EVERY_SESSION.to_string(), Tone::Standing(Standing::Trusted))]
        );
        assert_eq!(tag_text(row(user(Standing::Trusted, "Bea"))), "1 session");
        assert!(row(user(Standing::Known, "Jo")).tag.is_empty());
        assert_eq!(tag_text(session("ephemeris")), "1m");
        assert_eq!(tag_text(session("laptop")), "left 2h");
        assert_eq!(
            session("build-bot").tag[0],
            (ASKS_FOR_TRUST.to_string(), Tone::Attention)
        );
        assert!(session("docs-rewrite").tag.is_empty());
        assert!(session("0bad5e55").tag.is_empty());
        assert_eq!(session("parser-fix").note, THIS_SESSION);
        assert!(
            session("review")
                .lead
                .contains(&("*".to_string(), Tone::New))
        );
        assert!(
            !session("ephemeris")
                .lead
                .contains(&("*".to_string(), Tone::New))
        );

        let plain = people(&view, &[], false, now());
        assert!(plain.0.iter().all(|row| row.tag.is_empty()));
        assert_eq!(
            plain
                .row(
                    plain
                        .position(&RowKey::Session(session_id("parser-fix")))
                        .unwrap()
                )
                .note,
            ""
        );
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

    /// A peer's text with every bidirectional control, zero-width and other
    /// invisible format character in it, a lone tag character, and the
    /// joiners of a family emoji, which stay.
    const HIDDEN: &str = "a\u{202a}b\u{202b}c\u{202c}d\u{202d}e\u{202e}f\u{2066}g\u{2067}h\
                          \u{2068}i\u{2069}j\u{200b}k\u{200d}l\u{feff}m\u{00ad}n\u{034f}o\
                          \u{180e}p\u{2061}q\u{2064}r\u{206a}s\u{206f}t\u{fff9}u\u{fffb}v\
                          \u{e0041}w\u{061c}x\u{200e}y\u{200f}z\u{2060}. \
                          \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    const SHOWN: &str = "abcdefghijklmnopqrstuvwxyz. \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    /// "I want" in Persian, whose zero-width non-joiner keeps the first two
    /// letters from joining the rest.
    const PERSIAN: &str = "\u{0645}\u{06cc}\u{200c}\u{062e}\u{0648}\u{0627}\u{0645}";
    /// The flag of England: a black flag, the tags for "gbeng" and a cancel tag.
    const ENGLAND: &str = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
    const SCOTLAND: &str = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}";
    const WALES: &str = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}";

    #[test]
    fn printable_drops_the_format_characters_that_reorder_or_hide_text() {
        assert_eq!(printable(HIDDEN), SHOWN);
        assert_eq!(printable("\u{200d}\u{1f468}\u{200d}"), "\u{1f468}");
    }

    #[test]
    fn a_zero_width_non_joiner_inside_a_word_stays() {
        assert_eq!(printable(&format!("{PERSIAN} x")), format!("{PERSIAN} x"));
        assert_eq!(
            printable_lines(&format!("a\n{PERSIAN}")),
            ["a".to_string(), PERSIAN.to_string()]
        );
    }

    #[test]
    fn a_subdivision_flag_keeps_its_tag_characters() {
        for flag in [ENGLAND, SCOTLAND, WALES] {
            assert_eq!(printable(&format!("go {flag}!")), format!("go {flag}!"));
            assert_eq!(printable_lines(&format!("{flag}\n")), [flag]);
            assert_eq!(
                printable_lines(&format!("a\n{flag}{flag} b")),
                ["a".to_string(), format!("{flag}{flag} b")]
            );
        }
    }

    #[test]
    fn a_tag_run_that_is_not_a_subdivision_flag_is_dropped_whole() {
        assert_eq!(printable("a\u{e0041}\u{e0042}b"), "ab");
        assert_eq!(printable("a\u{e0041}\u{200d}\u{1f468}"), "a\u{1f468}");
        assert_eq!(printable("\u{fe0f}\u{e0041}"), "\u{fe0f}");
        assert_eq!(printable("\u{1f3f4}\u{200b}\u{e0067}"), "\u{1f3f4}");
        assert_eq!(printable("\u{1f3f4}\u{e007f}"), "\u{1f3f4}");
        assert_eq!(printable_lines("\u{e0001}\u{e0068}i"), ["i"]);
    }

    #[test]
    fn tags_after_an_emoji_other_than_the_black_flag_are_dropped() {
        assert_eq!(
            printable("\u{1f600}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}!"),
            "\u{1f600}!"
        );
        assert_eq!(
            printable_lines("\u{1f468}\u{e0068}\u{e0069}\u{e007f}\nb"),
            ["\u{1f468}", "b"]
        );
    }

    #[test]
    fn a_black_flag_with_more_than_six_tags_loses_the_whole_run() {
        let payload =
            "\u{1f3f4}\u{e0073}\u{e0065}\u{e0063}\u{e0072}\u{e0065}\u{e0074}\u{e0073}\u{e007f}x";
        assert_eq!(printable(payload), "\u{1f3f4}x");
        assert_eq!(printable_lines(payload), ["\u{1f3f4}x"]);
    }

    #[test]
    fn a_tag_run_without_a_cancel_tag_is_dropped_whole() {
        assert_eq!(
            printable("\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}x"),
            "\u{1f3f4}x"
        );
        assert_eq!(printable(&format!("{ENGLAND}\u{e0041}")), "\u{1f3f4}");
    }

    #[test]
    fn the_unicode_line_and_paragraph_separators_break_a_line() {
        assert_eq!(printable("a\u{2028}b\u{2029}c"), "a b c");
        assert_eq!(
            printable_lines("a\u{2028}b\u{2029}\u{2029}c"),
            ["a", "b", "", "c"]
        );
    }

    #[test]
    fn a_message_ending_in_a_line_break_draws_no_blank_line_after_it() {
        assert_eq!(printable_lines("a\n"), ["a"]);
        assert_eq!(printable_lines("a\r\n"), ["a"]);
        assert_eq!(printable_lines("a\u{2029}"), ["a"]);
        assert_eq!(printable_lines("a\n\n"), ["a", ""]);
        assert_eq!(printable_lines("\n"), [""]);
        assert_eq!(printable_lines(""), [""]);
    }

    #[test]
    fn printable_lines_keeps_each_line_and_blank_line_of_a_message() {
        assert_eq!(
            printable_lines("first line\n\nsecond paragraph\n- item"),
            ["first line", "", "second paragraph", "- item"]
        );
        assert_eq!(
            printable_lines("one\r\ntwo\rthree\n\tindented"),
            ["one", "two", "three", "    indented"]
        );
        assert_eq!(printable("first line\n\nsecond"), "first line  second");
    }

    #[test]
    fn printable_lines_drops_what_printable_drops() {
        assert_eq!(
            printable_lines(&format!("red\u{1b}[31m\u{7}\n{HIDDEN}")),
            ["red[31m", SHOWN]
        );
    }

    fn task_item(key: RowKey) -> Item {
        Item {
            key,
            session: SessionId::new(""),
            at: now(),
            new: false,
            glyph: "*",
            text: "Review PR 398".to_string(),
            tone: Tone::Text,
            tag: None,
            column: None,
            model_unread: false,
        }
    }

    fn shape(tree: &Tree) -> Vec<(RowKey, usize, usize)> {
        (tree.0.iter())
            .map(|row| (row.key.clone(), row.depth, row.descendants))
            .collect()
    }

    #[test]
    fn tasks_here_sit_under_their_requester_under_the_requesters_standing() {
        let (maki, stranger) = (user_id("Maki"), user_id("5a17c0de"));
        let requesters = [
            (maki.clone(), vec![("run limit 3".to_string(), Tone::Faded)]),
            (stranger.clone(), Vec::new()),
        ];
        let groups = [
            (stranger.clone(), vec![task_item(RowKey::HereTask(2))]),
            (
                maki.clone(),
                vec![
                    task_item(RowKey::HereTask(0)),
                    task_item(RowKey::HereTask(1)),
                ],
            ),
        ];
        let tree = people_by_requester(&fixtures::view(), &requesters, &groups, now());
        assert_eq!(
            shape(&tree),
            [
                (RowKey::Group(Standing::Trusted), 0, 3),
                (RowKey::HereRequester(maki.clone()), 1, 2),
                (RowKey::HereTask(0), 2, 0),
                (RowKey::HereTask(1), 2, 0),
                (RowKey::Group(Standing::Untrusted), 0, 2),
                (RowKey::HereRequester(stranger.clone()), 1, 1),
                (RowKey::HereTask(2), 2, 0),
            ]
        );
        let row = |key: RowKey| tree.row(tree.position(&key).unwrap());
        assert_eq!(row(RowKey::Group(Standing::Trusted)).note, "(2)");
        assert_eq!(row(RowKey::Group(Standing::Untrusted)).note, "(1)");
        let known = row(RowKey::HereRequester(maki));
        assert_eq!(
            (known.text.as_str(), known.note.as_str()),
            ("Maki", "3f9a1c2e")
        );
        assert_eq!(known.tag, [("run limit 3".to_string(), Tone::Faded)]);
        let unknown = row(RowKey::HereRequester(stranger));
        assert_eq!(unknown.text, "5a17c0de");
        assert_eq!(unknown.line(false), format!("  {} 5a17c0de", glyphs::OPEN));
        assert!(unknown.tag.is_empty());
    }

    #[test]
    fn requesters_under_one_standing_keep_the_order_given() {
        let groups = [
            (user_id("Bea"), vec![task_item(RowKey::HereTask(0))]),
            (user_id("Maki"), vec![task_item(RowKey::HereTask(1))]),
        ];
        let tree = people_by_requester(&fixtures::view(), &[], &groups, now());
        let requesters: Vec<_> = (tree.0.iter())
            .filter(|row| matches!(row.key, RowKey::HereRequester(_)))
            .map(|row| row.text.as_str())
            .collect();
        assert_eq!(requesters, ["Bea", "Maki"]);
    }

    #[test]
    fn a_here_tasks_row_is_found_by_its_task_id() {
        let groups = [(user_id("Maki"), vec![task_item(RowKey::HereTask(1))])];
        let tree = people_by_requester(&fixtures::work_view(), &[], &groups, now());
        let row = tree.row(tree.position(&RowKey::HereTask(1)).unwrap());
        assert_eq!(row.label, "Review PR 398 5e2b90c1");
    }

    #[test]
    fn a_requester_stands_under_the_first_standing_any_of_their_sessions_holds() {
        let view = fixtures::view_with(|view| {
            let maki = view.people.iter_mut().find(|person| person.name == "Maki");
            let ephemeris = &mut maki.unwrap().sessions[0];
            assert_eq!(ephemeris.id, session_id("ephemeris"));
            ephemeris.standing = Standing::Known;
        });
        let groups = [(user_id("Maki"), vec![task_item(RowKey::HereTask(0))])];
        let tree = people_by_requester(&view, &[], &groups, now());
        assert_eq!(
            shape(&tree),
            [
                (RowKey::Group(Standing::Trusted), 0, 2),
                (RowKey::HereRequester(user_id("Maki")), 1, 1),
                (RowKey::HereTask(0), 2, 0),
            ]
        );
    }

    #[test]
    fn a_tasks_session_does_not_move_it_in_the_requester_tree() {
        let view = fixtures::work_view();
        let tree_of = |session: &str| {
            let item = Item {
                session: session_id(session),
                ..task_item(RowKey::HereTask(0))
            };
            people_by_requester(&view, &[], &[(user_id("Maki"), vec![item])], now())
        };
        assert_eq!(tree_of("ephemeris"), tree_of("2d6c88e1"));
    }

    #[test]
    fn a_requester_of_your_own_gets_a_person_row_under_me() {
        let groups = [(user_id("you"), vec![task_item(RowKey::HereTask(0))])];
        let tree = people_by_requester(&fixtures::view(), &[], &groups, now());
        assert_eq!(
            shape(&tree),
            [
                (RowKey::Group(Standing::Me), 0, 2),
                (RowKey::HereRequester(user_id("you")), 1, 1),
                (RowKey::HereTask(0), 2, 0),
            ]
        );
    }

    #[test]
    fn a_requesters_name_is_drawn_printable() {
        let view = fixtures::view_with(|view| {
            let maki = view.people.iter_mut().find(|person| person.name == "Maki");
            maki.unwrap().name = "Ma\u{202e}ki\u{200b}".to_string();
        });
        let groups = [(user_id("Maki"), vec![task_item(RowKey::HereTask(0))])];
        let tree = people_by_requester(&view, &[], &groups, now());
        let row = tree.row(
            tree.position(&RowKey::HereRequester(user_id("Maki")))
                .unwrap(),
        );
        assert_eq!(row.text, "Maki");
    }

    #[test]
    fn a_task_row_is_an_item_with_no_fold_mark() {
        let view = fixtures::work_view();
        let sent = Item {
            session: session_id("ephemeris"),
            ..task_item(RowKey::SentTask(0))
        };
        let sent = people_with(&view, &[sent], true, now(), &PeopleOptions::PLAIN);
        let here = [(user_id("Maki"), vec![task_item(RowKey::HereTask(0))])];
        let here = people_by_requester(&view, &[], &here, now());
        for (tree, key, id) in [
            (&sent, RowKey::SentTask(0), "8c1f3e2a"),
            (&here, RowKey::HereTask(0), "2b7e19f0"),
        ] {
            let row = tree.row(tree.position(&key).unwrap());
            assert_eq!(row.line(false).trim_start(), "* Review PR 398", "{key:?}");
            assert_eq!(row.label, format!("Review PR 398 {id}"), "{key:?}");
        }
    }

    #[test]
    fn an_items_column_is_drawn_faded_between_its_tag_and_its_age() {
        let item = Item {
            at: now() - std::time::Duration::from_secs(120),
            tag: Some(("needs you", Tone::Attention)),
            column: Some("review-pr  running".to_string()),
            ..task_item(RowKey::HereTask(0))
        };
        let text = |text: &str| text.to_string();
        assert_eq!(
            item_row(&item, 2, now()).tag,
            [
                (text("needs you"), Tone::Attention),
                (text(" "), Tone::Text),
                (text("review-pr  running"), Tone::Faded),
                (text(" "), Tone::Text),
                (text("2m"), Tone::Faded),
            ]
        );
    }
}
