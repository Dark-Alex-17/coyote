//! The key table: one pure function from a key press and the UI's state to
//! the action the app takes. Nothing here touches the terminal, so every
//! binding is pinned by a plain table test.

use super::popups::{PopupId, PopupKey};
use crate::prompt::PromptAnswer;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The prompt modal currently replacing the composer, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModalKind {
    /// A yes/no question; `default` is what Enter answers and `tool` says
    /// whether "yes for this session" is on offer.
    Confirm {
        default: bool,
        tool: bool,
    },
    Input,
    /// One row per option plus, unless the request is closed, an "Other
    /// (custom)" row; choosing that row opens a text field in the list's
    /// place.
    Select {
        custom_field_open: bool,
    },
    Checkbox,
    Password,
}

/// What is open over the composer, if anything; the list keys and Esc
/// go to it before anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PopupKind {
    /// Typing goes on into the composer under it.
    Palette,
    /// Typing goes into the band's filter line.
    HistorySearch,
    Rewind,
}

/// What the full-screen pager is taking keys for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PagerMode {
    Browse,
    /// Typing goes into the find field.
    Find,
}

/// What is drawn over the transcript and takes the keys, if anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayKind {
    /// Covers the whole screen.
    Pager(PagerMode),
    /// Covers the transcript; the bottom pane stays in sight under it.
    Help,
    /// The running tasks and the questions waiting on the user, over the
    /// transcript like the help; letters act on the highlighted row.
    Tasks,
    /// The session's threads as a tree, over the screen it was opened
    /// from; its keys move the highlight and fold the tree.
    Threads,
    /// The whole todo list, over the transcript like the help, with the
    /// box saying why the highlighted todo was removed open over it or not.
    Todo { reason_open: bool },
    /// The notifications, newest first, over the transcript like the help.
    Notices,
    /// One notification opened from the list, over it or beside it.
    Notice(NoticeFocus),
    /// An area's pop-up, or one opened over it, over the transcript.
    Popup(PopupPane),
    /// The Sign in pop-up, over the pop-up that opened it.
    SignIn(PopupPane),
    /// The runs screen, over the transcript like the notifications; its
    /// keys are its own (`tui::runs::runs_key`).
    Runs,
}

/// Which of an opened notification and the list beside it takes the keys.
/// The list has them only while the notification is drawn beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoticeFocus {
    Body,
    List,
}

/// The part of a pop-up that has the focus. A filter or form field types
/// the letters the other panes take as actions. A page shows no list, so
/// `j` and `k` are actions there rather than moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PopupPane {
    List,
    Detail,
    Form,
    Dialog,
    Filter,
    Page,
}

/// The layer that takes the keys: whichever of these is open first, in
/// this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer {
    Overlay(OverlayKind),
    Modal(ModalKind),
    Band(PopupKind),
    Composer,
}

pub(crate) fn layer(
    overlay: Option<OverlayKind>,
    modal: Option<ModalKind>,
    popup: Option<PopupKind>,
) -> Layer {
    match (overlay, modal, popup) {
        (Some(overlay), _, _) => Layer::Overlay(overlay),
        (None, Some(modal), _) => Layer::Modal(modal),
        (None, None, Some(popup)) => Layer::Band(popup),
        (None, None, None) => Layer::Composer,
    }
}

/// The vi layer's mode; the composer under emacs bindings has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViMode {
    Insert,
    Normal,
}

/// A normal-mode cursor motion, named after the key that asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViMotion {
    Back,
    Down,
    Up,
    Forward,
    WordForward,
    WordBack,
    Head,
    End,
}

/// What the key table needs to know about the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyContext {
    pub(crate) turn_running: bool,
    /// Whether a command typed during a turn still runs after the turn
    /// ended; Esc cancels it.
    pub(crate) command_running: bool,
    pub(crate) composer_empty: bool,
    /// Whether the composer's cursor is on its first line: Up and Ctrl+P
    /// there walk the history instead of moving up a line. True on one
    /// line.
    pub(crate) cursor_on_first_line: bool,
    /// Whether the composer's cursor is on its last line: Down and Ctrl+N
    /// there walk the history instead of moving down a line. True on one
    /// line.
    pub(crate) cursor_on_last_line: bool,
    pub(crate) modal: Option<ModalKind>,
    /// Whether a second has passed since the last key pressed (accepted
    /// or ignored, outside a modal or under one) or since the previous
    /// answer: the condition for a bare hotkey, or Enter on a list or
    /// confirm, to count as an answer, so a modal that appears
    /// mid-sentence cannot be answered by the keystroke already in
    /// flight. Keys that only move a list's cursor or type into a field
    /// are not gated; the letter and digit shortcuts of a list are, like
    /// a confirm's hotkeys.
    pub(crate) idle_ok: bool,
    /// Whether the front modal has been up for a second, counted from
    /// its appearance, the previous answer or its custom field opening
    /// and not from the last key: the condition for Enter to send a text
    /// field. Typing the answer is expected under a field, so it must
    /// not postpone sending it the way it postpones a hotkey.
    pub(crate) field_settled: bool,
    /// Whether the whole question is on screen, or has been: scrolled
    /// through to its end or read to its end in the pager. A frame that
    /// cut the origin row naming who asks does not count. Nothing unread
    /// may be approved, so until then only Esc and Ctrl+C answer.
    pub(crate) question_fully_shown: bool,
    /// Whether the question is taller than the rows it was given; its
    /// paging keys, and Ctrl+T for the pager, then go to it.
    pub(crate) question_overflows: bool,
    /// Whether the transcript is scrolled away from its bottom; only
    /// then does End leave the composer to jump the view back.
    pub(crate) scrolled: bool,
    /// Whether a transcript row holds the focus; an Enter on an empty
    /// composer goes to it, and so does Esc while no turn is running.
    pub(crate) focused: bool,
    pub(crate) popup: Option<PopupKind>,
    pub(crate) vi: Option<ViMode>,
    /// The pager, the key help or the tasks pop-up; each takes every key
    /// but the terminal's own.
    pub(crate) overlay: Option<OverlayKind>,
    /// Whether the pager shows a child's thread, whose rows open and
    /// close as the transcript's do.
    pub(crate) child_thread: bool,
    /// Whether the pager shows the front question; it leaves only by
    /// closing, back to the question, so the threads pop-up stays shut.
    pub(crate) question_pager: bool,
    /// Whether the composer has text selected, with the mouse or
    /// Shift+Left/Right; Alt+C then copies it.
    pub(crate) composer_selection: bool,
    /// Whether Alt+O was the last key: the next one picks a pop-up and
    /// reaches nothing else.
    pub(crate) leader_armed: bool,
}

impl KeyContext {
    pub(crate) fn layer(&self) -> Layer {
        layer(self.overlay, self.modal, self.popup)
    }

    /// Whether a plain `?` on the composer opens the help: only an empty
    /// composer with nothing open over it (no band, question, pager or
    /// help) gives it up. Anywhere else it is typing, vi normal mode's
    /// swallowing included. The status strip advertises `?` by the same
    /// test.
    pub(crate) fn question_mark_opens_help(&self) -> bool {
        self.composer_empty && self.layer() == Layer::Composer
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    /// Send the composer text as the next line.
    Submit,
    /// Hold the composer text for the running turn: a prompt reaches the
    /// model at its next tool round, a command waits for the turn to end.
    QueueInput,
    /// Take the newest held line back into the composer.
    EditQueued,
    InsertNewline,
    ClearComposer,
    /// Cut from the cursor back to the start of its line, in the composer
    /// or a question's text field; at the start, join the line above.
    DeleteToLineHead,
    /// Undo the last edit of the composer or a question's text field.
    Undo,
    /// Soft-interrupt the running turn; the lines held for it are sent
    /// next, as a turn of their own.
    Interrupt,
    /// Soft-interrupt the running turn and drop the lines held for it.
    InterruptDroppingHeld,
    /// Cancel the command a finished turn left running.
    CancelCommand,
    /// An Esc with nothing to cancel on an empty composer; two of them
    /// close together open the rewind picker.
    IdleEsc,
    Quit,
    Suspend,
    OpenEditor,
    /// Repaint from scratch.
    ScheduleFrame,
    /// Put the focused tool row's whole output on the clipboard.
    CopyToolOutput,
    /// Put the composer's selected text on the clipboard.
    CopyComposerSelection,
    /// Show the replies' rich blocks and math as source, or drawn again.
    ToggleRichView,
    /// Read the clipboard into the composer: its text, or a placeholder
    /// for each image on it.
    PasteImage,
    Answer(PromptAnswer),
    /// Answer yes and remember it for the tool's later identical prompts.
    AnswerYesForSession,
    /// Send the modal's text field as the answer.
    SubmitModalInput,
    /// Send the list modal's current row (select) or ticked rows (checkbox).
    SubmitModalChoice,
    /// Move the list modal's cursor by this many rows, down when positive.
    ModalMove(i32),
    /// Tick or untick the checkbox row under the cursor.
    ModalToggle,
    /// Choose the select row at this index outright.
    ModalJump(usize),
    /// Move a question taller than its rows by this many lines, down
    /// when positive.
    QuestionScroll(i32),
    /// Move a question taller than its rows by this many pages, down
    /// when positive.
    QuestionPage(i32),
    /// Move a question taller than its rows by this many half pages,
    /// down when positive.
    QuestionHalfPage(i32),
    /// Read the whole question in the pager.
    OpenQuestionPager,
    ModalInput(KeyEvent),
    ComposerInput(KeyEvent),
    /// Show the next older history entry in the composer.
    HistoryPrev,
    /// Show the next newer history entry, or the draft past the newest.
    HistoryNext,
    OpenHistorySearch,
    /// Move the popup's highlight by this many rows, down when positive.
    PaletteMove(i32),
    /// Take the popup's highlighted row into the composer; with no row
    /// highlighted the Enter goes on to submit.
    PaletteAccept,
    ClosePopup,
    /// Type into the popup's filter line.
    PopupChar(char),
    PopupBackspace,
    ViNormal,
    /// Enter insert mode, after the motion if one is given.
    ViInsert {
        append: Option<ViMotion>,
    },
    ViMotion(ViMotion),
    /// Delete the character under the cursor.
    ViDeleteChar,
    /// The `d` of `dd`: the second press deletes the cursor's line.
    ViDeleteLine,
    ToggleTodo,
    /// Move the todo panel's list by this many pages, down when positive;
    /// with the panel hidden, the transcript instead.
    TodoPage(i32),
    /// Open the todo pop-up, or close it when it is open.
    ToggleTodoPopup,
    /// Stop the notice toasts for the rest of the run, or start them again.
    ToggleNoticeMute,
    OpenNotices,
    CloseNotices,
    /// Move the notifications list's selection by this many rows, down
    /// when positive; an opened notification beside it follows.
    NoticesMove(i32),
    /// Move the notifications list's selection by this many pages.
    NoticesPage(i32),
    /// Open the selected notification.
    OpenNotice,
    /// Dismiss the selected notification, which is the opened one when
    /// one is open.
    DismissNotice,
    DismissAllNotices,
    /// Move the opened notification by this many lines, down when positive.
    NoticeScroll(i32),
    /// Move the opened notification by this many pages.
    NoticePage(i32),
    /// Put the opened notification's command in the composer and close
    /// both layers.
    NoticeToComposer,
    /// Close the opened notification, back to the list.
    CloseNotice,
    FocusNoticeList,
    FocusNoticeBody,
    /// Move the todo pop-up's highlight by this many rows, down when
    /// positive.
    TodoPopupMove(i32),
    TodoPopupFold,
    TodoPopupUnfold,
    TodoPopupToggleFold,
    /// Open the box saying why the highlighted todo was removed.
    TodoPopupShowReason,
    TodoReasonClose,
    /// Move the todo pop-up by this many pages, down when positive.
    TodoPopupPage(i32),
    /// Move the todo pop-up by this many half pages, down when positive.
    TodoPopupHalfPage(i32),
    TodoPopupTop,
    TodoPopupBottom,
    /// Open the tasks pop-up, or close it when it is open.
    ToggleRoster,
    /// Open the runs screen, or close it when it is open.
    ToggleRuns,
    /// A key for the runs screen, which maps it itself.
    RunsKey(KeyEvent),
    /// Open the key help, or close it when it is open.
    ToggleHelp,
    /// Move the key help by this many lines, down when positive.
    HelpScroll(i32),
    /// Move the key help by this many pages, down when positive.
    HelpPage(i32),
    /// Move the key help by this many half pages, down when positive.
    HelpHalfPage(i32),
    /// Cancel the task on the roster's highlighted row.
    RosterCancel,
    /// Show the highlighted roster row's transcript in the pager.
    RosterOpen,
    /// Open the pager on its thread picker, listing every thread of the
    /// session, finished ones too.
    OpenThreads,
    /// Move the roster's highlight by this many rows, down when positive.
    RosterMove(i32),
    /// Move the roster's highlight by this many half pages, down when
    /// positive.
    RosterHalfPage(i32),
    /// Unfold the roster's highlighted task, or step to its first child
    /// when it is open already.
    RosterUnfold,
    /// Fold the roster's highlighted task, or step to its parent when it
    /// is folded already or has no children.
    RosterFold,
    RosterToggle,
    /// Ask the question on the roster's highlighted row in the modal.
    RosterAnswer,
    OpenPager,
    ClosePager,
    /// Move the pager's text by this many lines, down when positive.
    PagerScroll(i32),
    /// Move the pager's text by this many pages, down when positive.
    PagerPage(i32),
    /// Move the pager's text by this many half pages, down when positive.
    PagerHalfPage(i32),
    PagerTop,
    PagerBottom,
    PagerFindOpen,
    PagerFindChar(char),
    PagerFindBackspace,
    /// Jump to the next match of the find text, or the previous one.
    PagerFindNext {
        forward: bool,
    },
    /// Search for the find field's text and close the field, keeping the
    /// text for `n` and `N`.
    PagerFindSubmit,
    PagerFindCancel,
    /// Move the threads pop-up's highlight by this many rows.
    ThreadPickerMove(i32),
    /// Move the threads pop-up's highlight by this many half pages.
    ThreadPickerHalfPage(i32),
    /// Unfold the highlighted thread, or step to its first child when it
    /// is open already.
    ThreadPickerUnfold,
    /// Fold the highlighted thread, or step to its parent when it is
    /// folded already or has no children.
    ThreadPickerFold,
    ThreadPickerToggle,
    ThreadPickerChoose,
    CloseThreadPicker,
    /// Move the focus between the foldable rows of a child's thread.
    PagerFocusPrev,
    PagerFocusNext,
    /// Open or close the focused row of a child's thread.
    PagerToggleFocused,
    /// Move the transcript view by this many lines, down when positive.
    ScrollLines(i32),
    /// Move the transcript view by this many pages, down when positive.
    ScrollPage(i32),
    ScrollToBottom,
    FocusPrev,
    FocusNext,
    /// Open or close the focused transcript row.
    ToggleFocused,
    ClearFocus,
    /// A key for the open pop-up.
    PopupInput(PopupKey),
    /// Close the open pop-up, back to what it was opened from.
    PopupClose,
    /// Wait for the key that picks a pop-up.
    ArmLeader,
    /// Back out of picking a pop-up.
    DisarmLeader,
    /// Open an area's pop-up.
    OpenPopup(PopupId),
    /// Close the pop-up when it is on top, else open it.
    TogglePopup(PopupId),
    /// Open the area pop-up opened last, if there was one.
    OpenLastPopup,
    Nothing,
}

/// Where a row of the key help applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelpContext {
    Anywhere,
    /// The view keys, which a question waiting below does not take.
    Transcript,
    Composer,
    /// The text area's own editing keys, which the key map hands on.
    ComposerEditing,
    TurnRunning,
    Question,
    Bands,
    Roster,
    ViNormal,
    Pager,
    PagerFind,
    ThreadPicker,
    TodoPopup,
    NoticeList,
    NoticeOpen,
    /// The key after Alt+O.
    Leader,
    /// Every pop-up's keys, whichever area it shows.
    Popups,
    McpPopup,
    ToolsPopup,
    SkillsPopup,
    VaultPopup,
    ClientsPopup,
    ModelsPopup,
    RolesPopup,
    RagsPopup,
    SessionsPopup,
    AgentsPopup,
    PopupForm,
    PopupDialog,
    SignIn,
    /// The runs screen, which hands every key to `runs::runs_key`.
    RunsScreen,
    KeyHelp,
}

impl HelpContext {
    pub(crate) fn title(self) -> &'static str {
        match self {
            HelpContext::Anywhere => "Anywhere",
            HelpContext::Transcript => "Transcript, also under a question",
            HelpContext::Composer => "Composer",
            HelpContext::ComposerEditing => "Composer and text field editing",
            HelpContext::TurnRunning => "While a turn runs",
            HelpContext::Question => "Question",
            HelpContext::Bands => "Palette, history search and rewind",
            HelpContext::Roster => "Tasks pop-up",
            HelpContext::ViNormal => "Vim mode",
            HelpContext::Pager => "Transcript view",
            HelpContext::PagerFind => "Transcript view find",
            HelpContext::ThreadPicker => "Thread picker",
            HelpContext::TodoPopup => "Todo pop-up",
            HelpContext::NoticeList => "Notifications",
            HelpContext::NoticeOpen => "Opened notification",
            HelpContext::Leader => "After Alt+O",
            HelpContext::Popups => "Pop-ups",
            HelpContext::McpPopup => "MCP servers pop-up",
            HelpContext::ToolsPopup => "Tools pop-up",
            HelpContext::SkillsPopup => "Skills pop-up",
            HelpContext::VaultPopup => "Vault pop-up",
            HelpContext::ClientsPopup => "Clients pop-up",
            HelpContext::ModelsPopup => "Models pop-up",
            HelpContext::RolesPopup => "Roles pop-up",
            HelpContext::RagsPopup => "RAGs pop-up",
            HelpContext::SessionsPopup => "Sessions pop-up",
            HelpContext::AgentsPopup => "Agents pop-up",
            HelpContext::PopupForm => "Pop-up form",
            HelpContext::PopupDialog => "Pop-up dialog",
            HelpContext::SignIn => "Sign in pop-up",
            HelpContext::RunsScreen => "Runs screen",
            HelpContext::KeyHelp => "This help",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HelpRow {
    pub(crate) context: HelpContext,
    pub(crate) keys: &'static str,
    pub(crate) does: &'static str,
    /// The action the row's one chord fires, for text that names the
    /// key; see [`composer_keys`].
    pub(crate) action: Option<Action>,
}

const fn row(context: HelpContext, keys: &'static str, does: &'static str) -> HelpRow {
    HelpRow {
        context,
        keys,
        does,
        action: None,
    }
}

const fn bound(
    context: HelpContext,
    keys: &'static str,
    does: &'static str,
    action: Action,
) -> HelpRow {
    HelpRow {
        context,
        keys,
        does,
        action: Some(action),
    }
}

/// The composer key the help lists for `action`, when a row is bound to
/// it. Only composer rows count: other contexts reuse the same action
/// under different keys (the todo pop-up closes on `q` too).
pub(super) fn composer_keys(action: &Action) -> Option<&'static str> {
    KEY_HELP
        .iter()
        .find(|row| row.context == HelpContext::Composer && row.action.as_ref() == Some(action))
        .map(|row| row.keys)
}

/// What the key help lists, grouped by context in the order shown. The
/// unit tests replay every row through `map_key` and sweep the key map
/// for bindings no row names, so the two cannot drift apart. The mouse
/// wheel rows are not keys; the app's tests pin them.
///
/// Some text area chords are left out on purpose: Ctrl+A and Ctrl+B are
/// terminal multiplexer prefixes (screen, tmux), and terminals send Ctrl+H
/// and Ctrl+M for Backspace and Enter, so naming them would promise keys
/// many users never get.
pub(crate) const KEY_HELP: &[HelpRow] = {
    use HelpContext::*;
    &[
        row(Anywhere, "Ctrl+Z", "Suspend to the shell"),
        row(Anywhere, "Ctrl+L", "Redraw the screen"),
        row(
            Anywhere,
            "Shift+drag / Option+drag",
            "Select with the terminal instead (Option in iTerm2)",
        ),
        row(Transcript, "Ctrl+X", "Show or hide the todo panel"),
        row(
            Transcript,
            "PgUp / PgDn",
            "Scroll the transcript a page, unless a question too tall for the screen is up",
        ),
        row(
            Transcript,
            "Alt+PgUp / Alt+PgDn",
            "Scroll the todo panel a page, while it is open",
        ),
        row(
            Transcript,
            "Shift+Up / Shift+Down",
            "Scroll the transcript a line, unless a question too tall for the screen is up",
        ),
        row(
            Transcript,
            "End",
            "Jump back to the newest output when scrolled",
        ),
        row(
            Transcript,
            "Mouse wheel",
            "Scroll the transcript, or the todo panel under the pointer",
        ),
        row(
            Transcript,
            "Alt+C",
            "Copy the focused tool call's output, or the newest open one's",
        ),
        row(
            Transcript,
            "Alt+U",
            "Show diagrams, charts and math as their source, or drawn again",
        ),
        row(
            Composer,
            "Enter",
            "Send the line; on an empty composer, open or close the focused row",
        ),
        row(
            Composer,
            "Shift+Enter / Alt+Enter / Ctrl+J",
            "Insert a newline",
        ),
        row(
            Composer,
            "Up / Down / Ctrl+P / Ctrl+N",
            "Walk the history on one line, and from a longer draft's first or last line",
        ),
        row(Composer, "Ctrl+R", "Search the history"),
        row(
            Composer,
            "Alt+Up",
            "Take the newest queued line back to edit",
        ),
        row(Composer, "Ctrl+O", "Edit the line in $VISUAL or $EDITOR"),
        row(
            Composer,
            "Alt+C",
            "Copy the composer's selection instead, when it has one",
        ),
        row(
            Composer,
            "Ctrl+V / Alt+V",
            "Attach the image on the clipboard",
        ),
        row(Composer, "Ctrl+T", "Open the transcript view"),
        row(Composer, "Alt+T", "Show or hide the tasks pop-up"),
        row(Composer, "Alt+S", "Open the threads pop-up"),
        row(Composer, "Alt+R", "Show or hide the runs screen"),
        bound(
            Composer,
            "Alt+X",
            "Open the todo list in a pop-up; a click on the todo panel's title does the same",
            Action::ToggleTodoPopup,
        ),
        bound(
            Composer,
            "Alt+M",
            "Show or hide the mesh screen",
            toggle_mesh(),
        ),
        row(Composer, "Alt+Z", "Mute or unmute notifications"),
        row(Composer, "Alt+A", "Open the notifications list"),
        row(
            Composer,
            "Alt+O",
            "Open a pop-up: its letter next, or Alt+O again for the last one",
        ),
        row(Composer, "?", "Show this help, on an empty composer"),
        row(
            Composer,
            "Ctrl+Up / Ctrl+Down",
            "Move the focus between transcript rows",
        ),
        row(
            Composer,
            "Esc",
            "Leave the focused row, or Vim insert mode; twice on an empty composer, rewind",
        ),
        row(
            Composer,
            "Ctrl+C",
            "Clear the line, or quit when it is empty",
        ),
        row(
            Composer,
            "Ctrl+D",
            "Quit on an empty composer; otherwise delete forward",
        ),
        row(
            ComposerEditing,
            "Left / Right / Ctrl+F",
            "Move the cursor a character",
        ),
        row(
            ComposerEditing,
            "Up / Down / Ctrl+P / Ctrl+N",
            "Move the cursor a line in a multi-line draft, except on its first line (Up / Ctrl+P) and last line (Down / Ctrl+N)",
        ),
        row(
            ComposerEditing,
            "Ctrl+Left / Ctrl+Right / Alt+B / Alt+F",
            "Move the cursor a word",
        ),
        row(
            ComposerEditing,
            "Alt+[ / Alt+] / Alt+P / Alt+N",
            "Move the cursor a paragraph",
        ),
        row(
            ComposerEditing,
            "Home / End / Ctrl+E",
            "Start or end of the line",
        ),
        row(
            ComposerEditing,
            "Alt+< / Alt+>",
            "Start or end of the draft",
        ),
        row(
            ComposerEditing,
            "Tab",
            "Indent with spaces, except on a command line",
        ),
        row(
            ComposerEditing,
            "Backspace / Delete",
            "Delete before or under the cursor",
        ),
        row(
            ComposerEditing,
            "Ctrl+W / Alt+Backspace",
            "Cut the word before the cursor",
        ),
        row(
            ComposerEditing,
            "Alt+D / Alt+Delete",
            "Cut the word after the cursor",
        ),
        row(ComposerEditing, "Ctrl+K", "Cut to the end of the line"),
        row(
            ComposerEditing,
            "Ctrl+U",
            "Cut to the start of the line; at its start, join the line above",
        ),
        row(ComposerEditing, "Ctrl+Y", "Paste what was last cut"),
        row(ComposerEditing, "Ctrl+_ / Ctrl+/ / Ctrl+7", "Undo"),
        row(
            ComposerEditing,
            "Shift+Left / Shift+Right",
            "Select text to type over or delete; there is no cut, Ctrl+X opens the todo panel",
        ),
        row(
            TurnRunning,
            "Esc",
            "Interrupt the turn; held lines are sent next",
        ),
        row(
            TurnRunning,
            "Ctrl+C",
            "Interrupt the turn and drop the held lines",
        ),
        row(TurnRunning, "Enter", "Hold the line for the running turn"),
        row(Question, "y / n", "Answer yes or no"),
        row(
            Question,
            "a",
            "Answer yes for the rest of the session, for a tool",
        ),
        row(
            Question,
            "Enter",
            "Send the default, the typed answer or the chosen options",
        ),
        row(Question, "Up / Down / j / k", "Move between the options"),
        row(Question, "Space", "Tick or untick an option"),
        row(
            Question,
            "1-9",
            "Choose that option, in a single-choice list",
        ),
        row(
            Question,
            "PgUp / PgDn",
            "Scroll a question too tall for the screen a page",
        ),
        row(
            Question,
            "Shift+Up / Shift+Down",
            "Scroll a question too tall for the screen a line",
        ),
        row(
            Question,
            "Ctrl+D / Ctrl+U",
            "Scroll a question too tall for the screen half a page, unless it has a text field",
        ),
        row(
            Question,
            "Up / Down",
            "Scroll a yes or no question too tall for the screen a line",
        ),
        row(
            Question,
            "Ctrl+T",
            "Read a question too tall for the screen, full screen",
        ),
        row(
            Question,
            "Mouse wheel",
            "Over a question too tall for the screen, scroll it",
        ),
        row(
            Question,
            "Esc",
            "Cancel the question; the command that asked it may carry on",
        ),
        row(
            Question,
            "Ctrl+C",
            "Cancel the question and stop the command that asked it",
        ),
        row(Bands, "Up / Down / Tab / Shift+Tab", "Move the highlight"),
        row(Bands, "Enter", "Take the highlighted row"),
        row(Bands, "Backspace", "Delete a history search character"),
        row(Bands, "Esc / Ctrl+C / Ctrl+D", "Close the band"),
        row(
            Roster,
            "j / k / Up / Down / Tab / Shift+Tab",
            "Move between the rows",
        ),
        row(
            Roster,
            "Ctrl+D / Ctrl+U",
            "Move the highlight half a page down or up",
        ),
        row(
            Roster,
            "l / Right",
            "Unfold the task, or go to its first child when open",
        ),
        row(
            Roster,
            "h / Left",
            "Fold the task, or go to its parent when folded or childless",
        ),
        row(
            Roster,
            "Space",
            "Fold or unfold the task; a click on its arrow does the same",
        ),
        row(Roster, "x", "Cancel the highlighted task while it runs"),
        row(
            Roster,
            "o",
            "Show the highlighted task in the transcript view",
        ),
        row(
            Roster,
            "t / Alt+S",
            "Pick a thread to show in the transcript view",
        ),
        row(Roster, "Enter", "Answer the highlighted question"),
        row(Roster, "Ctrl+T", "Open the transcript view"),
        row(Roster, "Mouse wheel", "Move between the rows"),
        row(
            Roster,
            "q / Alt+Q / Esc / Ctrl+C / Alt+T",
            "Close the tasks pop-up",
        ),
        row(ViNormal, "h / j / k / l", "Move the cursor"),
        row(ViNormal, "w / b", "Next or previous word"),
        row(ViNormal, "0 / $", "Start or end of the line"),
        row(ViNormal, "x", "Delete the character under the cursor"),
        row(ViNormal, "dd", "Delete the line"),
        row(
            ViNormal,
            "i / a / A",
            "Insert before or after the cursor, or at the line end",
        ),
        row(Pager, "j / k / Up / Down", "Scroll a line"),
        row(Pager, "Space / PgDn / PgUp", "Scroll a page"),
        row(Pager, "Ctrl+D / Ctrl+U", "Scroll half a page down or up"),
        row(Pager, "g / Home / G / End", "Top or bottom"),
        row(Pager, "/", "Find"),
        row(Pager, "n / N", "Next or previous match"),
        row(
            Pager,
            "Tab",
            "Pick a thread, unless the view shows a question",
        ),
        row(
            Pager,
            "Ctrl+Up / Ctrl+Down",
            "Move the focus between a child thread's rows",
        ),
        row(
            Pager,
            "Enter",
            "Open or close the focused row of a child thread; a click opens or closes any",
        ),
        row(
            Pager,
            "Alt+C",
            "Copy the whole output of a child thread's focused row",
        ),
        row(Pager, "Mouse wheel", "Scroll"),
        row(
            Pager,
            "q / Alt+Q / Esc / Ctrl+C / Ctrl+T",
            "Close the transcript view",
        ),
        row(PagerFind, "Enter", "Search and keep the text for n and N"),
        row(PagerFind, "Backspace", "Delete a character"),
        row(PagerFind, "Esc / Ctrl+C", "Cancel the find"),
        row(ThreadPicker, "j / k / Up / Down", "Move the highlight"),
        row(
            ThreadPicker,
            "Ctrl+D / Ctrl+U",
            "Move the highlight half a page down or up",
        ),
        row(
            ThreadPicker,
            "l / Right",
            "Unfold the thread, or go to its first child when open",
        ),
        row(
            ThreadPicker,
            "h / Left",
            "Fold the thread, or go to its parent when folded or childless",
        ),
        row(
            ThreadPicker,
            "Space",
            "Fold or unfold the thread; a click on its arrow does the same",
        ),
        row(ThreadPicker, "Enter / o", "Open the thread, at any depth"),
        row(
            ThreadPicker,
            "q / Alt+Q / Esc / Tab / Ctrl+C",
            "Close the pop-up and go back",
        ),
        row(TodoPopup, "j / k / Up / Down", "Move the highlight"),
        row(
            TodoPopup,
            "l / Right",
            "Unfold, or go to the first sub-todo",
        ),
        row(TodoPopup, "h / Left", "Fold, or go to the parent"),
        row(TodoPopup, "Space", "Fold or unfold"),
        row(
            TodoPopup,
            "Enter",
            "Show why the highlighted todo was removed",
        ),
        row(TodoPopup, "PgUp / PgDn", "Scroll a page"),
        row(
            TodoPopup,
            "Ctrl+D / Ctrl+U",
            "Scroll half a page down or up",
        ),
        row(TodoPopup, "Home / End", "Top or bottom"),
        row(TodoPopup, "Mouse wheel", "Scroll"),
        row(
            TodoPopup,
            "q / Alt+Q / Esc / Ctrl+C / Alt+X",
            "Close the pop-up and go back",
        ),
        row(NoticeList, "j / k / Up / Down", "Move the selection"),
        row(NoticeList, "PgUp / PgDn", "Move the selection a page"),
        row(NoticeList, "Enter", "Open the selected notification"),
        row(NoticeList, "d", "Dismiss the selected notification"),
        row(NoticeList, "D", "Dismiss every notification"),
        row(NoticeList, "Mouse wheel", "Move the selection"),
        row(
            NoticeList,
            "q / Alt+Q / Esc / Ctrl+C / Alt+A",
            "Close the list and go back",
        ),
        row(
            NoticeOpen,
            "j / k / Up / Down",
            "Scroll a line, or move the selection while the list beside it has the focus",
        ),
        row(
            NoticeOpen,
            "PgUp / PgDn",
            "Scroll a page, or move the selection a page while the list has the focus",
        ),
        row(
            NoticeOpen,
            "c",
            "Put the notification's command in the composer, without running it",
        ),
        row(NoticeOpen, "d", "Dismiss the notification"),
        row(NoticeOpen, "D", "Dismiss every notification"),
        row(
            NoticeOpen,
            "Tab / h / Left",
            "Give the focus to the list, when the notification is beside it",
        ),
        row(
            NoticeOpen,
            "Enter / l / Right",
            "Give the focus back to the notification beside the list",
        ),
        row(
            NoticeOpen,
            "Mouse wheel",
            "Scroll, or move the selection while the list has the focus",
        ),
        row(
            NoticeOpen,
            "q / Alt+Q / Esc / Ctrl+C",
            "Close the notification and go back to the list",
        ),
        row(Leader, "a", "Open the agents pop-up"),
        row(Leader, "s", "Open the sessions pop-up"),
        row(Leader, "o", "Open the models pop-up"),
        row(Leader, "r", "Open the roles pop-up"),
        row(Leader, "g", "Open the RAGs pop-up"),
        row(Leader, "t", "Open the tools pop-up"),
        row(Leader, "k", "Open the skills pop-up"),
        row(Leader, "m", "Open the MCP servers pop-up"),
        row(Leader, "v", "Open the vault pop-up"),
        row(Leader, "c", "Open the clients pop-up"),
        row(Leader, "e", "Open the mesh screen"),
        row(Leader, "Alt+O", "Open the pop-up opened last"),
        row(Leader, "Esc", "Cancel; any other key cancels too"),
        row(
            Popups,
            "j / k / Up / Down",
            "Move the highlight, or scroll the details",
        ),
        row(
            Popups,
            "PgUp / PgDn",
            "Move the highlight or scroll the details a page",
        ),
        row(
            Popups,
            "Left / Right",
            "Go back to the list, or into the details",
        ),
        row(
            Popups,
            "Tab / Shift+Tab",
            "Go to the next or previous pane or field",
        ),
        row(
            Popups,
            "Enter",
            "Open the highlighted row, or run the highlighted action",
        ),
        row(
            Popups,
            "Space",
            "Turn the highlighted row on or off, where it has a switch",
        ),
        row(Popups, "/", "Filter the list"),
        row(
            Popups,
            "v/1-9",
            "Switch to the next view or filter, or to the numbered one, where the pop-up has them",
        ),
        row(
            Popups,
            "c",
            "Put the highlighted action's command in the composer, without running it",
        ),
        row(Popups, "r", "Load a pop-up that failed to load again"),
        row(Popups, "?", "Show this help, outside a filter or field"),
        row(
            Popups,
            "Alt+M",
            "Close the mesh screen, or open it in place of another pop-up",
        ),
        row(
            Popups,
            "Esc",
            "Clear the filter or leave the field, or else close the pop-up",
        ),
        row(
            Popups,
            "q / Alt+Q / Ctrl+C",
            "Close the pop-up; in a filter or field, q is typed",
        ),
        row(McpPopup, "e / d", "Enable or disable the server"),
        row(McpPopup, "a", "Sign in to the server"),
        row(McpPopup, "n", "Add a server"),
        row(McpPopup, "E", "Edit mcp.json"),
        row(McpPopup, "v", "Add the vault secret the server is missing"),
        row(ToolsPopup, "Space", "Turn the tool on or off"),
        row(SkillsPopup, "Enter", "Load or unload the skill"),
        row(SkillsPopup, "Space", "Load or unload the skill"),
        row(SkillsPopup, "e", "Edit the skill in $EDITOR"),
        row(SkillsPopup, "n", "Make a new skill"),
        row(SkillsPopup, "D", "Delete the skill"),
        row(VaultPopup, "r", "Reveal the secret"),
        row(VaultPopup, "u", "Update the secret"),
        row(VaultPopup, "n", "Add a secret"),
        row(VaultPopup, "D", "Delete the secret"),
        row(VaultPopup, "c", "Put the update line in the composer"),
        row(ClientsPopup, "a", "Sign in to the client"),
        row(ClientsPopup, "m", "Show the client's models"),
        row(ClientsPopup, "n", "Add a client"),
        row(ClientsPopup, "D", "Remove the client"),
        row(ClientsPopup, "c", "Put the sign-in line in the composer"),
        row(ModelsPopup, "Enter", "Use the model"),
        row(RolesPopup, "Enter", "Use the role"),
        row(RolesPopup, "x", "Exit the session"),
        row(RolesPopup, "n", "Make a new role"),
        row(RolesPopup, "D", "Delete the role"),
        row(RagsPopup, "Enter", "Use the RAG, or start a temporary one"),
        row(RagsPopup, "x", "Stop using the RAG"),
        row(RagsPopup, "R", "Rebuild the RAG"),
        row(RagsPopup, "e", "Edit the RAG's documents"),
        row(RagsPopup, "s", "Show the sources of the last answer"),
        row(RagsPopup, "i", "Show the RAG's info"),
        row(RagsPopup, "n", "Make a new RAG"),
        row(RagsPopup, "a", "Attach a RAG"),
        row(
            SessionsPopup,
            "Enter",
            "Switch to the session, or start a temporary one",
        ),
        row(SessionsPopup, "n", "Start a new named session"),
        row(SessionsPopup, "x", "Exit the session"),
        row(SessionsPopup, "D", "Delete the session"),
        row(SessionsPopup, "s", "Sort by name or by last change"),
        row(
            AgentsPopup,
            "Enter",
            "Start the agent in a new session or a saved one",
        ),
        row(AgentsPopup, "i", "Show the running agent's info"),
        row(AgentsPopup, "E", "Edit the agent's config"),
        row(AgentsPopup, "x", "Exit the agent"),
        row(
            PopupForm,
            "Tab / Shift+Tab",
            "Go to the next or previous field",
        ),
        row(
            PopupForm,
            "Left / Right",
            "Change the choice in a select field",
        ),
        row(
            PopupForm,
            "Ctrl+S",
            "Save, or start the agent from its variables",
        ),
        row(
            PopupForm,
            "Delete",
            "Remove the item under the cursor from a list field",
        ),
        row(PopupForm, "Esc", "Cancel the form"),
        row(PopupDialog, "j / k / Up / Down", "Choose"),
        row(
            PopupDialog,
            "Enter",
            "Confirm the choice, or resume the saved session",
        ),
        row(PopupDialog, "Esc", "Back out without choosing"),
        row(SignIn, "Enter", "Sign in with the pasted code"),
        row(SignIn, "y", "Copy the sign-in link"),
        row(SignIn, "o", "Open the link in the browser again"),
        row(SignIn, "p", "Paste the code instead"),
        row(SignIn, "Ctrl+C", "Cancel the sign-in"),
        row(
            RunsScreen,
            "j / k / Up / Down",
            "Move the highlight, or scroll the full log",
        ),
        row(
            RunsScreen,
            "Tab / Shift+Tab",
            "Move to the next or previous pane; in the new-run box Tab completes",
        ),
        row(
            RunsScreen,
            "Enter",
            "Open the full log of the run, select the group, or queue the new run",
        ),
        row(
            RunsScreen,
            "Space",
            "Open the actions menu for the highlighted run or group",
        ),
        row(
            RunsScreen,
            "n",
            "Open the new-run box, prefilled with the group, agent and model",
        ),
        row(
            RunsScreen,
            "Ctrl+E",
            "In the new-run box, edit its text in $EDITOR",
        ),
        row(
            RunsScreen,
            "p / s",
            "Pause (freeze), or start or resume, the run or group",
        ),
        row(
            RunsScreen,
            "x / d",
            "Kill or remove the run or group, after a confirm",
        ),
        row(RunsScreen, "r", "Rerun the run as a new run"),
        row(RunsScreen, "i", "Show the run's details, or its log again"),
        row(RunsScreen, "S / e", "Stash or enqueue a waiting run"),
        row(
            RunsScreen,
            "Ctrl+N / Ctrl+P",
            "Scroll the log or details a line",
        ),
        row(
            RunsScreen,
            "PgUp / PgDn",
            "Scroll the log or details a page",
        ),
        row(
            RunsScreen,
            "+ / -",
            "Raise or lower the parallel limit of the group",
        ),
        row(
            RunsScreen,
            "a",
            "Show every finished run, or the last five of each group",
        ),
        row(RunsScreen, "/", "Filter the runs by label, prompt or agent"),
        row(RunsScreen, "f / End", "Follow the log again"),
        row(
            RunsScreen,
            "c",
            "In the menu or a confirm, put the action's .runs command in the composer",
        ),
        row(RunsScreen, "y / n", "In a confirm, do it or cancel"),
        row(RunsScreen, "?", "Show this help"),
        row(
            RunsScreen,
            "Esc / q",
            "Back out of the confirm, menu, filter or full log, else close the screen; Esc cancels the new-run box",
        ),
        row(RunsScreen, "Ctrl+C / Alt+R", "Close the runs screen"),
        row(KeyHelp, "j / k / Up / Down", "Scroll a line"),
        row(KeyHelp, "PgUp / PgDn", "Scroll a page"),
        row(KeyHelp, "Ctrl+D / Ctrl+U", "Scroll half a page down or up"),
        row(KeyHelp, "Mouse wheel", "Scroll"),
        row(KeyHelp, "? / q / Alt+Q / Esc / Ctrl+C", "Close the help"),
    ]
};

pub(crate) fn map_key(key: KeyEvent, ctx: &KeyContext) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    // A chord's letter is matched case-folded once here: with the kitty
    // protocol Ctrl+Shift+C arrives as an uppercase `C`.
    let code = lowercase(key.code);
    let searching = ctx.popup == Some(PopupKind::HistorySearch);
    // Job control and repaint are the terminal's, not the
    // modal's: they work the same whatever is on screen.
    match code {
        KeyCode::Char('z') if ctrl => return Action::Suspend,
        KeyCode::Char('l') if ctrl => return Action::ScheduleFrame,
        _ => {}
    }
    if ctx.leader_armed {
        return leader_key(key, code);
    }
    let modal = match ctx.layer() {
        Layer::Overlay(OverlayKind::Pager(mode)) => {
            return pager_key(key, code, mode, ctx.child_thread, ctx.question_pager);
        }
        Layer::Overlay(OverlayKind::Help) => return help_key(key, code),
        Layer::Overlay(OverlayKind::Tasks) => return tasks_key(key, code),
        Layer::Overlay(OverlayKind::Threads) => return threads_key(key, code),
        Layer::Overlay(OverlayKind::Todo { reason_open }) => {
            return todo_key(key, code, reason_open);
        }
        Layer::Overlay(OverlayKind::Notices) => return notices_key(key, code),
        Layer::Overlay(OverlayKind::Notice(focus)) => return notice_key(key, code, focus),
        Layer::Overlay(OverlayKind::Popup(pane) | OverlayKind::SignIn(pane)) => {
            return popup_key(key, code, pane);
        }
        Layer::Overlay(OverlayKind::Runs) => return Action::RunsKey(key),
        Layer::Modal(modal) => Some(modal),
        Layer::Band(_) | Layer::Composer => None,
    };
    // A question taller than its rows takes the paging keys before the
    // transcript can: it must be read to its end before it can be
    // approved.
    if modal.is_some() && ctx.question_overflows {
        // Ctrl+D and Ctrl+U stay with a text field, which edits with them.
        let has_field = matches!(
            modal,
            Some(
                ModalKind::Input
                    | ModalKind::Password
                    | ModalKind::Select {
                        custom_field_open: true,
                    }
            )
        );
        match code {
            KeyCode::PageUp if !alt => return Action::QuestionPage(-1),
            KeyCode::PageDown if !alt => return Action::QuestionPage(1),
            KeyCode::Up if shift => return Action::QuestionScroll(-1),
            KeyCode::Down if shift => return Action::QuestionScroll(1),
            KeyCode::Char('u') if ctrl && !has_field => return Action::QuestionHalfPage(-1),
            KeyCode::Char('d') if ctrl && !has_field => return Action::QuestionHalfPage(1),
            KeyCode::Char('t') if ctrl => return Action::OpenQuestionPager,
            _ => {}
        }
    }
    // Otherwise the keys that only move the view or copy from it work
    // under a modal too: a question waiting below does not stop the user
    // reading what came before it. Keys that act on a row stay with the
    // modal.
    match code {
        KeyCode::Char('x') if ctrl => return Action::ToggleTodo,
        KeyCode::Char('c') if alt && !ctrl && modal.is_none() && ctx.composer_selection => {
            return Action::CopyComposerSelection;
        }
        KeyCode::Char('c') if alt && !ctrl => return Action::CopyToolOutput,
        KeyCode::Char('u') if alt && !ctrl => return Action::ToggleRichView,
        KeyCode::PageUp if alt => return Action::TodoPage(-1),
        KeyCode::PageDown if alt => return Action::TodoPage(1),
        KeyCode::PageUp => return Action::ScrollPage(-1),
        KeyCode::PageDown => return Action::ScrollPage(1),
        KeyCode::Up if shift => return Action::ScrollLines(-1),
        KeyCode::Down if shift => return Action::ScrollLines(1),
        KeyCode::End if ctx.scrolled => return Action::ScrollToBottom,
        _ => {}
    }
    match modal {
        Some(ModalKind::Confirm { default, tool }) => {
            let answerable = ctx.idle_ok && ctx.question_fully_shown;
            match code {
                KeyCode::Esc => Action::Answer(PromptAnswer::Cancelled),
                KeyCode::Char('c') if ctrl => Action::Answer(PromptAnswer::Interrupted),
                // A confirm has no list or field for the arrows to move.
                KeyCode::Up if ctx.question_overflows => Action::QuestionScroll(-1),
                KeyCode::Down if ctx.question_overflows => Action::QuestionScroll(1),
                _ if !answerable => Action::Nothing,
                // An Alt chord is a composer binding (Alt+A opens the
                // notifications, Alt+Enter is a newline), so it never
                // answers a modal for the user.
                KeyCode::Enter if !alt => Action::Answer(PromptAnswer::Confirmed(default)),
                KeyCode::Char('y') if !ctrl && !alt => {
                    Action::Answer(PromptAnswer::Confirmed(true))
                }
                KeyCode::Char('n') if !ctrl && !alt => {
                    Action::Answer(PromptAnswer::Confirmed(false))
                }
                KeyCode::Char('a') if !ctrl && !alt && tool => Action::AnswerYesForSession,
                _ => Action::Nothing,
            }
        }
        Some(
            ModalKind::Input
            | ModalKind::Password
            | ModalKind::Select {
                custom_field_open: true,
            },
        ) => match code {
            KeyCode::Esc => Action::Answer(PromptAnswer::Cancelled),
            KeyCode::Char('c') if ctrl => Action::Answer(PromptAnswer::Interrupted),
            // The field is one line, so the composer's newline chords have
            // nothing to insert: Enter submits with Shift or Ctrl held too,
            // once the modal has settled. Alt+Enter, like every Alt chord,
            // never answers a modal. A gated or Alt Enter is swallowed
            // rather than typed.
            KeyCode::Enter if !(ctx.field_settled && ctx.question_fully_shown) => Action::Nothing,
            KeyCode::Enter if !alt => Action::SubmitModalInput,
            KeyCode::Enter => Action::Nothing,
            KeyCode::Char('j') if ctrl => Action::Nothing,
            KeyCode::Char('u') if ctrl => Action::DeleteToLineHead,
            KeyCode::Char('_' | '/' | '7') if ctrl => Action::Undo,
            KeyCode::Char('-') if ctrl && shift => Action::Undo,
            // The text area cuts a word on Alt+H as well as Ctrl+W, but
            // Zellij takes Alt+H even when locked, so it is swallowed
            // here and in the composer rather than offered.
            KeyCode::Char('h') if alt && !ctrl => Action::Nothing,
            _ => Action::ModalInput(key),
        },
        Some(
            ModalKind::Select {
                custom_field_open: false,
            }
            | ModalKind::Checkbox,
        ) => {
            let answerable = ctx.idle_ok && ctx.question_fully_shown;
            let checkbox = modal == Some(ModalKind::Checkbox);
            match code {
                KeyCode::Esc => Action::Answer(PromptAnswer::Cancelled),
                KeyCode::Char('c') if ctrl => Action::Answer(PromptAnswer::Interrupted),
                KeyCode::Up => Action::ModalMove(-1),
                KeyCode::Down => Action::ModalMove(1),
                _ if !answerable => Action::Nothing,
                // As under a confirm, no Alt chord answers.
                KeyCode::Char(' ') if checkbox && !alt => Action::ModalToggle,
                KeyCode::Enter if !alt => Action::SubmitModalChoice,
                KeyCode::Char('k') if !ctrl => Action::ModalMove(-1),
                KeyCode::Char('j') if !ctrl => Action::ModalMove(1),
                KeyCode::Char(digit @ '1'..='9') if !ctrl && !alt && !checkbox => {
                    Action::ModalJump(usize::from(digit as u8 - b'1'))
                }
                _ => Action::Nothing,
            }
        }
        None => match code {
            KeyCode::Char('t') if alt && !ctrl => Action::ToggleRoster,
            KeyCode::Char('s') if alt && !ctrl => Action::OpenThreads,
            KeyCode::Char('r') if alt && !ctrl => Action::ToggleRuns,
            KeyCode::Char('x') if alt && !ctrl => Action::ToggleTodoPopup,
            KeyCode::Char('m') if alt && !ctrl => toggle_mesh(),
            KeyCode::Char('z') if alt && !ctrl => Action::ToggleNoticeMute,
            KeyCode::Char('a') if alt && !ctrl => Action::OpenNotices,
            KeyCode::Char('o') if alt && !ctrl => Action::ArmLeader,
            KeyCode::Char('t') if ctrl => Action::OpenPager,
            // A band is the innermost thing open, so the quit chords
            // close it first, as Esc does.
            KeyCode::Char('c' | 'd') if ctrl && ctx.popup.is_some() => Action::ClosePopup,
            KeyCode::Char('c') if ctrl => {
                if ctx.turn_running {
                    Action::InterruptDroppingHeld
                } else if ctx.composer_empty {
                    Action::Quit
                } else {
                    Action::ClearComposer
                }
            }
            // Readline's split: EOF only on an empty line; with a draft the
            // chord reaches the textarea, which deletes forward.
            KeyCode::Char('d') if ctrl && ctx.composer_empty => Action::Quit,
            KeyCode::Up if ctrl => Action::FocusPrev,
            KeyCode::Down if ctrl => Action::FocusNext,
            KeyCode::Up if alt => Action::EditQueued,
            KeyCode::Esc if ctx.popup.is_some() => Action::ClosePopup,
            KeyCode::Up if ctx.popup.is_some() => Action::PaletteMove(-1),
            KeyCode::Down if ctx.popup.is_some() => Action::PaletteMove(1),
            KeyCode::Tab if ctx.popup.is_some() => Action::PaletteMove(1),
            KeyCode::BackTab if ctx.popup.is_some() => Action::PaletteMove(-1),
            // The bands that are not the palette have no draft under
            // them to take a newline: Enter accepts however it is held.
            KeyCode::Enter
                if matches!(
                    ctx.popup,
                    Some(PopupKind::HistorySearch | PopupKind::Rewind)
                ) =>
            {
                Action::PaletteAccept
            }
            // Nothing behind the search band would show the paste.
            KeyCode::Char('v') if (ctrl || alt) && searching => Action::Nothing,
            KeyCode::Char(_) if !ctrl && ctx.popup == Some(PopupKind::HistorySearch) => {
                match key.code {
                    KeyCode::Char(typed) => Action::PopupChar(typed),
                    _ => Action::Nothing,
                }
            }
            KeyCode::Backspace if ctx.popup == Some(PopupKind::HistorySearch) => {
                Action::PopupBackspace
            }
            // Interrupting the turn outranks a focused row; the focus
            // goes with it.
            KeyCode::Esc if ctx.turn_running => Action::Interrupt,
            KeyCode::Esc if ctx.command_running => Action::CancelCommand,
            KeyCode::Esc if ctx.focused => Action::ClearFocus,
            KeyCode::Esc if ctx.vi == Some(ViMode::Insert) => Action::ViNormal,
            KeyCode::Esc if ctx.composer_empty => Action::IdleEsc,
            KeyCode::Esc => Action::Nothing,
            KeyCode::Char('o') if ctrl => Action::OpenEditor,
            KeyCode::Char('r') if ctrl => Action::OpenHistorySearch,
            KeyCode::Char('v') if ctrl => Action::PasteImage,
            KeyCode::Char('v') if alt && !ctrl => Action::PasteImage,
            KeyCode::Char('j') if ctrl => Action::InsertNewline,
            KeyCode::Char('u') if ctrl => Action::DeleteToLineHead,
            // A legacy terminal sends Ctrl+_, Ctrl+/ and Ctrl+7 as one
            // byte, which crossterm reads as Ctrl+7. Under the kitty
            // protocol Ctrl+_ arrives as its unshifted key, Ctrl+Shift+-;
            // Ctrl+- without Shift is not bound.
            KeyCode::Char('_' | '/' | '7') if ctrl => Action::Undo,
            KeyCode::Char('-') if ctrl && shift => Action::Undo,
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                Action::InsertNewline
            }
            KeyCode::Enter if ctx.popup.is_some() => Action::PaletteAccept,
            KeyCode::Enter if ctx.focused && ctx.composer_empty => Action::ToggleFocused,
            KeyCode::Enter if ctx.turn_running => Action::QueueInput,
            KeyCode::Enter => Action::Submit,
            // On a longer draft the arrows move a line until the cursor is
            // on the edge line they would leave by.
            KeyCode::Up if ctx.cursor_on_first_line && key.modifiers.is_empty() => {
                Action::HistoryPrev
            }
            KeyCode::Down if ctx.cursor_on_last_line && key.modifiers.is_empty() => {
                Action::HistoryNext
            }
            // Readline's history chords follow the arrows: the history from
            // the edge line, the textarea's line moves elsewhere. Under a
            // band they stay the textarea's.
            KeyCode::Char('p' | 'n')
                if (code == KeyCode::Char('p') && ctx.cursor_on_first_line
                    || code == KeyCode::Char('n') && ctx.cursor_on_last_line)
                    && ctx.popup.is_none()
                    && key.modifiers == KeyModifiers::CONTROL =>
            {
                if code == KeyCode::Char('p') {
                    Action::HistoryPrev
                } else {
                    Action::HistoryNext
                }
            }
            KeyCode::Char('?') if !ctrl && !alt && ctx.question_mark_opens_help() => {
                Action::ToggleHelp
            }
            KeyCode::Char(_) if !ctrl && ctx.vi == Some(ViMode::Normal) => vi_normal(key.code),
            KeyCode::Char('h') if alt && !ctrl => Action::Nothing,
            _ => Action::ComposerInput(key),
        },
    }
}

/// Normal mode's letters, matched with their case: `a` and `A` differ.
/// A letter with no binding is swallowed, not typed.
fn vi_normal(code: KeyCode) -> Action {
    match code {
        KeyCode::Char('h') => Action::ViMotion(ViMotion::Back),
        KeyCode::Char('j') => Action::ViMotion(ViMotion::Down),
        KeyCode::Char('k') => Action::ViMotion(ViMotion::Up),
        KeyCode::Char('l') => Action::ViMotion(ViMotion::Forward),
        KeyCode::Char('w') => Action::ViMotion(ViMotion::WordForward),
        KeyCode::Char('b') => Action::ViMotion(ViMotion::WordBack),
        KeyCode::Char('0') => Action::ViMotion(ViMotion::Head),
        KeyCode::Char('$') => Action::ViMotion(ViMotion::End),
        KeyCode::Char('x') => Action::ViDeleteChar,
        KeyCode::Char('d') => Action::ViDeleteLine,
        KeyCode::Char('i') => Action::ViInsert { append: None },
        KeyCode::Char('a') => Action::ViInsert {
            append: Some(ViMotion::Forward),
        },
        KeyCode::Char('A') => Action::ViInsert {
            append: Some(ViMotion::End),
        },
        _ => Action::Nothing,
    }
}

/// The key help's keys: it scrolls and closes, nothing under it is
/// reached. Alt is ignored on purpose, so Alt+q closes like a bare q.
fn help_key(key: KeyEvent, code: KeyCode) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match code {
        KeyCode::Esc => Action::ToggleHelp,
        KeyCode::Char('c') if ctrl => Action::ToggleHelp,
        KeyCode::Char('d') if ctrl => Action::HelpHalfPage(1),
        KeyCode::Char('u') if ctrl => Action::HelpHalfPage(-1),
        _ if ctrl => Action::Nothing,
        KeyCode::Char('?' | 'q') => Action::ToggleHelp,
        KeyCode::Down | KeyCode::Char('j') => Action::HelpScroll(1),
        KeyCode::Up | KeyCode::Char('k') => Action::HelpScroll(-1),
        KeyCode::PageDown => Action::HelpPage(1),
        KeyCode::PageUp => Action::HelpPage(-1),
        _ => Action::Nothing,
    }
}

/// The tasks pop-up's keys: they act on the highlighted row, and nothing
/// under the pop-up is reached.
fn tasks_key(key: KeyEvent, code: KeyCode) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match code {
        KeyCode::Esc => Action::ToggleRoster,
        KeyCode::Char('c') if ctrl => Action::ToggleRoster,
        KeyCode::Char('d') if ctrl => Action::RosterHalfPage(1),
        KeyCode::Char('u') if ctrl => Action::RosterHalfPage(-1),
        KeyCode::Char('t') if ctrl => Action::OpenPager,
        KeyCode::Char('t') if alt => Action::ToggleRoster,
        KeyCode::Char('s') if alt && !ctrl => Action::OpenThreads,
        KeyCode::Char('q') if alt && !ctrl => Action::ToggleRoster,
        _ if ctrl || alt => Action::Nothing,
        KeyCode::Char('q') => Action::ToggleRoster,
        KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => Action::RosterMove(-1),
        KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => Action::RosterMove(1),
        KeyCode::Right | KeyCode::Char('l') => Action::RosterUnfold,
        KeyCode::Left | KeyCode::Char('h') => Action::RosterFold,
        KeyCode::Char(' ') => Action::RosterToggle,
        KeyCode::Enter => Action::RosterAnswer,
        KeyCode::Char('x') => Action::RosterCancel,
        KeyCode::Char('o') => Action::RosterOpen,
        KeyCode::Char('t') => Action::OpenThreads,
        _ => Action::Nothing,
    }
}

/// The todo pop-up's keys: they move the highlight, fold, scroll and
/// close, and nothing under it is reached. With the reason box open only
/// its close keys do anything.
fn todo_key(key: KeyEvent, code: KeyCode, reason_open: bool) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if reason_open {
        return match code {
            KeyCode::Enter | KeyCode::Esc => Action::TodoReasonClose,
            KeyCode::Char('c') if ctrl => Action::TodoReasonClose,
            KeyCode::Char('q' | 'x') if alt && !ctrl => Action::TodoReasonClose,
            KeyCode::Char('q') if !ctrl && !alt => Action::TodoReasonClose,
            _ => Action::Nothing,
        };
    }
    match code {
        KeyCode::Esc => Action::ToggleTodoPopup,
        KeyCode::Char('c') if ctrl => Action::ToggleTodoPopup,
        KeyCode::Char('d') if ctrl => Action::TodoPopupHalfPage(1),
        KeyCode::Char('u') if ctrl => Action::TodoPopupHalfPage(-1),
        KeyCode::Char('x') if alt && !ctrl => Action::ToggleTodoPopup,
        KeyCode::Char('q') if alt && !ctrl => Action::ToggleTodoPopup,
        _ if ctrl || alt => Action::Nothing,
        KeyCode::Char('q') => Action::ToggleTodoPopup,
        KeyCode::Down | KeyCode::Char('j') => Action::TodoPopupMove(1),
        KeyCode::Up | KeyCode::Char('k') => Action::TodoPopupMove(-1),
        KeyCode::Right | KeyCode::Char('l') => Action::TodoPopupUnfold,
        KeyCode::Left | KeyCode::Char('h') => Action::TodoPopupFold,
        KeyCode::Char(' ') => Action::TodoPopupToggleFold,
        KeyCode::Enter => Action::TodoPopupShowReason,
        KeyCode::PageDown => Action::TodoPopupPage(1),
        KeyCode::PageUp => Action::TodoPopupPage(-1),
        KeyCode::Home => Action::TodoPopupTop,
        KeyCode::End => Action::TodoPopupBottom,
        _ => Action::Nothing,
    }
}

/// The notifications list's keys: they move the selection and act on the
/// selected notification, and nothing under the list is reached. `D` is
/// told from `d` by the key as typed or by Shift.
fn notices_key(key: KeyEvent, code: KeyCode) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let upper = key.modifiers.contains(KeyModifiers::SHIFT)
        || matches!(key.code, KeyCode::Char(c) if c.is_ascii_uppercase());
    match code {
        KeyCode::Esc => Action::CloseNotices,
        KeyCode::Char('c') if ctrl => Action::CloseNotices,
        KeyCode::Char('a') if alt && !ctrl => Action::CloseNotices,
        KeyCode::Char('q') if alt && !ctrl => Action::CloseNotices,
        _ if ctrl || alt => Action::Nothing,
        KeyCode::Char('q') => Action::CloseNotices,
        KeyCode::Down | KeyCode::Char('j') => Action::NoticesMove(1),
        KeyCode::Up | KeyCode::Char('k') => Action::NoticesMove(-1),
        KeyCode::PageDown => Action::NoticesPage(1),
        KeyCode::PageUp => Action::NoticesPage(-1),
        KeyCode::Enter => Action::OpenNotice,
        KeyCode::Char('d') if upper => Action::DismissAllNotices,
        KeyCode::Char('d') => Action::DismissNotice,
        _ => Action::Nothing,
    }
}

/// An opened notification's keys. With the focus on the list beside it
/// they move the list's selection, which the notification follows; `c`,
/// `d` and `D` act from either side. `D` is told from `d` as in the list.
fn notice_key(key: KeyEvent, code: KeyCode, focus: NoticeFocus) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let upper = key.modifiers.contains(KeyModifiers::SHIFT)
        || matches!(key.code, KeyCode::Char(c) if c.is_ascii_uppercase());
    match code {
        KeyCode::Esc => Action::CloseNotice,
        KeyCode::Char('c') if ctrl => Action::CloseNotice,
        KeyCode::Char('q') if alt && !ctrl => Action::CloseNotice,
        _ if ctrl || alt => Action::Nothing,
        KeyCode::Char('q') => Action::CloseNotice,
        KeyCode::Char('c') => Action::NoticeToComposer,
        KeyCode::Char('d') if upper => Action::DismissAllNotices,
        KeyCode::Char('d') => Action::DismissNotice,
        _ => match focus {
            NoticeFocus::Body => match code {
                KeyCode::Down | KeyCode::Char('j') => Action::NoticeScroll(1),
                KeyCode::Up | KeyCode::Char('k') => Action::NoticeScroll(-1),
                KeyCode::PageDown => Action::NoticePage(1),
                KeyCode::PageUp => Action::NoticePage(-1),
                KeyCode::Tab | KeyCode::Left | KeyCode::Char('h') => Action::FocusNoticeList,
                _ => Action::Nothing,
            },
            NoticeFocus::List => match code {
                KeyCode::Down | KeyCode::Char('j') => Action::NoticesMove(1),
                KeyCode::Up | KeyCode::Char('k') => Action::NoticesMove(-1),
                KeyCode::PageDown => Action::NoticesPage(1),
                KeyCode::PageUp => Action::NoticesPage(-1),
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => Action::FocusNoticeBody,
                _ => Action::Nothing,
            },
        },
    }
}

/// A pop-up's keys: Ctrl+C and Alt+Q close it from any pane, and a
/// lower-case `q` closes it too unless a filter or form field has the
/// focus, which types it. Alt+M toggles the mesh screen from any pane.
/// Esc goes to the pop-up from any pane, so it can clear a filter or
/// leave a field before it closes. `?` opens the key help outside a
/// field. A field also gets the Ctrl chords, Ctrl+S for a form's save
/// among them. Outside a field, `j` and `k` move down and up like the
/// arrows, but on a page, which has no list, they are actions. The rest,
/// a capital `Q` included, go to the pop-up, and nothing under it is
/// reached. A letter keeps its case, told by the key as typed or by Shift.
fn popup_key(key: KeyEvent, code: KeyCode, pane: PopupPane) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let upper = key.modifiers.contains(KeyModifiers::SHIFT)
        || matches!(key.code, KeyCode::Char(c) if c.is_ascii_uppercase());
    let typing = matches!(pane, PopupPane::Filter | PopupPane::Form);
    let moves = pane != PopupPane::Page;
    let popup_key = match code {
        KeyCode::Esc => PopupKey::Esc,
        KeyCode::F(_) => return Action::Nothing,
        KeyCode::Char('c') if ctrl => return Action::PopupClose,
        KeyCode::Char('q') if alt && !ctrl => return Action::PopupClose,
        KeyCode::Char('m') if alt && !ctrl => return toggle_mesh(),
        _ if alt || (ctrl && !typing) => return Action::Nothing,
        KeyCode::Char('q') if !typing && !upper => return Action::PopupClose,
        KeyCode::Char('?') if !typing => return Action::ToggleHelp,
        KeyCode::Up => PopupKey::Up,
        KeyCode::Down => PopupKey::Down,
        KeyCode::PageUp => PopupKey::PageUp,
        KeyCode::PageDown => PopupKey::PageDown,
        KeyCode::Left => PopupKey::Left,
        KeyCode::Right => PopupKey::Right,
        KeyCode::Enter => PopupKey::Enter,
        KeyCode::Tab => PopupKey::Tab,
        KeyCode::BackTab => PopupKey::BackTab,
        _ if typing => PopupKey::Text(key),
        KeyCode::Char('j') if moves && !upper => PopupKey::Down,
        KeyCode::Char('k') if moves && !upper => PopupKey::Up,
        KeyCode::Char(' ') => PopupKey::Space,
        KeyCode::Char('/') => PopupKey::Filter,
        KeyCode::Char(c) if upper => PopupKey::Act(c.to_ascii_uppercase()),
        KeyCode::Char(c) => PopupKey::Act(c),
        _ => return Action::Nothing,
    };
    Action::PopupInput(popup_key)
}

/// Alt+M's action, from the composer and from inside any pop-up.
const fn toggle_mesh() -> Action {
    Action::TogglePopup(PopupId::Mesh)
}

/// The key after Alt+O: an area's letter opens its pop-up, Alt+O again
/// the one opened last, and any other key backs out doing nothing else.
fn leader_key(key: KeyEvent, code: KeyCode) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let id = match code {
        KeyCode::Esc => return Action::DisarmLeader,
        KeyCode::Char('o') if alt && !ctrl => return Action::OpenLastPopup,
        _ if ctrl || alt => return Action::Nothing,
        KeyCode::Char('a') => PopupId::Agents,
        KeyCode::Char('s') => PopupId::Sessions,
        KeyCode::Char('o') => PopupId::Models,
        KeyCode::Char('r') => PopupId::Roles,
        KeyCode::Char('g') => PopupId::Rags,
        KeyCode::Char('t') => PopupId::Tools,
        KeyCode::Char('k') => PopupId::Skills,
        KeyCode::Char('m') => PopupId::Mcp,
        KeyCode::Char('v') => PopupId::Vault,
        KeyCode::Char('c') => PopupId::Clients,
        KeyCode::Char('e') => PopupId::Mesh,
        _ => return Action::Nothing,
    };
    Action::OpenPopup(id)
}

/// The pager's keys: less's motions over the text, a find field, Tab
/// for the threads pop-up, and over a child's thread the transcript's
/// fold keys. `code` is the case-folded key; `G` and `N` are told from
/// `g` and `n` by the key as typed or by Shift. Browse ignores Alt on
/// purpose but for Alt+c over a child's thread, so Alt+q closes like a
/// bare q.
fn pager_key(
    key: KeyEvent,
    code: KeyCode,
    mode: PagerMode,
    child_thread: bool,
    question_pager: bool,
) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let upper = key.modifiers.contains(KeyModifiers::SHIFT)
        || matches!(key.code, KeyCode::Char(c) if c.is_ascii_uppercase());
    match mode {
        PagerMode::Find => match code {
            KeyCode::Esc => Action::PagerFindCancel,
            KeyCode::Char('c') if ctrl => Action::PagerFindCancel,
            KeyCode::Enter => Action::PagerFindSubmit,
            KeyCode::Backspace => Action::PagerFindBackspace,
            KeyCode::Char(_) if !ctrl => match key.code {
                KeyCode::Char(typed) => Action::PagerFindChar(typed),
                _ => Action::Nothing,
            },
            _ => Action::Nothing,
        },
        PagerMode::Browse => match code {
            KeyCode::Esc => Action::ClosePager,
            KeyCode::Char('c' | 't') if ctrl => Action::ClosePager,
            KeyCode::Char('d') if ctrl => Action::PagerHalfPage(1),
            KeyCode::Char('u') if ctrl => Action::PagerHalfPage(-1),
            KeyCode::Up if ctrl && child_thread => Action::PagerFocusPrev,
            KeyCode::Down if ctrl && child_thread => Action::PagerFocusNext,
            _ if ctrl => Action::Nothing,
            KeyCode::Char('q') => Action::ClosePager,
            KeyCode::Enter if child_thread => Action::PagerToggleFocused,
            KeyCode::Char('c') if alt && child_thread => Action::CopyToolOutput,
            KeyCode::Down | KeyCode::Char('j') => Action::PagerScroll(1),
            KeyCode::Up | KeyCode::Char('k') => Action::PagerScroll(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => Action::PagerPage(1),
            KeyCode::PageUp => Action::PagerPage(-1),
            KeyCode::Home => Action::PagerTop,
            KeyCode::End => Action::PagerBottom,
            KeyCode::Char('g') if upper => Action::PagerBottom,
            KeyCode::Char('g') => Action::PagerTop,
            KeyCode::Char('/') => Action::PagerFindOpen,
            KeyCode::Char('n') => Action::PagerFindNext { forward: !upper },
            KeyCode::Tab if !question_pager => Action::OpenThreads,
            _ => Action::Nothing,
        },
    }
}

/// The threads pop-up's keys: they move the highlight and fold the tree,
/// and nothing under the pop-up is reached.
fn threads_key(key: KeyEvent, code: KeyCode) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match code {
        KeyCode::Esc | KeyCode::Tab => Action::CloseThreadPicker,
        KeyCode::Char('c') if ctrl => Action::CloseThreadPicker,
        KeyCode::Char('d') if ctrl => Action::ThreadPickerHalfPage(1),
        KeyCode::Char('u') if ctrl => Action::ThreadPickerHalfPage(-1),
        KeyCode::Char('q') if alt && !ctrl => Action::CloseThreadPicker,
        _ if ctrl || alt => Action::Nothing,
        KeyCode::Char('q') => Action::CloseThreadPicker,
        KeyCode::Up | KeyCode::Char('k') => Action::ThreadPickerMove(-1),
        KeyCode::Down | KeyCode::Char('j') => Action::ThreadPickerMove(1),
        KeyCode::Right | KeyCode::Char('l') => Action::ThreadPickerUnfold,
        KeyCode::Left | KeyCode::Char('h') => Action::ThreadPickerFold,
        KeyCode::Char(' ') => Action::ThreadPickerToggle,
        // `o` opens, as in the tasks pop-up.
        KeyCode::Enter | KeyCode::Char('o') => Action::ThreadPickerChoose,
        _ => Action::Nothing,
    }
}

/// A hotkey answers the same with Shift or caps lock held.
fn lowercase(code: KeyCode) -> KeyCode {
    match code {
        KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CommandPrefix;
    use crate::tui::composer::Composer;

    fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn ctrl(c: char) -> KeyEvent {
        press(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn plain(code: KeyCode) -> KeyEvent {
        press(code, KeyModifiers::NONE)
    }

    const IDLE: KeyContext = KeyContext {
        turn_running: false,
        command_running: false,
        composer_empty: true,
        cursor_on_first_line: true,
        cursor_on_last_line: true,
        modal: None,
        idle_ok: true,
        field_settled: true,
        question_fully_shown: true,
        question_overflows: false,
        scrolled: false,
        focused: false,
        popup: None,
        vi: None,
        overlay: None,
        child_thread: false,
        question_pager: false,
        composer_selection: false,
        leader_armed: false,
    };

    #[test]
    fn interrupt_and_quit_follow_the_turn_and_composer_state() {
        let typing = KeyContext {
            composer_empty: false,
            ..IDLE
        };
        let running = KeyContext {
            turn_running: true,
            ..IDLE
        };
        let command_left_running = KeyContext {
            command_running: true,
            focused: true,
            ..IDLE
        };
        let running_vi_insert = KeyContext {
            vi: Some(ViMode::Insert),
            ..running
        };
        let running_with = |popup: PopupKind| KeyContext {
            popup: Some(popup),
            ..running
        };
        let under = |modal: ModalKind| KeyContext {
            modal: Some(modal),
            ..running
        };
        let cancelled = Action::Answer(PromptAnswer::Cancelled);
        let cases = [
            (ctrl('c'), IDLE, Action::Quit),
            (ctrl('c'), typing, Action::ClearComposer),
            (ctrl('c'), running, Action::InterruptDroppingHeld),
            (ctrl('d'), IDLE, Action::Quit),
            (ctrl('d'), typing, Action::ComposerInput(ctrl('d'))),
            (ctrl('d'), running, Action::Quit),
            (plain(KeyCode::Esc), IDLE, Action::IdleEsc),
            (
                plain(KeyCode::Esc),
                command_left_running,
                Action::CancelCommand,
            ),
            (plain(KeyCode::Esc), typing, Action::Nothing),
            (plain(KeyCode::Esc), running, Action::Interrupt),
            (plain(KeyCode::Esc), running_vi_insert, Action::Interrupt),
            (
                plain(KeyCode::Esc),
                running_with(PopupKind::Palette),
                Action::ClosePopup,
            ),
            (
                plain(KeyCode::Esc),
                running_with(PopupKind::Rewind),
                Action::ClosePopup,
            ),
            (
                plain(KeyCode::Esc),
                running_with(PopupKind::HistorySearch),
                Action::ClosePopup,
            ),
            (
                plain(KeyCode::Esc),
                under(ModalKind::Confirm {
                    default: true,
                    tool: true,
                }),
                cancelled.clone(),
            ),
            (
                plain(KeyCode::Esc),
                under(ModalKind::Input),
                cancelled.clone(),
            ),
            (
                plain(KeyCode::Esc),
                under(ModalKind::Select {
                    custom_field_open: false,
                }),
                cancelled.clone(),
            ),
            (
                plain(KeyCode::Esc),
                under(ModalKind::Select {
                    custom_field_open: true,
                }),
                cancelled.clone(),
            ),
            (
                plain(KeyCode::Esc),
                under(ModalKind::Checkbox),
                cancelled.clone(),
            ),
            (plain(KeyCode::Esc), under(ModalKind::Password), cancelled),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// Esc closes the question; Ctrl-C closes it as an interrupt, in every
    /// modal kind, so a caller that carries on after a cancel can still
    /// stop on Ctrl-C.
    #[test]
    fn esc_cancels_and_ctrl_c_interrupts_every_modal() {
        for modal in [
            ModalKind::Confirm {
                default: false,
                tool: true,
            },
            ModalKind::Confirm {
                default: true,
                tool: false,
            },
            ModalKind::Input,
            ModalKind::Password,
            ModalKind::Select {
                custom_field_open: false,
            },
            ModalKind::Select {
                custom_field_open: true,
            },
            ModalKind::Checkbox,
        ] {
            let ctx = KeyContext {
                modal: Some(modal),
                ..IDLE
            };
            assert_eq!(
                map_key(plain(KeyCode::Esc), &ctx),
                Action::Answer(PromptAnswer::Cancelled),
                "{modal:?}"
            );
            assert_eq!(
                map_key(ctrl('c'), &ctx),
                Action::Answer(PromptAnswer::Interrupted),
                "{modal:?}"
            );
        }
    }

    /// Under the kitty protocol a chord held with Shift arrives with an
    /// uppercase letter; the chord still matches, in every mode.
    #[test]
    fn chords_match_with_shift_held() {
        let shifted = |c: char| {
            press(
                KeyCode::Char(c),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            )
        };
        let running = KeyContext {
            turn_running: true,
            ..IDLE
        };
        assert_eq!(
            map_key(shifted('C'), &running),
            Action::InterruptDroppingHeld
        );
        assert_eq!(map_key(shifted('D'), &IDLE), Action::Quit);
        assert_eq!(map_key(shifted('L'), &IDLE), Action::ScheduleFrame);
        assert_eq!(map_key(shifted('Z'), &IDLE), Action::Suspend);
        assert_eq!(map_key(shifted('J'), &IDLE), Action::InsertNewline);
        assert_eq!(map_key(shifted('O'), &IDLE), Action::OpenEditor);
    }

    /// Ctrl+_ as a kitty-protocol terminal reports it: the unshifted key
    /// with Shift held.
    fn kitty_ctrl_underscore() -> KeyEvent {
        press(
            KeyCode::Char('-'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )
    }

    #[test]
    fn kitty_ctrl_underscore_undoes_and_ctrl_minus_does_not() {
        for ctx in [IDLE, INPUT] {
            assert_eq!(
                map_key(kitty_ctrl_underscore(), &ctx),
                Action::Undo,
                "{ctx:?}"
            );
            assert_ne!(map_key(ctrl('-'), &ctx), Action::Undo, "{ctx:?}");
        }
    }

    #[test]
    fn composer_keys() {
        let running = KeyContext {
            turn_running: true,
            ..IDLE
        };
        let cases = [
            (plain(KeyCode::Enter), IDLE, Action::Submit),
            (plain(KeyCode::Enter), running, Action::QueueInput),
            (
                press(KeyCode::Enter, KeyModifiers::SHIFT),
                IDLE,
                Action::InsertNewline,
            ),
            (
                press(KeyCode::Enter, KeyModifiers::ALT),
                IDLE,
                Action::InsertNewline,
            ),
            (ctrl('j'), IDLE, Action::InsertNewline),
            (ctrl('z'), IDLE, Action::Suspend),
            (ctrl('o'), IDLE, Action::OpenEditor),
            (ctrl('o'), running, Action::OpenEditor),
            (ctrl('l'), IDLE, Action::ScheduleFrame),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
        let typed = plain(KeyCode::Char('x'));
        assert_eq!(map_key(typed, &IDLE), Action::ComposerInput(typed));
        assert_eq!(map_key(typed, &running), Action::ComposerInput(typed));
    }

    /// Enter during a turn holds the line; a modal or a popup up at the
    /// time keeps Enter for itself. Alt+Up takes a held line back whether
    /// or not a turn runs.
    #[test]
    fn queued_input_keys() {
        let running = KeyContext {
            turn_running: true,
            composer_empty: false,
            ..IDLE
        };
        let alt_up = press(KeyCode::Up, KeyModifiers::ALT);
        let cases = [
            (plain(KeyCode::Enter), running, Action::QueueInput),
            (alt_up, IDLE, Action::EditQueued),
            (alt_up, running, Action::EditQueued),
            (
                plain(KeyCode::Enter),
                KeyContext {
                    popup: Some(PopupKind::Palette),
                    ..running
                },
                Action::PaletteAccept,
            ),
            (
                plain(KeyCode::Enter),
                KeyContext {
                    modal: Some(ModalKind::Confirm {
                        default: false,
                        tool: false,
                    }),
                    ..running
                },
                Action::Answer(PromptAnswer::Confirmed(false)),
            ),
            (
                plain(KeyCode::Enter),
                KeyContext {
                    modal: Some(ModalKind::Input),
                    ..running
                },
                Action::SubmitModalInput,
            ),
            (plain(KeyCode::Up), running, Action::HistoryPrev),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// With the palette open the list keys and Esc go to it, whatever
    /// the turn or the focus is doing, and the quit chords close it
    /// before they can quit or interrupt; typing still reaches the
    /// composer and the view keys still move the transcript.
    #[test]
    fn popup_keys() {
        let popup = KeyContext {
            popup: Some(PopupKind::Palette),
            composer_empty: false,
            ..IDLE
        };
        let running = KeyContext {
            turn_running: true,
            ..popup
        };
        let focused = KeyContext {
            focused: true,
            ..popup
        };
        let cases = [
            (plain(KeyCode::Esc), popup, Action::ClosePopup),
            (plain(KeyCode::Esc), running, Action::ClosePopup),
            (plain(KeyCode::Esc), focused, Action::ClosePopup),
            (ctrl('c'), popup, Action::ClosePopup),
            (ctrl('c'), running, Action::ClosePopup),
            (ctrl('d'), popup, Action::ClosePopup),
            (plain(KeyCode::Up), popup, Action::PaletteMove(-1)),
            (plain(KeyCode::Down), popup, Action::PaletteMove(1)),
            (plain(KeyCode::Tab), popup, Action::PaletteMove(1)),
            (plain(KeyCode::BackTab), popup, Action::PaletteMove(-1)),
            (plain(KeyCode::Enter), popup, Action::PaletteAccept),
            (plain(KeyCode::Enter), running, Action::PaletteAccept),
            (
                press(KeyCode::Enter, KeyModifiers::SHIFT),
                popup,
                Action::InsertNewline,
            ),
            (
                press(KeyCode::Up, KeyModifiers::SHIFT),
                popup,
                Action::ScrollLines(-1),
            ),
            (
                press(KeyCode::Up, KeyModifiers::CONTROL),
                popup,
                Action::FocusPrev,
            ),
            (
                plain(KeyCode::Tab),
                IDLE,
                Action::ComposerInput(plain(KeyCode::Tab)),
            ),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
        let typed = plain(KeyCode::Char('x'));
        assert_eq!(map_key(typed, &popup), Action::ComposerInput(typed));
    }

    /// The plain arrows walk the history on a one-line composer; a
    /// multi-line draft keeps them for its own cursor except Up on its
    /// top line and Down on its bottom line, plain or under vi. A
    /// modifier (Alt+Up edits the queue) keeps them too.
    #[test]
    fn single_line_arrows_walk_the_history() {
        let multi_line = MULTI_LINE;
        let top_line = MULTI_LINE_TOP;
        let bottom_line = MULTI_LINE_BOTTOM;
        let running = KeyContext {
            turn_running: true,
            ..IDLE
        };
        let typing = KeyContext {
            composer_empty: false,
            ..IDLE
        };
        let cases = [
            (plain(KeyCode::Up), IDLE, Action::HistoryPrev),
            (plain(KeyCode::Down), IDLE, Action::HistoryNext),
            (plain(KeyCode::Up), typing, Action::HistoryPrev),
            (plain(KeyCode::Up), running, Action::HistoryPrev),
            (
                plain(KeyCode::Up),
                multi_line,
                Action::ComposerInput(plain(KeyCode::Up)),
            ),
            (
                plain(KeyCode::Down),
                multi_line,
                Action::ComposerInput(plain(KeyCode::Down)),
            ),
            (plain(KeyCode::Up), top_line, Action::HistoryPrev),
            (
                plain(KeyCode::Down),
                top_line,
                Action::ComposerInput(plain(KeyCode::Down)),
            ),
            (plain(KeyCode::Down), bottom_line, Action::HistoryNext),
            (
                plain(KeyCode::Up),
                bottom_line,
                Action::ComposerInput(plain(KeyCode::Up)),
            ),
            (ctrl('p'), top_line, Action::HistoryPrev),
            (ctrl('n'), bottom_line, Action::HistoryNext),
            (
                press(KeyCode::Up, KeyModifiers::SHIFT),
                top_line,
                Action::ScrollLines(-1),
            ),
            (
                press(KeyCode::Up, KeyModifiers::ALT),
                IDLE,
                Action::EditQueued,
            ),
            (ctrl('r'), IDLE, Action::OpenHistorySearch),
            (ctrl('r'), running, Action::OpenHistorySearch),
            (ctrl('r'), multi_line, Action::OpenHistorySearch),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
        for mode in [ViMode::Insert, ViMode::Normal] {
            let vi = |ctx: KeyContext| KeyContext {
                vi: Some(mode),
                ..ctx
            };
            let cases = [
                (plain(KeyCode::Up), vi(top_line), Action::HistoryPrev),
                (plain(KeyCode::Down), vi(bottom_line), Action::HistoryNext),
                (
                    plain(KeyCode::Up),
                    vi(multi_line),
                    Action::ComposerInput(plain(KeyCode::Up)),
                ),
                (
                    plain(KeyCode::Down),
                    vi(top_line),
                    Action::ComposerInput(plain(KeyCode::Down)),
                ),
            ];
            for (key, ctx, expected) in cases {
                assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
            }
        }
    }

    /// Ctrl+P and Ctrl+N do what Up and Down do in the composer: the
    /// history on a one-line draft and from a longer one's edge line, a
    /// line move elsewhere inside it; under a band, in a modal or in the
    /// transcript view they keep the meaning they had.
    #[test]
    fn ctrl_p_and_ctrl_n_walk_the_history_like_the_arrows() {
        let running = KeyContext {
            turn_running: true,
            ..IDLE
        };
        let vi_normal = KeyContext {
            vi: Some(ViMode::Normal),
            ..IDLE
        };
        for ctx in [IDLE, TYPING, running, VI_INSERT, vi_normal] {
            for (chord, arrow) in [('p', KeyCode::Up), ('n', KeyCode::Down)] {
                assert_eq!(
                    map_key(ctrl(chord), &ctx),
                    map_key(plain(arrow), &ctx),
                    "Ctrl+{chord} in {ctx:?}"
                );
            }
        }
        let multi_line_cases = [
            (ctrl('p'), MULTI_LINE, Action::ComposerInput(ctrl('p'))),
            (ctrl('n'), MULTI_LINE, Action::ComposerInput(ctrl('n'))),
            (ctrl('p'), MULTI_LINE_TOP, Action::HistoryPrev),
            (ctrl('n'), MULTI_LINE_TOP, Action::ComposerInput(ctrl('n'))),
            (
                ctrl('p'),
                MULTI_LINE_BOTTOM,
                Action::ComposerInput(ctrl('p')),
            ),
            (ctrl('n'), MULTI_LINE_BOTTOM, Action::HistoryNext),
        ];
        for (key, ctx, expected) in multi_line_cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
            let arrow = if key == ctrl('p') {
                KeyCode::Up
            } else {
                KeyCode::Down
            };
            let arrow_action = match expected {
                Action::ComposerInput(_) => Action::ComposerInput(plain(arrow)),
                history => history,
            };
            assert_eq!(
                map_key(plain(arrow), &ctx),
                arrow_action,
                "{arrow:?} in {ctx:?}"
            );
        }
        let cases = [
            (ctrl('p'), PALETTE, Action::ComposerInput(ctrl('p'))),
            (ctrl('n'), PALETTE, Action::ComposerInput(ctrl('n'))),
            (ctrl('p'), BROWSE, Action::Nothing),
            (ctrl('n'), BROWSE, Action::Nothing),
            (ctrl('n'), PICKER, Action::Nothing),
            (ctrl('p'), CONFIRM, Action::Nothing),
            (ctrl('n'), CONFIRM, Action::Nothing),
            (ctrl('p'), INPUT, Action::ModalInput(ctrl('p'))),
            (ctrl('n'), INPUT, Action::ModalInput(ctrl('n'))),
            (ctrl('p'), SEARCH, Action::ComposerInput(ctrl('p'))),
            (ctrl('n'), SEARCH, Action::ComposerInput(ctrl('n'))),
            (ctrl('p'), REWIND, Action::ComposerInput(ctrl('p'))),
            (ctrl('n'), REWIND, Action::ComposerInput(ctrl('n'))),
            (
                press(
                    KeyCode::Char('p'),
                    KeyModifiers::CONTROL | KeyModifiers::ALT,
                ),
                IDLE,
                Action::ComposerInput(press(
                    KeyCode::Char('p'),
                    KeyModifiers::CONTROL | KeyModifiers::ALT,
                )),
            ),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// With the search band open the letters and Backspace edit its
    /// filter, Enter takes the highlighted entry however it is held and
    /// the paste keys do nothing; the rewind picker types into the
    /// composer instead.
    #[test]
    fn history_search_and_rewind_popup_keys() {
        let search = KeyContext {
            popup: Some(PopupKind::HistorySearch),
            ..IDLE
        };
        let scrolled_search = KeyContext {
            scrolled: true,
            ..search
        };
        let rewind = KeyContext {
            popup: Some(PopupKind::Rewind),
            ..IDLE
        };
        let shifted_g = press(KeyCode::Char('G'), KeyModifiers::SHIFT);
        let cases = [
            (plain(KeyCode::Char('g')), search, Action::PopupChar('g')),
            (shifted_g, search, Action::PopupChar('G')),
            (shifted_g, scrolled_search, Action::PopupChar('G')),
            (plain(KeyCode::Char(' ')), search, Action::PopupChar(' ')),
            (plain(KeyCode::Backspace), search, Action::PopupBackspace),
            (plain(KeyCode::Enter), search, Action::PaletteAccept),
            (
                press(KeyCode::Enter, KeyModifiers::SHIFT),
                search,
                Action::PaletteAccept,
            ),
            (plain(KeyCode::Up), search, Action::PaletteMove(-1)),
            (plain(KeyCode::Down), search, Action::PaletteMove(1)),
            (plain(KeyCode::Esc), search, Action::ClosePopup),
            (ctrl('r'), search, Action::OpenHistorySearch),
            (ctrl('v'), search, Action::Nothing),
            (
                press(KeyCode::Char('v'), KeyModifiers::ALT),
                search,
                Action::Nothing,
            ),
            (ctrl('c'), search, Action::ClosePopup),
            (ctrl('d'), search, Action::ClosePopup),
            (plain(KeyCode::Enter), rewind, Action::PaletteAccept),
            (plain(KeyCode::Up), rewind, Action::PaletteMove(-1)),
            (plain(KeyCode::Down), rewind, Action::PaletteMove(1)),
            (plain(KeyCode::Esc), rewind, Action::ClosePopup),
            (ctrl('c'), rewind, Action::ClosePopup),
            (
                plain(KeyCode::Char('g')),
                rewind,
                Action::ComposerInput(plain(KeyCode::Char('g'))),
            ),
            (
                plain(KeyCode::Backspace),
                rewind,
                Action::ComposerInput(plain(KeyCode::Backspace)),
            ),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// Insert mode is the emacs table but for Esc, which enters normal
    /// mode when nothing outranks it: a popup, a focused row and a
    /// running turn each still take the Esc first.
    #[test]
    fn vi_insert_keys() {
        let insert = KeyContext {
            vi: Some(ViMode::Insert),
            composer_empty: false,
            ..IDLE
        };
        let empty = KeyContext {
            composer_empty: true,
            ..insert
        };
        let running = KeyContext {
            turn_running: true,
            ..insert
        };
        let focused = KeyContext {
            focused: true,
            ..insert
        };
        let popup = KeyContext {
            popup: Some(PopupKind::Palette),
            ..insert
        };
        let typed = plain(KeyCode::Char('x'));
        let cases = [
            (plain(KeyCode::Esc), insert, Action::ViNormal),
            (plain(KeyCode::Esc), empty, Action::ViNormal),
            (plain(KeyCode::Esc), running, Action::Interrupt),
            (plain(KeyCode::Esc), focused, Action::ClearFocus),
            (plain(KeyCode::Esc), popup, Action::ClosePopup),
            (typed, insert, Action::ComposerInput(typed)),
            (
                plain(KeyCode::Char('j')),
                insert,
                Action::ComposerInput(plain(KeyCode::Char('j'))),
            ),
            (plain(KeyCode::Enter), insert, Action::Submit),
            (plain(KeyCode::Up), insert, Action::HistoryPrev),
            (ctrl('c'), insert, Action::ClearComposer),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// Normal mode's letters move, delete and re-enter insert; the rest
    /// are swallowed. Enter submits as in insert, Esc keeps the usual
    /// meanings, and the chords stay the chords.
    #[test]
    fn vi_normal_keys() {
        let normal = KeyContext {
            vi: Some(ViMode::Normal),
            composer_empty: false,
            ..IDLE
        };
        let empty = KeyContext {
            composer_empty: true,
            ..normal
        };
        let running = KeyContext {
            turn_running: true,
            ..normal
        };
        let letter = |c: char| plain(KeyCode::Char(c));
        let cases = [
            (letter('h'), normal, Action::ViMotion(ViMotion::Back)),
            (letter('j'), normal, Action::ViMotion(ViMotion::Down)),
            (letter('k'), normal, Action::ViMotion(ViMotion::Up)),
            (letter('l'), normal, Action::ViMotion(ViMotion::Forward)),
            (letter('w'), normal, Action::ViMotion(ViMotion::WordForward)),
            (letter('b'), normal, Action::ViMotion(ViMotion::WordBack)),
            (letter('0'), normal, Action::ViMotion(ViMotion::Head)),
            (letter('$'), normal, Action::ViMotion(ViMotion::End)),
            (letter('x'), normal, Action::ViDeleteChar),
            (letter('d'), normal, Action::ViDeleteLine),
            (letter('i'), normal, Action::ViInsert { append: None }),
            (
                letter('a'),
                normal,
                Action::ViInsert {
                    append: Some(ViMotion::Forward),
                },
            ),
            (
                press(KeyCode::Char('A'), KeyModifiers::SHIFT),
                normal,
                Action::ViInsert {
                    append: Some(ViMotion::End),
                },
            ),
            (letter('q'), normal, Action::Nothing),
            (letter('H'), normal, Action::Nothing),
            (plain(KeyCode::Enter), normal, Action::Submit),
            (plain(KeyCode::Enter), running, Action::QueueInput),
            (plain(KeyCode::Esc), normal, Action::Nothing),
            (plain(KeyCode::Esc), empty, Action::IdleEsc),
            (plain(KeyCode::Esc), running, Action::Interrupt),
            (ctrl('c'), normal, Action::ClearComposer),
            (ctrl('j'), normal, Action::InsertNewline),
            (ctrl('r'), normal, Action::OpenHistorySearch),
            (plain(KeyCode::Up), normal, Action::HistoryPrev),
            (
                plain(KeyCode::Backspace),
                normal,
                Action::ComposerInput(plain(KeyCode::Backspace)),
            ),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// The transcript's keys: Ctrl+X, the page and Shift+arrow scrolls and
    /// the Ctrl+arrow focus walk work whatever the turn is doing; End
    /// goes to the view only while it is scrolled, and Shift+G is always
    /// typed; Enter goes to a focused row while the composer is empty,
    /// Esc while no turn runs.
    /// The plain arrows of a multi-line draft and Tab stay the
    /// composer's.
    #[test]
    fn transcript_keys() {
        let running = KeyContext {
            turn_running: true,
            ..IDLE
        };
        let scrolled = KeyContext {
            scrolled: true,
            ..IDLE
        };
        let scrolled_typing = KeyContext {
            composer_empty: false,
            ..scrolled
        };
        let focused = KeyContext {
            focused: true,
            ..IDLE
        };
        let focused_running = KeyContext {
            turn_running: true,
            ..focused
        };
        let focused_typing = KeyContext {
            composer_empty: false,
            ..focused
        };
        let focused_multi_line = KeyContext {
            cursor_on_first_line: false,
            cursor_on_last_line: false,
            ..focused_typing
        };
        let scrolled_multi_line = KeyContext {
            scrolled: true,
            ..MULTI_LINE
        };
        let shift = |code: KeyCode| press(code, KeyModifiers::SHIFT);
        let control = |code: KeyCode| press(code, KeyModifiers::CONTROL);
        let cases = [
            (ctrl('x'), IDLE, Action::ToggleTodo),
            (ctrl('x'), running, Action::ToggleTodo),
            (ctrl('x'), focused_typing, Action::ToggleTodo),
            (plain(KeyCode::PageUp), IDLE, Action::ScrollPage(-1)),
            (plain(KeyCode::PageDown), running, Action::ScrollPage(1)),
            (shift(KeyCode::Up), IDLE, Action::ScrollLines(-1)),
            (shift(KeyCode::Down), running, Action::ScrollLines(1)),
            (control(KeyCode::Up), IDLE, Action::FocusPrev),
            (control(KeyCode::Down), running, Action::FocusNext),
            (plain(KeyCode::End), scrolled, Action::ScrollToBottom),
            (
                plain(KeyCode::End),
                IDLE,
                Action::ComposerInput(plain(KeyCode::End)),
            ),
            (
                shift(KeyCode::Char('G')),
                scrolled,
                Action::ComposerInput(shift(KeyCode::Char('G'))),
            ),
            (
                shift(KeyCode::Char('G')),
                scrolled_typing,
                Action::ComposerInput(shift(KeyCode::Char('G'))),
            ),
            (
                shift(KeyCode::Char('G')),
                IDLE,
                Action::ComposerInput(shift(KeyCode::Char('G'))),
            ),
            (plain(KeyCode::Esc), focused, Action::ClearFocus),
            (plain(KeyCode::Esc), focused_running, Action::Interrupt),
            (plain(KeyCode::Enter), focused, Action::ToggleFocused),
            (
                plain(KeyCode::Enter),
                focused_running,
                Action::ToggleFocused,
            ),
            (plain(KeyCode::Enter), focused_typing, Action::Submit),
            (shift(KeyCode::Enter), focused, Action::InsertNewline),
            (
                plain(KeyCode::Up),
                focused_multi_line,
                Action::ComposerInput(plain(KeyCode::Up)),
            ),
            (
                plain(KeyCode::Down),
                scrolled_multi_line,
                Action::ComposerInput(plain(KeyCode::Down)),
            ),
            (
                plain(KeyCode::Tab),
                focused,
                Action::ComposerInput(plain(KeyCode::Tab)),
            ),
            (
                press(KeyCode::Up, KeyModifiers::ALT),
                focused,
                Action::EditQueued,
            ),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// Suspend and repaint belong to the terminal, and the keys that only
    /// move the view belong to the transcript: a modal whose question
    /// fits its rows, answerable or not, does not take them.
    #[test]
    fn terminal_and_view_keys_work_under_every_modal() {
        let confirm = KeyContext {
            modal: Some(ModalKind::Confirm {
                default: false,
                tool: true,
            }),
            idle_ok: false,
            question_fully_shown: false,
            ..IDLE
        };
        let input = KeyContext {
            modal: Some(ModalKind::Input),
            ..IDLE
        };
        let shift = |code: KeyCode| press(code, KeyModifiers::SHIFT);
        for ctx in [confirm, input] {
            assert_eq!(map_key(ctrl('z'), &ctx), Action::Suspend, "{ctx:?}");
            assert_eq!(map_key(ctrl('l'), &ctx), Action::ScheduleFrame, "{ctx:?}");
            let scrolled = KeyContext {
                scrolled: true,
                ..ctx
            };
            let cases = [
                (ctrl('x'), ctx, Action::ToggleTodo),
                (plain(KeyCode::PageUp), ctx, Action::ScrollPage(-1)),
                (plain(KeyCode::PageDown), ctx, Action::ScrollPage(1)),
                (shift(KeyCode::Up), ctx, Action::ScrollLines(-1)),
                (shift(KeyCode::Down), ctx, Action::ScrollLines(1)),
                (plain(KeyCode::End), scrolled, Action::ScrollToBottom),
            ];
            for (key, ctx, expected) in cases {
                assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
            }
        }
    }

    /// A question taller than its rows takes the paging keys from the
    /// transcript, and the plain arrows too on a confirm, which has no
    /// list for them; the arrows keep moving a list, and until the
    /// question has been read nothing but Esc and Ctrl+C answers.
    #[test]
    fn a_question_too_tall_for_its_rows_scrolls_and_refuses_answers() {
        let shift = |code: KeyCode| press(code, KeyModifiers::SHIFT);
        let alt = |code: KeyCode| press(code, KeyModifiers::ALT);
        for ctx in [OVERFLOW_CONFIRM, OVERFLOW_INPUT, OVERFLOW_SELECT] {
            let cases = [
                (plain(KeyCode::PageUp), Action::QuestionPage(-1)),
                (plain(KeyCode::PageDown), Action::QuestionPage(1)),
                (shift(KeyCode::Up), Action::QuestionScroll(-1)),
                (shift(KeyCode::Down), Action::QuestionScroll(1)),
                (ctrl('t'), Action::OpenQuestionPager),
                (alt(KeyCode::PageDown), Action::TodoPage(1)),
                (plain(KeyCode::Esc), Action::Answer(PromptAnswer::Cancelled)),
                (ctrl('c'), Action::Answer(PromptAnswer::Interrupted)),
            ];
            for (key, expected) in cases {
                assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
            }
        }
        assert_eq!(
            map_key(plain(KeyCode::Down), &OVERFLOW_CONFIRM),
            Action::QuestionScroll(1)
        );
        assert_eq!(
            map_key(plain(KeyCode::Down), &OVERFLOW_SELECT),
            Action::ModalMove(1)
        );
        assert_eq!(
            map_key(plain(KeyCode::Down), &OVERFLOW_INPUT),
            Action::ModalInput(plain(KeyCode::Down))
        );
        let overflowing = |ctx: KeyContext| KeyContext {
            question_fully_shown: false,
            question_overflows: true,
            ..ctx
        };
        for ctx in [OVERFLOW_CONFIRM, OVERFLOW_SELECT, overflowing(CHECKBOX)] {
            assert_eq!(map_key(ctrl('d'), &ctx), Action::QuestionHalfPage(1));
            assert_eq!(map_key(ctrl('u'), &ctx), Action::QuestionHalfPage(-1));
        }
        for ctx in [
            OVERFLOW_INPUT,
            overflowing(PASSWORD),
            overflowing(CUSTOM_FIELD),
        ] {
            assert_eq!(map_key(ctrl('d'), &ctx), Action::ModalInput(ctrl('d')));
            assert_eq!(map_key(ctrl('u'), &ctx), Action::DeleteToLineHead);
        }
        for (ctx, keys) in [
            (
                OVERFLOW_CONFIRM,
                &[
                    KeyCode::Char('y'),
                    KeyCode::Char('n'),
                    KeyCode::Char('a'),
                    KeyCode::Enter,
                ][..],
            ),
            (
                OVERFLOW_SELECT,
                &[KeyCode::Enter, KeyCode::Char('j'), KeyCode::Char('1')][..],
            ),
            (OVERFLOW_INPUT, &[KeyCode::Enter][..]),
        ] {
            for key in keys {
                assert_eq!(
                    map_key(plain(*key), &ctx),
                    Action::Nothing,
                    "{key:?} in {ctx:?}"
                );
            }
        }
        let read = KeyContext {
            question_fully_shown: true,
            ..OVERFLOW_CONFIRM
        };
        assert_eq!(
            map_key(plain(KeyCode::Char('y')), &read),
            Action::Answer(PromptAnswer::Confirmed(true))
        );
        assert_eq!(
            map_key(plain(KeyCode::PageDown), &read),
            Action::QuestionPage(1)
        );
        assert_eq!(map_key(ctrl('d'), &read), Action::QuestionHalfPage(1));
    }

    /// The keys that act on a row are the modal's while one is up: a
    /// confirm swallows them (and Enter still answers it with a row
    /// focused), an input field types them.
    #[test]
    fn focus_keys_stay_with_the_modal() {
        let confirm = KeyContext {
            modal: Some(ModalKind::Confirm {
                default: false,
                tool: true,
            }),
            focused: true,
            scrolled: true,
            ..IDLE
        };
        let input = KeyContext {
            modal: Some(ModalKind::Input),
            ..confirm
        };
        let control = |code: KeyCode| press(code, KeyModifiers::CONTROL);
        let shift_g = press(KeyCode::Char('G'), KeyModifiers::SHIFT);
        let cases = [
            (control(KeyCode::Up), confirm, Action::Nothing),
            (control(KeyCode::Down), confirm, Action::Nothing),
            (shift_g, confirm, Action::Nothing),
            (
                plain(KeyCode::Enter),
                confirm,
                Action::Answer(PromptAnswer::Confirmed(false)),
            ),
            (
                control(KeyCode::Up),
                input,
                Action::ModalInput(control(KeyCode::Up)),
            ),
            (
                control(KeyCode::Down),
                input,
                Action::ModalInput(control(KeyCode::Down)),
            ),
            (shift_g, input, Action::ModalInput(shift_g)),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    #[test]
    fn confirm_modal_hotkeys_need_the_typing_idle_gap() {
        let modal = KeyContext {
            modal: Some(ModalKind::Confirm {
                default: false,
                tool: true,
            }),
            ..IDLE
        };
        let busy_typing = KeyContext {
            idle_ok: false,
            ..modal
        };
        let no_tool = KeyContext {
            modal: Some(ModalKind::Confirm {
                default: true,
                tool: false,
            }),
            ..IDLE
        };
        let no_tool_busy_typing = KeyContext {
            idle_ok: false,
            ..no_tool
        };
        let clipped = KeyContext {
            question_fully_shown: false,
            ..modal
        };
        let cases = [
            (
                plain(KeyCode::Char('y')),
                modal,
                Action::Answer(PromptAnswer::Confirmed(true)),
            ),
            (
                plain(KeyCode::Char('n')),
                modal,
                Action::Answer(PromptAnswer::Confirmed(false)),
            ),
            (
                press(KeyCode::Char('Y'), KeyModifiers::SHIFT),
                modal,
                Action::Answer(PromptAnswer::Confirmed(true)),
            ),
            (
                press(KeyCode::Char('N'), KeyModifiers::SHIFT),
                modal,
                Action::Answer(PromptAnswer::Confirmed(false)),
            ),
            (
                press(KeyCode::Char('A'), KeyModifiers::SHIFT),
                modal,
                Action::AnswerYesForSession,
            ),
            (
                plain(KeyCode::Char('a')),
                modal,
                Action::AnswerYesForSession,
            ),
            (plain(KeyCode::Char('a')), no_tool, Action::Nothing),
            (plain(KeyCode::Char('y')), busy_typing, Action::Nothing),
            (plain(KeyCode::Enter), busy_typing, Action::Nothing),
            (
                plain(KeyCode::Enter),
                modal,
                Action::Answer(PromptAnswer::Confirmed(false)),
            ),
            (
                plain(KeyCode::Enter),
                no_tool,
                Action::Answer(PromptAnswer::Confirmed(true)),
            ),
            (plain(KeyCode::Enter), no_tool_busy_typing, Action::Nothing),
            (
                plain(KeyCode::Esc),
                busy_typing,
                Action::Answer(PromptAnswer::Cancelled),
            ),
            (plain(KeyCode::Char('y')), clipped, Action::Nothing),
            (plain(KeyCode::Char('n')), clipped, Action::Nothing),
            (plain(KeyCode::Char('a')), clipped, Action::Nothing),
            (plain(KeyCode::Enter), clipped, Action::Nothing),
            (
                plain(KeyCode::Esc),
                clipped,
                Action::Answer(PromptAnswer::Cancelled),
            ),
            (
                ctrl('c'),
                clipped,
                Action::Answer(PromptAnswer::Interrupted),
            ),
            (ctrl('c'), modal, Action::Answer(PromptAnswer::Interrupted)),
            (plain(KeyCode::Char('x')), modal, Action::Nothing),
            (
                press(KeyCode::Char('a'), KeyModifiers::ALT),
                modal,
                Action::Nothing,
            ),
            (
                press(KeyCode::Char('z'), KeyModifiers::ALT),
                modal,
                Action::Nothing,
            ),
            (
                press(KeyCode::Char('y'), KeyModifiers::ALT),
                modal,
                Action::Nothing,
            ),
            (
                press(KeyCode::Char('n'), KeyModifiers::ALT),
                modal,
                Action::Nothing,
            ),
            (
                press(KeyCode::Char('A'), KeyModifiers::ALT | KeyModifiers::SHIFT),
                modal,
                Action::Nothing,
            ),
            (
                press(KeyCode::Enter, KeyModifiers::ALT),
                modal,
                Action::Nothing,
            ),
            (
                press(KeyCode::Enter, KeyModifiers::ALT),
                no_tool,
                Action::Nothing,
            ),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    #[test]
    fn input_modal_types_into_its_field() {
        let modal = KeyContext {
            modal: Some(ModalKind::Input),
            ..IDLE
        };
        let typed = plain(KeyCode::Char('s'));
        assert_eq!(map_key(typed, &modal), Action::ModalInput(typed));
        assert_eq!(
            map_key(plain(KeyCode::Enter), &modal),
            Action::SubmitModalInput
        );
        for modifiers in [KeyModifiers::SHIFT, KeyModifiers::CONTROL] {
            assert_eq!(
                map_key(press(KeyCode::Enter, modifiers), &modal),
                Action::SubmitModalInput,
                "{modifiers:?}"
            );
        }
        assert_eq!(
            map_key(press(KeyCode::Enter, KeyModifiers::ALT), &modal),
            Action::Nothing
        );
        assert_eq!(
            map_key(press(KeyCode::Char('j'), KeyModifiers::CONTROL), &modal),
            Action::Nothing
        );
        assert_eq!(
            map_key(plain(KeyCode::Esc), &modal),
            Action::Answer(PromptAnswer::Cancelled)
        );
    }

    /// Enter on a field modal is an answer, so it waits for the modal to
    /// settle; unlike a confirm's hotkeys it does not wait out the typing
    /// gap, since typing is how the field is answered. A gated Enter is
    /// swallowed, not typed into the field. Letters are typed whatever
    /// the gates say, and Esc cancels through them.
    #[test]
    fn field_modal_enter_needs_the_modal_settled_not_the_typing_gap() {
        let typed = plain(KeyCode::Char('s'));
        for kind in [
            ModalKind::Input,
            ModalKind::Password,
            ModalKind::Select {
                custom_field_open: true,
            },
        ] {
            let modal = KeyContext {
                modal: Some(kind),
                ..IDLE
            };
            let unsettled = KeyContext {
                field_settled: false,
                ..modal
            };
            let busy_typing = KeyContext {
                idle_ok: false,
                ..modal
            };
            let clipped = KeyContext {
                question_fully_shown: false,
                ..modal
            };
            let cases = [
                (plain(KeyCode::Enter), modal, Action::SubmitModalInput),
                (plain(KeyCode::Enter), busy_typing, Action::SubmitModalInput),
                (
                    press(KeyCode::Enter, KeyModifiers::ALT),
                    modal,
                    Action::Nothing,
                ),
                (plain(KeyCode::Enter), unsettled, Action::Nothing),
                (plain(KeyCode::Enter), clipped, Action::Nothing),
                (typed, unsettled, Action::ModalInput(typed)),
                (
                    plain(KeyCode::Esc),
                    unsettled,
                    Action::Answer(PromptAnswer::Cancelled),
                ),
                (
                    ctrl('c'),
                    unsettled,
                    Action::Answer(PromptAnswer::Interrupted),
                ),
            ];
            for (key, ctx, expected) in cases {
                assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
            }
        }
    }

    /// The list modals: the arrows move without the gate; Enter, Space on
    /// a checkbox, the `j`/`k` letters and a select's digits wait for it,
    /// so a typed-ahead space cannot tick a row the user never saw. A
    /// checkbox has no digit shortcuts (a digit would have to both move
    /// and answer), and a select has no Space.
    #[test]
    fn list_modal_keys() {
        let select = KeyContext {
            modal: Some(ModalKind::Select {
                custom_field_open: false,
            }),
            ..IDLE
        };
        let select_busy = KeyContext {
            idle_ok: false,
            ..select
        };
        let select_clipped = KeyContext {
            question_fully_shown: false,
            ..select
        };
        let checkbox = KeyContext {
            modal: Some(ModalKind::Checkbox),
            ..IDLE
        };
        let checkbox_busy = KeyContext {
            idle_ok: false,
            ..checkbox
        };
        let cases = [
            (plain(KeyCode::Up), select, Action::ModalMove(-1)),
            (plain(KeyCode::Down), select, Action::ModalMove(1)),
            (plain(KeyCode::Up), select_busy, Action::ModalMove(-1)),
            (plain(KeyCode::Down), checkbox_busy, Action::ModalMove(1)),
            (plain(KeyCode::Char('k')), select, Action::ModalMove(-1)),
            (plain(KeyCode::Char('j')), select, Action::ModalMove(1)),
            (plain(KeyCode::Char('k')), select_busy, Action::Nothing),
            (plain(KeyCode::Char('j')), checkbox_busy, Action::Nothing),
            (plain(KeyCode::Char('1')), select, Action::ModalJump(0)),
            (plain(KeyCode::Char('9')), select, Action::ModalJump(8)),
            (plain(KeyCode::Char('0')), select, Action::Nothing),
            (plain(KeyCode::Char('2')), select_busy, Action::Nothing),
            (plain(KeyCode::Char('2')), select_clipped, Action::Nothing),
            (plain(KeyCode::Char('2')), checkbox, Action::Nothing),
            (plain(KeyCode::Char(' ')), checkbox, Action::ModalToggle),
            (plain(KeyCode::Char(' ')), checkbox_busy, Action::Nothing),
            (plain(KeyCode::Char(' ')), select, Action::Nothing),
            (plain(KeyCode::Enter), select, Action::SubmitModalChoice),
            (plain(KeyCode::Enter), checkbox, Action::SubmitModalChoice),
            (plain(KeyCode::Enter), select_busy, Action::Nothing),
            (plain(KeyCode::Enter), select_clipped, Action::Nothing),
            (plain(KeyCode::Enter), checkbox_busy, Action::Nothing),
            (
                press(KeyCode::Enter, KeyModifiers::ALT),
                select,
                Action::Nothing,
            ),
            (
                press(KeyCode::Enter, KeyModifiers::ALT),
                checkbox,
                Action::Nothing,
            ),
            (
                press(KeyCode::Char('1'), KeyModifiers::ALT),
                select,
                Action::Nothing,
            ),
            (
                press(KeyCode::Char(' '), KeyModifiers::ALT),
                checkbox,
                Action::Nothing,
            ),
            (
                press(KeyCode::Char('a'), KeyModifiers::ALT),
                select,
                Action::Nothing,
            ),
            (plain(KeyCode::Char('x')), select, Action::Nothing),
            (
                plain(KeyCode::Esc),
                select_busy,
                Action::Answer(PromptAnswer::Cancelled),
            ),
            (
                ctrl('c'),
                checkbox_busy,
                Action::Answer(PromptAnswer::Interrupted),
            ),
            (ctrl('z'), select, Action::Suspend),
            (plain(KeyCode::PageUp), checkbox, Action::ScrollPage(-1)),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// The table stays pure: no terminal writes and no std I/O in this file.
    #[test]
    fn the_key_table_does_no_io() {
        let source = include_str!("keys.rs").replace("\r\n", "\n");
        let production = &source[..source.find("\n#[cfg(test)]\nmod tests {").unwrap()];
        for needle in [["io", "::"].concat(), ["execute", "!"].concat()] {
            assert!(!production.contains(&needle), "{needle} in keys.rs");
        }
    }

    /// Overlay wins over modal and band, modal over band, band over composer.
    #[test]
    fn layer_takes_the_topmost_open_layer() {
        let overlay = Some(OverlayKind::Help);
        let modal = Some(ModalKind::Input);
        let popup = Some(PopupKind::Palette);
        let help = Layer::Overlay(OverlayKind::Help);
        let input = Layer::Modal(ModalKind::Input);
        let palette = Layer::Band(PopupKind::Palette);
        let cases = [
            (None, None, None, Layer::Composer),
            (None, None, popup, palette),
            (None, modal, None, input),
            (None, modal, popup, input),
            (overlay, None, None, help),
            (overlay, None, popup, help),
            (overlay, modal, None, help),
            (overlay, modal, popup, help),
            (
                Some(OverlayKind::Tasks),
                modal,
                popup,
                Layer::Overlay(OverlayKind::Tasks),
            ),
        ];
        for (overlay, modal, popup, expected) in cases {
            assert_eq!(
                layer(overlay, modal, popup),
                expected,
                "{overlay:?} {modal:?} {popup:?}"
            );
        }
    }

    /// Ctrl+T opens the pager over an idle or busy composer, never under a
    /// question; Alt+T toggles the roster the same way, and a text field
    /// takes it as typing. Ctrl+G is bound to nothing: the text area it
    /// falls through to ignores it.
    #[test]
    fn ctrl_t_and_alt_t_open_the_pager_and_the_roster() {
        let running = KeyContext {
            turn_running: true,
            ..IDLE
        };
        let typing = KeyContext {
            composer_empty: false,
            ..IDLE
        };
        let roster = KeyContext {
            overlay: Some(OverlayKind::Tasks),
            ..IDLE
        };
        let confirm = KeyContext {
            modal: Some(ModalKind::Confirm {
                default: true,
                tool: false,
            }),
            ..IDLE
        };
        let input = KeyContext {
            modal: Some(ModalKind::Input),
            ..IDLE
        };
        let select = KeyContext {
            modal: Some(ModalKind::Select {
                custom_field_open: false,
            }),
            ..IDLE
        };
        let vi_normal = KeyContext {
            vi: Some(ViMode::Normal),
            ..typing
        };
        let alt_t = press(KeyCode::Char('t'), KeyModifiers::ALT);
        let cases = [
            (ctrl('t'), IDLE, Action::OpenPager),
            (ctrl('t'), running, Action::OpenPager),
            (ctrl('t'), typing, Action::OpenPager),
            (ctrl('t'), roster, Action::OpenPager),
            (ctrl('t'), confirm, Action::Nothing),
            (alt_t, IDLE, Action::ToggleRoster),
            (alt_t, running, Action::ToggleRoster),
            (alt_t, typing, Action::ToggleRoster),
            (alt_t, vi_normal, Action::ToggleRoster),
            (alt_t, roster, Action::ToggleRoster),
            (alt_t, confirm, Action::Nothing),
            (alt_t, select, Action::Nothing),
            (alt_t, input, Action::ModalInput(alt_t)),
            (ctrl('g'), IDLE, Action::ComposerInput(ctrl('g'))),
            (ctrl('g'), running, Action::ComposerInput(ctrl('g'))),
            (ctrl('g'), typing, Action::ComposerInput(ctrl('g'))),
            (ctrl('g'), vi_normal, Action::ComposerInput(ctrl('g'))),
            (ctrl('g'), roster, Action::Nothing),
            (ctrl('g'), confirm, Action::Nothing),
            (ctrl('g'), select, Action::Nothing),
            (ctrl('g'), input, Action::ModalInput(ctrl('g'))),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// With the tasks pop-up up its letters act on the highlighted row
    /// and no other key reaches the composer or the transcript under it.
    /// q, Esc, the quit chords and Alt+T close it, Enter answers the row even
    /// mid-turn, and Ctrl+T opens the pager over it.
    #[test]
    fn tasks_keys() {
        let roster = KeyContext {
            overlay: Some(OverlayKind::Tasks),
            ..IDLE
        };
        let running = KeyContext {
            turn_running: true,
            ..roster
        };
        let typing = KeyContext {
            composer_empty: false,
            ..roster
        };
        let cases = [
            (plain(KeyCode::Char('j')), roster, Action::RosterMove(1)),
            (plain(KeyCode::Char('k')), roster, Action::RosterMove(-1)),
            (plain(KeyCode::Down), roster, Action::RosterMove(1)),
            (plain(KeyCode::Up), roster, Action::RosterMove(-1)),
            (plain(KeyCode::Tab), roster, Action::RosterMove(1)),
            (
                press(KeyCode::BackTab, KeyModifiers::SHIFT),
                roster,
                Action::RosterMove(-1),
            ),
            (plain(KeyCode::Char('x')), roster, Action::RosterCancel),
            (plain(KeyCode::Char('x')), running, Action::RosterCancel),
            (plain(KeyCode::Char('o')), roster, Action::RosterOpen),
            (plain(KeyCode::Char('t')), roster, Action::OpenThreads),
            (plain(KeyCode::Char('a')), roster, Action::Nothing),
            (plain(KeyCode::Char('?')), roster, Action::Nothing),
            (plain(KeyCode::Char('q')), roster, Action::ToggleRoster),
            (
                press(KeyCode::Char('q'), KeyModifiers::ALT),
                roster,
                Action::ToggleRoster,
            ),
            (plain(KeyCode::Backspace), roster, Action::Nothing),
            (ctrl('k'), roster, Action::Nothing),
            (ctrl('w'), roster, Action::Nothing),
            (ctrl('x'), roster, Action::Nothing),
            (ctrl('o'), roster, Action::Nothing),
            (plain(KeyCode::PageUp), roster, Action::Nothing),
            (plain(KeyCode::Left), roster, Action::RosterFold),
            (plain(KeyCode::Char('h')), roster, Action::RosterFold),
            (plain(KeyCode::Right), roster, Action::RosterUnfold),
            (plain(KeyCode::Char('l')), roster, Action::RosterUnfold),
            (plain(KeyCode::Char(' ')), roster, Action::RosterToggle),
            (plain(KeyCode::Char(' ')), running, Action::RosterToggle),
            (plain(KeyCode::Home), roster, Action::Nothing),
            (
                press(KeyCode::Up, KeyModifiers::ALT),
                roster,
                Action::Nothing,
            ),
            (
                press(KeyCode::Up, KeyModifiers::CONTROL),
                roster,
                Action::Nothing,
            ),
            (
                press(KeyCode::Down, KeyModifiers::CONTROL),
                roster,
                Action::Nothing,
            ),
            (plain(KeyCode::Enter), roster, Action::RosterAnswer),
            (plain(KeyCode::Enter), running, Action::RosterAnswer),
            (plain(KeyCode::Esc), roster, Action::ToggleRoster),
            (plain(KeyCode::Esc), running, Action::ToggleRoster),
            (ctrl('c'), running, Action::ToggleRoster),
            (ctrl('c'), typing, Action::ToggleRoster),
            (ctrl('d'), typing, Action::RosterHalfPage(1)),
            (ctrl('u'), typing, Action::RosterHalfPage(-1)),
            (
                press(KeyCode::Char('t'), KeyModifiers::ALT),
                running,
                Action::ToggleRoster,
            ),
            (ctrl('t'), running, Action::OpenPager),
            (ctrl('z'), roster, Action::Suspend),
            (
                plain(KeyCode::Char('x')),
                IDLE,
                Action::ComposerInput(plain(KeyCode::Char('x'))),
            ),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// The pager takes every key but suspend and repaint, in both its
    /// modes, and so does the threads pop-up.
    #[test]
    fn pager_keys() {
        let browse = KeyContext {
            overlay: Some(OverlayKind::Pager(PagerMode::Browse)),
            turn_running: true,
            ..IDLE
        };
        let find = KeyContext {
            overlay: Some(OverlayKind::Pager(PagerMode::Find)),
            ..IDLE
        };
        let picker = KeyContext {
            overlay: Some(OverlayKind::Threads),
            ..IDLE
        };
        let child = KeyContext {
            child_thread: true,
            ..browse
        };
        let child_find = KeyContext {
            child_thread: true,
            ..find
        };
        let question = KeyContext {
            question_pager: true,
            ..browse
        };
        let control = |code: KeyCode| press(code, KeyModifiers::CONTROL);
        let shift = |c: char| press(KeyCode::Char(c), KeyModifiers::SHIFT);
        let cases = [
            (control(KeyCode::Up), child, Action::PagerFocusPrev),
            (control(KeyCode::Down), child, Action::PagerFocusNext),
            (plain(KeyCode::Enter), child, Action::PagerToggleFocused),
            (plain(KeyCode::Up), child, Action::PagerScroll(-1)),
            (control(KeyCode::Up), browse, Action::Nothing),
            (control(KeyCode::Down), browse, Action::Nothing),
            (plain(KeyCode::Enter), browse, Action::Nothing),
            (plain(KeyCode::Enter), child_find, Action::PagerFindSubmit),
            (plain(KeyCode::Char('j')), browse, Action::PagerScroll(1)),
            (plain(KeyCode::Down), browse, Action::PagerScroll(1)),
            (plain(KeyCode::Char('k')), browse, Action::PagerScroll(-1)),
            (plain(KeyCode::Up), browse, Action::PagerScroll(-1)),
            (plain(KeyCode::PageDown), browse, Action::PagerPage(1)),
            (plain(KeyCode::PageUp), browse, Action::PagerPage(-1)),
            (ctrl('d'), browse, Action::PagerHalfPage(1)),
            (ctrl('u'), browse, Action::PagerHalfPage(-1)),
            (ctrl('d'), question, Action::PagerHalfPage(1)),
            (plain(KeyCode::Char('g')), browse, Action::PagerTop),
            (plain(KeyCode::Char('G')), browse, Action::PagerBottom),
            (shift('G'), browse, Action::PagerBottom),
            (plain(KeyCode::Char('q')), browse, Action::ClosePager),
            (plain(KeyCode::Esc), browse, Action::ClosePager),
            (ctrl('t'), browse, Action::ClosePager),
            (ctrl('c'), browse, Action::ClosePager),
            (ctrl('z'), browse, Action::Suspend),
            (ctrl('l'), browse, Action::ScheduleFrame),
            (ctrl('x'), browse, Action::Nothing),
            (ctrl('g'), browse, Action::Nothing),
            (
                press(KeyCode::Char('t'), KeyModifiers::ALT),
                browse,
                Action::Nothing,
            ),
            (plain(KeyCode::Char('/')), browse, Action::PagerFindOpen),
            (
                plain(KeyCode::Char('n')),
                browse,
                Action::PagerFindNext { forward: true },
            ),
            (
                plain(KeyCode::Char('N')),
                browse,
                Action::PagerFindNext { forward: false },
            ),
            (plain(KeyCode::Tab), browse, Action::OpenThreads),
            (plain(KeyCode::Tab), question, Action::Nothing),
            (plain(KeyCode::Char('q')), question, Action::ClosePager),
            (plain(KeyCode::Char('x')), browse, Action::Nothing),
            (plain(KeyCode::Char('q')), find, Action::PagerFindChar('q')),
            (plain(KeyCode::Char('G')), find, Action::PagerFindChar('G')),
            (plain(KeyCode::Backspace), find, Action::PagerFindBackspace),
            (plain(KeyCode::Enter), find, Action::PagerFindSubmit),
            (plain(KeyCode::Esc), find, Action::PagerFindCancel),
            (ctrl('d'), find, Action::Nothing),
            (ctrl('u'), find, Action::Nothing),
            (
                plain(KeyCode::Char('j')),
                picker,
                Action::ThreadPickerMove(1),
            ),
            (plain(KeyCode::Up), picker, Action::ThreadPickerMove(-1)),
            (ctrl('d'), picker, Action::ThreadPickerHalfPage(1)),
            (ctrl('u'), picker, Action::ThreadPickerHalfPage(-1)),
            (plain(KeyCode::Enter), picker, Action::ThreadPickerChoose),
            (
                plain(KeyCode::Char('o')),
                picker,
                Action::ThreadPickerChoose,
            ),
            (
                plain(KeyCode::Char('O')),
                picker,
                Action::ThreadPickerChoose,
            ),
            (ctrl('o'), picker, Action::Nothing),
            (
                press(KeyCode::Char('o'), KeyModifiers::ALT),
                picker,
                Action::Nothing,
            ),
            (
                press(KeyCode::Char(' '), KeyModifiers::ALT),
                picker,
                Action::Nothing,
            ),
            (
                press(KeyCode::Char('j'), KeyModifiers::ALT),
                picker,
                Action::Nothing,
            ),
            (
                press(KeyCode::Char('q'), KeyModifiers::ALT),
                picker,
                Action::CloseThreadPicker,
            ),
            (plain(KeyCode::Esc), picker, Action::CloseThreadPicker),
            (plain(KeyCode::Tab), picker, Action::CloseThreadPicker),
            (plain(KeyCode::Right), picker, Action::ThreadPickerUnfold),
            (
                plain(KeyCode::Char('l')),
                picker,
                Action::ThreadPickerUnfold,
            ),
            (plain(KeyCode::Left), picker, Action::ThreadPickerFold),
            (plain(KeyCode::Char('h')), picker, Action::ThreadPickerFold),
            (
                plain(KeyCode::Char(' ')),
                picker,
                Action::ThreadPickerToggle,
            ),
            (ctrl('l'), picker, Action::ScheduleFrame),
            (ctrl('h'), picker, Action::Nothing),
            (plain(KeyCode::Char(' ')), browse, Action::PagerPage(1)),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    const TYPING: KeyContext = KeyContext {
        composer_empty: false,
        ..IDLE
    };
    const MULTI_LINE: KeyContext = KeyContext {
        cursor_on_first_line: false,
        cursor_on_last_line: false,
        ..TYPING
    };
    const MULTI_LINE_TOP: KeyContext = KeyContext {
        cursor_on_first_line: true,
        ..MULTI_LINE
    };
    const MULTI_LINE_BOTTOM: KeyContext = KeyContext {
        cursor_on_last_line: true,
        ..MULTI_LINE
    };
    const SCROLLED: KeyContext = KeyContext {
        scrolled: true,
        ..IDLE
    };
    const FOCUSED: KeyContext = KeyContext {
        focused: true,
        ..IDLE
    };
    const SELECTED: KeyContext = KeyContext {
        composer_selection: true,
        ..TYPING
    };
    const VI_INSERT: KeyContext = KeyContext {
        vi: Some(ViMode::Insert),
        ..IDLE
    };
    const VI_INSERT_TYPING: KeyContext = KeyContext {
        vi: Some(ViMode::Insert),
        ..TYPING
    };
    const RUNNING: KeyContext = KeyContext {
        turn_running: true,
        ..IDLE
    };
    const RUNNING_TYPING: KeyContext = KeyContext {
        turn_running: true,
        ..TYPING
    };
    const RUNNING_FOCUSED: KeyContext = KeyContext {
        turn_running: true,
        ..FOCUSED
    };
    const CONFIRM: KeyContext = KeyContext {
        modal: Some(ModalKind::Confirm {
            default: false,
            tool: true,
        }),
        ..IDLE
    };
    const CONFIRM_NO_TOOL: KeyContext = KeyContext {
        modal: Some(ModalKind::Confirm {
            default: true,
            tool: false,
        }),
        ..IDLE
    };
    const SCROLLED_CONFIRM: KeyContext = KeyContext {
        scrolled: true,
        ..CONFIRM
    };
    const INPUT: KeyContext = KeyContext {
        modal: Some(ModalKind::Input),
        ..IDLE
    };
    const PASSWORD: KeyContext = KeyContext {
        modal: Some(ModalKind::Password),
        ..IDLE
    };
    const SELECT: KeyContext = KeyContext {
        modal: Some(ModalKind::Select {
            custom_field_open: false,
        }),
        ..IDLE
    };
    const CUSTOM_FIELD: KeyContext = KeyContext {
        modal: Some(ModalKind::Select {
            custom_field_open: true,
        }),
        ..IDLE
    };
    const CHECKBOX: KeyContext = KeyContext {
        modal: Some(ModalKind::Checkbox),
        ..IDLE
    };
    const OVERFLOW_CONFIRM: KeyContext = KeyContext {
        question_fully_shown: false,
        question_overflows: true,
        ..CONFIRM
    };
    const OVERFLOW_INPUT: KeyContext = KeyContext {
        question_fully_shown: false,
        question_overflows: true,
        ..INPUT
    };
    const OVERFLOW_SELECT: KeyContext = KeyContext {
        question_fully_shown: false,
        question_overflows: true,
        ..SELECT
    };
    const PALETTE: KeyContext = KeyContext {
        popup: Some(PopupKind::Palette),
        ..TYPING
    };
    const RUNNING_PALETTE: KeyContext = KeyContext {
        turn_running: true,
        ..PALETTE
    };
    const SEARCH: KeyContext = KeyContext {
        popup: Some(PopupKind::HistorySearch),
        ..IDLE
    };
    const REWIND: KeyContext = KeyContext {
        popup: Some(PopupKind::Rewind),
        ..IDLE
    };
    const ROSTER: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Tasks),
        ..IDLE
    };
    const RUNNING_ROSTER: KeyContext = KeyContext {
        turn_running: true,
        ..ROSTER
    };
    const VI_NORMAL: KeyContext = KeyContext {
        vi: Some(ViMode::Normal),
        ..TYPING
    };
    const VI_NORMAL_EMPTY: KeyContext = KeyContext {
        vi: Some(ViMode::Normal),
        ..IDLE
    };
    const VI_NORMAL_SCROLLED: KeyContext = KeyContext {
        scrolled: true,
        ..VI_NORMAL_EMPTY
    };
    const BROWSE: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Pager(PagerMode::Browse)),
        ..IDLE
    };
    const CHILD_BROWSE: KeyContext = KeyContext {
        child_thread: true,
        ..BROWSE
    };
    const FIND: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Pager(PagerMode::Find)),
        ..IDLE
    };
    const PICKER: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Threads),
        ..IDLE
    };
    const TODO: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Todo { reason_open: false }),
        ..IDLE
    };
    const NOTICES: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Notices),
        ..IDLE
    };
    const NOTICE_BODY: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Notice(NoticeFocus::Body)),
        ..IDLE
    };
    const NOTICE_LIST: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Notice(NoticeFocus::List)),
        ..IDLE
    };
    const HELP: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Help),
        ..IDLE
    };
    const RUNNING_HELP: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Help),
        ..RUNNING_TYPING
    };
    const LEADER: KeyContext = KeyContext {
        leader_armed: true,
        ..IDLE
    };
    const POPUP_LIST: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Popup(PopupPane::List)),
        ..IDLE
    };
    const POPUP_DETAIL: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Popup(PopupPane::Detail)),
        ..IDLE
    };
    const POPUP_FILTER: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Popup(PopupPane::Filter)),
        ..IDLE
    };
    const POPUP_FORM: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Popup(PopupPane::Form)),
        ..IDLE
    };
    const POPUP_DIALOG: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Popup(PopupPane::Dialog)),
        ..IDLE
    };
    const SIGN_IN: KeyContext = KeyContext {
        overlay: Some(OverlayKind::SignIn(PopupPane::Dialog)),
        ..IDLE
    };
    const RUNS: KeyContext = KeyContext {
        overlay: Some(OverlayKind::Runs),
        ..IDLE
    };

    /// The contexts the key help is checked in, each with the help
    /// contexts whose rows apply there.
    fn swept_contexts() -> Vec<(KeyContext, Vec<HelpContext>)> {
        use HelpContext as H;
        let composer = [H::Anywhere, H::Transcript, H::Composer, H::ComposerEditing];
        let areas = [
            H::McpPopup,
            H::ToolsPopup,
            H::SkillsPopup,
            H::VaultPopup,
            H::ClientsPopup,
            H::ModelsPopup,
            H::RolesPopup,
            H::RagsPopup,
            H::SessionsPopup,
            H::AgentsPopup,
        ];
        let groups: [(&[KeyContext], Vec<HelpContext>); 20] = [
            (
                &[
                    IDLE,
                    TYPING,
                    MULTI_LINE,
                    SCROLLED,
                    FOCUSED,
                    SELECTED,
                    VI_INSERT,
                    VI_INSERT_TYPING,
                ],
                composer.to_vec(),
            ),
            (
                &[RUNNING, RUNNING_TYPING, RUNNING_FOCUSED],
                [&composer[..], &[H::TurnRunning]].concat(),
            ),
            (
                &[
                    CONFIRM,
                    CONFIRM_NO_TOOL,
                    SCROLLED_CONFIRM,
                    SELECT,
                    CHECKBOX,
                    OVERFLOW_CONFIRM,
                    OVERFLOW_SELECT,
                ],
                vec![H::Anywhere, H::Transcript, H::Question],
            ),
            (
                &[INPUT, PASSWORD, CUSTOM_FIELD, OVERFLOW_INPUT],
                vec![H::Anywhere, H::Transcript, H::Question, H::ComposerEditing],
            ),
            (
                &[PALETTE, RUNNING_PALETTE, SEARCH, REWIND],
                [&composer[..], &[H::Bands]].concat(),
            ),
            (&[ROSTER, RUNNING_ROSTER], vec![H::Anywhere, H::Roster]),
            (
                &[VI_NORMAL, VI_NORMAL_EMPTY, VI_NORMAL_SCROLLED],
                [&composer[..], &[H::ViNormal]].concat(),
            ),
            (&[BROWSE, CHILD_BROWSE], vec![H::Anywhere, H::Pager]),
            (&[FIND], vec![H::Anywhere, H::PagerFind]),
            (&[PICKER], vec![H::Anywhere, H::ThreadPicker]),
            (&[TODO], vec![H::Anywhere, H::TodoPopup]),
            (&[NOTICES], vec![H::Anywhere, H::NoticeList]),
            (
                &[NOTICE_BODY, NOTICE_LIST],
                vec![H::Anywhere, H::NoticeOpen],
            ),
            (&[LEADER], vec![H::Anywhere, H::Leader]),
            (
                &[POPUP_LIST, POPUP_DETAIL],
                [&[H::Anywhere, H::Popups], &areas[..]].concat(),
            ),
            (&[POPUP_FILTER], vec![H::Anywhere, H::Popups]),
            (&[POPUP_FORM], vec![H::Anywhere, H::Popups, H::PopupForm]),
            (
                &[POPUP_DIALOG],
                vec![H::Anywhere, H::Popups, H::PopupDialog],
            ),
            (
                &[SIGN_IN],
                vec![H::Anywhere, H::Popups, H::PopupDialog, H::SignIn],
            ),
            (&[RUNS], vec![H::Anywhere, H::RunsScreen]),
        ];
        let mut swept: Vec<(KeyContext, Vec<HelpContext>)> = groups
            .into_iter()
            .flat_map(|(contexts, applies)| contexts.iter().map(move |ctx| (*ctx, applies.clone())))
            .collect();
        for ctx in [HELP, RUNNING_HELP] {
            swept.push((ctx, vec![H::Anywhere, H::KeyHelp]));
        }
        swept
    }

    type Example = (KeyEvent, KeyContext, Action);

    /// Every row of `KEY_HELP` in order, replayed: each key it names in a
    /// swept context, with the action that key must map to there. A
    /// composer editing key must reach the text area untouched; a mouse
    /// wheel row has no key to replay.
    fn help_examples() -> Vec<(HelpContext, &'static str, Vec<Example>)> {
        use HelpContext as H;
        let letter = |c: char| plain(KeyCode::Char(c));
        let shift = |code: KeyCode| press(code, KeyModifiers::SHIFT);
        let alt = |code: KeyCode| press(code, KeyModifiers::ALT);
        let control = |code: KeyCode| press(code, KeyModifiers::CONTROL);
        let typed = |key: KeyEvent, ctx: KeyContext| (key, ctx, Action::ComposerInput(key));
        let cancelled = || Action::Answer(PromptAnswer::Cancelled);
        let opens = |c: char, id: PopupId| (letter(c), LEADER, Action::OpenPopup(id));
        let to_popup = Action::PopupInput;
        let acts = |c: char| (letter(c), POPUP_LIST, Action::PopupInput(PopupKey::Act(c)));
        let runs = |keys: &[KeyEvent]| -> Vec<Example> {
            keys.iter()
                .map(|key| (*key, RUNS, Action::RunsKey(*key)))
                .collect()
        };
        vec![
            (
                H::Anywhere,
                "Ctrl+Z",
                vec![
                    (ctrl('z'), IDLE, Action::Suspend),
                    (ctrl('z'), BROWSE, Action::Suspend),
                    (ctrl('z'), HELP, Action::Suspend),
                ],
            ),
            (
                H::Anywhere,
                "Ctrl+L",
                vec![
                    (ctrl('l'), CONFIRM, Action::ScheduleFrame),
                    (ctrl('l'), HELP, Action::ScheduleFrame),
                ],
            ),
            (H::Anywhere, "Shift+drag / Option+drag", vec![]),
            (
                H::Transcript,
                "Ctrl+X",
                vec![
                    (ctrl('x'), TYPING, Action::ToggleTodo),
                    (ctrl('x'), CONFIRM, Action::ToggleTodo),
                ],
            ),
            (
                H::Transcript,
                "PgUp / PgDn",
                vec![
                    (plain(KeyCode::PageUp), IDLE, Action::ScrollPage(-1)),
                    (plain(KeyCode::PageDown), INPUT, Action::ScrollPage(1)),
                ],
            ),
            (
                H::Transcript,
                "Alt+PgUp / Alt+PgDn",
                vec![
                    (alt(KeyCode::PageUp), IDLE, Action::TodoPage(-1)),
                    (alt(KeyCode::PageDown), CONFIRM, Action::TodoPage(1)),
                ],
            ),
            (
                H::Transcript,
                "Shift+Up / Shift+Down",
                vec![
                    (shift(KeyCode::Up), IDLE, Action::ScrollLines(-1)),
                    (shift(KeyCode::Down), CONFIRM, Action::ScrollLines(1)),
                ],
            ),
            (
                H::Transcript,
                "End",
                vec![
                    (plain(KeyCode::End), SCROLLED, Action::ScrollToBottom),
                    (
                        plain(KeyCode::End),
                        SCROLLED_CONFIRM,
                        Action::ScrollToBottom,
                    ),
                ],
            ),
            (H::Transcript, "Mouse wheel", vec![]),
            (
                H::Transcript,
                "Alt+C",
                vec![
                    (alt(KeyCode::Char('c')), FOCUSED, Action::CopyToolOutput),
                    (alt(KeyCode::Char('c')), CONFIRM, Action::CopyToolOutput),
                ],
            ),
            (
                H::Transcript,
                "Alt+U",
                vec![
                    (alt(KeyCode::Char('u')), TYPING, Action::ToggleRichView),
                    (alt(KeyCode::Char('u')), CONFIRM, Action::ToggleRichView),
                ],
            ),
            (
                H::Composer,
                "Enter",
                vec![
                    (plain(KeyCode::Enter), TYPING, Action::Submit),
                    (plain(KeyCode::Enter), FOCUSED, Action::ToggleFocused),
                ],
            ),
            (
                H::Composer,
                "Shift+Enter / Alt+Enter / Ctrl+J",
                vec![
                    (shift(KeyCode::Enter), TYPING, Action::InsertNewline),
                    (alt(KeyCode::Enter), TYPING, Action::InsertNewline),
                    (ctrl('j'), TYPING, Action::InsertNewline),
                ],
            ),
            (
                H::Composer,
                "Up / Down / Ctrl+P / Ctrl+N",
                vec![
                    (plain(KeyCode::Up), IDLE, Action::HistoryPrev),
                    (plain(KeyCode::Down), IDLE, Action::HistoryNext),
                    (ctrl('p'), IDLE, Action::HistoryPrev),
                    (ctrl('n'), IDLE, Action::HistoryNext),
                ],
            ),
            (
                H::Composer,
                "Ctrl+R",
                vec![(ctrl('r'), IDLE, Action::OpenHistorySearch)],
            ),
            (
                H::Composer,
                "Alt+Up",
                vec![(alt(KeyCode::Up), IDLE, Action::EditQueued)],
            ),
            (
                H::Composer,
                "Ctrl+O",
                vec![(ctrl('o'), IDLE, Action::OpenEditor)],
            ),
            (
                H::Composer,
                "Alt+C",
                vec![(
                    alt(KeyCode::Char('c')),
                    SELECTED,
                    Action::CopyComposerSelection,
                )],
            ),
            (
                H::Composer,
                "Ctrl+V / Alt+V",
                vec![
                    (ctrl('v'), IDLE, Action::PasteImage),
                    (alt(KeyCode::Char('v')), IDLE, Action::PasteImage),
                ],
            ),
            (
                H::Composer,
                "Ctrl+T",
                vec![(ctrl('t'), IDLE, Action::OpenPager)],
            ),
            (
                H::Composer,
                "Alt+T",
                vec![(
                    press(KeyCode::Char('t'), KeyModifiers::ALT),
                    IDLE,
                    Action::ToggleRoster,
                )],
            ),
            (
                H::Composer,
                "Alt+S",
                vec![(
                    press(KeyCode::Char('s'), KeyModifiers::ALT),
                    IDLE,
                    Action::OpenThreads,
                )],
            ),
            (
                H::Composer,
                "Alt+R",
                vec![(alt(KeyCode::Char('r')), IDLE, Action::ToggleRuns)],
            ),
            (
                H::Composer,
                "Alt+X",
                vec![
                    (alt(KeyCode::Char('x')), IDLE, Action::ToggleTodoPopup),
                    (alt(KeyCode::Char('x')), TYPING, Action::ToggleTodoPopup),
                ],
            ),
            (
                H::Composer,
                "Alt+M",
                vec![
                    (alt(KeyCode::Char('m')), IDLE, toggle_mesh()),
                    (alt(KeyCode::Char('m')), TYPING, toggle_mesh()),
                ],
            ),
            (
                H::Composer,
                "Alt+Z",
                vec![
                    (alt(KeyCode::Char('z')), IDLE, Action::ToggleNoticeMute),
                    (alt(KeyCode::Char('z')), RUNNING, Action::ToggleNoticeMute),
                ],
            ),
            (
                H::Composer,
                "Alt+A",
                vec![
                    (alt(KeyCode::Char('a')), IDLE, Action::OpenNotices),
                    (alt(KeyCode::Char('a')), TYPING, Action::OpenNotices),
                ],
            ),
            (
                H::Composer,
                "Alt+O",
                vec![
                    (alt(KeyCode::Char('o')), IDLE, Action::ArmLeader),
                    (alt(KeyCode::Char('o')), PALETTE, Action::ArmLeader),
                ],
            ),
            (
                H::Composer,
                "?",
                vec![
                    (letter('?'), IDLE, Action::ToggleHelp),
                    (
                        shift(KeyCode::Char('?')),
                        VI_NORMAL_EMPTY,
                        Action::ToggleHelp,
                    ),
                ],
            ),
            (
                H::Composer,
                "Ctrl+Up / Ctrl+Down",
                vec![
                    (control(KeyCode::Up), IDLE, Action::FocusPrev),
                    (control(KeyCode::Down), IDLE, Action::FocusNext),
                ],
            ),
            (
                H::Composer,
                "Esc",
                vec![
                    (plain(KeyCode::Esc), FOCUSED, Action::ClearFocus),
                    (plain(KeyCode::Esc), VI_INSERT, Action::ViNormal),
                    (plain(KeyCode::Esc), IDLE, Action::IdleEsc),
                ],
            ),
            (
                H::Composer,
                "Ctrl+C",
                vec![
                    (ctrl('c'), TYPING, Action::ClearComposer),
                    (ctrl('c'), IDLE, Action::Quit),
                ],
            ),
            (
                H::Composer,
                "Ctrl+D",
                vec![(ctrl('d'), IDLE, Action::Quit), typed(ctrl('d'), TYPING)],
            ),
            (
                H::ComposerEditing,
                "Left / Right / Ctrl+F",
                vec![
                    typed(plain(KeyCode::Left), TYPING),
                    typed(plain(KeyCode::Right), MULTI_LINE),
                    typed(ctrl('f'), TYPING),
                ],
            ),
            (
                H::ComposerEditing,
                "Up / Down / Ctrl+P / Ctrl+N",
                vec![
                    typed(plain(KeyCode::Up), MULTI_LINE),
                    typed(plain(KeyCode::Down), MULTI_LINE),
                    typed(ctrl('p'), MULTI_LINE),
                    typed(ctrl('n'), MULTI_LINE),
                ],
            ),
            (
                H::ComposerEditing,
                "Ctrl+Left / Ctrl+Right / Alt+B / Alt+F",
                vec![
                    typed(control(KeyCode::Left), TYPING),
                    typed(control(KeyCode::Right), TYPING),
                    typed(alt(KeyCode::Char('b')), TYPING),
                    typed(alt(KeyCode::Char('f')), MULTI_LINE),
                ],
            ),
            (
                H::ComposerEditing,
                "Alt+[ / Alt+] / Alt+P / Alt+N",
                vec![
                    typed(alt(KeyCode::Char('[')), MULTI_LINE),
                    typed(alt(KeyCode::Char(']')), MULTI_LINE),
                    typed(alt(KeyCode::Char('p')), MULTI_LINE),
                    typed(alt(KeyCode::Char('n')), MULTI_LINE),
                ],
            ),
            (
                H::ComposerEditing,
                "Home / End / Ctrl+E",
                vec![
                    typed(plain(KeyCode::Home), TYPING),
                    typed(plain(KeyCode::End), TYPING),
                    typed(ctrl('e'), MULTI_LINE),
                ],
            ),
            (
                H::ComposerEditing,
                "Alt+< / Alt+>",
                vec![
                    typed(alt(KeyCode::Char('<')), MULTI_LINE),
                    typed(alt(KeyCode::Char('>')), MULTI_LINE),
                ],
            ),
            (
                H::ComposerEditing,
                "Tab",
                vec![typed(plain(KeyCode::Tab), TYPING)],
            ),
            (
                H::ComposerEditing,
                "Backspace / Delete",
                vec![
                    typed(plain(KeyCode::Backspace), TYPING),
                    typed(plain(KeyCode::Delete), TYPING),
                ],
            ),
            (
                H::ComposerEditing,
                "Ctrl+W / Alt+Backspace",
                vec![
                    typed(ctrl('w'), TYPING),
                    typed(alt(KeyCode::Backspace), TYPING),
                ],
            ),
            (
                H::ComposerEditing,
                "Alt+D / Alt+Delete",
                vec![
                    typed(alt(KeyCode::Char('d')), TYPING),
                    typed(alt(KeyCode::Delete), TYPING),
                ],
            ),
            (H::ComposerEditing, "Ctrl+K", vec![typed(ctrl('k'), TYPING)]),
            (
                H::ComposerEditing,
                "Ctrl+U",
                vec![
                    (ctrl('u'), MULTI_LINE, Action::DeleteToLineHead),
                    (ctrl('u'), INPUT, Action::DeleteToLineHead),
                ],
            ),
            (H::ComposerEditing, "Ctrl+Y", vec![typed(ctrl('y'), IDLE)]),
            (
                H::ComposerEditing,
                "Ctrl+_ / Ctrl+/ / Ctrl+7",
                vec![
                    (control(KeyCode::Char('_')), TYPING, Action::Undo),
                    (control(KeyCode::Char('/')), VI_INSERT_TYPING, Action::Undo),
                    (control(KeyCode::Char('7')), CUSTOM_FIELD, Action::Undo),
                    (kitty_ctrl_underscore(), TYPING, Action::Undo),
                    (kitty_ctrl_underscore(), INPUT, Action::Undo),
                ],
            ),
            (
                H::ComposerEditing,
                "Shift+Left / Shift+Right",
                vec![
                    typed(shift(KeyCode::Left), TYPING),
                    typed(shift(KeyCode::Right), MULTI_LINE),
                ],
            ),
            (
                H::TurnRunning,
                "Esc",
                vec![(plain(KeyCode::Esc), RUNNING, Action::Interrupt)],
            ),
            (
                H::TurnRunning,
                "Ctrl+C",
                vec![(ctrl('c'), RUNNING_TYPING, Action::InterruptDroppingHeld)],
            ),
            (
                H::TurnRunning,
                "Enter",
                vec![(plain(KeyCode::Enter), RUNNING_TYPING, Action::QueueInput)],
            ),
            (
                H::Question,
                "y / n",
                vec![
                    (
                        letter('y'),
                        CONFIRM,
                        Action::Answer(PromptAnswer::Confirmed(true)),
                    ),
                    (
                        letter('n'),
                        CONFIRM,
                        Action::Answer(PromptAnswer::Confirmed(false)),
                    ),
                ],
            ),
            (
                H::Question,
                "a",
                vec![(letter('a'), CONFIRM, Action::AnswerYesForSession)],
            ),
            (
                H::Question,
                "Enter",
                vec![
                    (
                        plain(KeyCode::Enter),
                        CONFIRM,
                        Action::Answer(PromptAnswer::Confirmed(false)),
                    ),
                    (
                        plain(KeyCode::Enter),
                        CONFIRM_NO_TOOL,
                        Action::Answer(PromptAnswer::Confirmed(true)),
                    ),
                    (plain(KeyCode::Enter), INPUT, Action::SubmitModalInput),
                    (plain(KeyCode::Enter), SELECT, Action::SubmitModalChoice),
                ],
            ),
            (
                H::Question,
                "Up / Down / j / k",
                vec![
                    (plain(KeyCode::Up), SELECT, Action::ModalMove(-1)),
                    (plain(KeyCode::Down), CHECKBOX, Action::ModalMove(1)),
                    (letter('j'), SELECT, Action::ModalMove(1)),
                    (letter('k'), CHECKBOX, Action::ModalMove(-1)),
                ],
            ),
            (
                H::Question,
                "Space",
                vec![(letter(' '), CHECKBOX, Action::ModalToggle)],
            ),
            (
                H::Question,
                "1-9",
                (1..=9u8)
                    .map(|n| {
                        (
                            letter(char::from(b'0' + n)),
                            SELECT,
                            Action::ModalJump(usize::from(n - 1)),
                        )
                    })
                    .collect(),
            ),
            (
                H::Question,
                "PgUp / PgDn",
                vec![
                    (
                        plain(KeyCode::PageUp),
                        OVERFLOW_CONFIRM,
                        Action::QuestionPage(-1),
                    ),
                    (
                        plain(KeyCode::PageDown),
                        OVERFLOW_INPUT,
                        Action::QuestionPage(1),
                    ),
                    (
                        plain(KeyCode::PageDown),
                        OVERFLOW_SELECT,
                        Action::QuestionPage(1),
                    ),
                ],
            ),
            (
                H::Question,
                "Shift+Up / Shift+Down",
                vec![
                    (
                        shift(KeyCode::Up),
                        OVERFLOW_SELECT,
                        Action::QuestionScroll(-1),
                    ),
                    (
                        shift(KeyCode::Down),
                        OVERFLOW_INPUT,
                        Action::QuestionScroll(1),
                    ),
                ],
            ),
            (
                H::Question,
                "Ctrl+D / Ctrl+U",
                vec![
                    (ctrl('d'), OVERFLOW_CONFIRM, Action::QuestionHalfPage(1)),
                    (ctrl('u'), OVERFLOW_SELECT, Action::QuestionHalfPage(-1)),
                ],
            ),
            (
                H::Question,
                "Up / Down",
                vec![
                    (
                        plain(KeyCode::Up),
                        OVERFLOW_CONFIRM,
                        Action::QuestionScroll(-1),
                    ),
                    (
                        plain(KeyCode::Down),
                        OVERFLOW_CONFIRM,
                        Action::QuestionScroll(1),
                    ),
                ],
            ),
            (
                H::Question,
                "Ctrl+T",
                vec![
                    (ctrl('t'), OVERFLOW_CONFIRM, Action::OpenQuestionPager),
                    (ctrl('t'), OVERFLOW_INPUT, Action::OpenQuestionPager),
                ],
            ),
            (H::Question, "Mouse wheel", vec![]),
            (
                H::Question,
                "Esc",
                vec![
                    (plain(KeyCode::Esc), PASSWORD, cancelled()),
                    (plain(KeyCode::Esc), CONFIRM, cancelled()),
                    (plain(KeyCode::Esc), CHECKBOX, cancelled()),
                ],
            ),
            (
                H::Question,
                "Ctrl+C",
                vec![
                    (
                        ctrl('c'),
                        CUSTOM_FIELD,
                        Action::Answer(PromptAnswer::Interrupted),
                    ),
                    (
                        ctrl('c'),
                        CONFIRM,
                        Action::Answer(PromptAnswer::Interrupted),
                    ),
                    (ctrl('c'), SELECT, Action::Answer(PromptAnswer::Interrupted)),
                ],
            ),
            (
                H::Bands,
                "Up / Down / Tab / Shift+Tab",
                vec![
                    (plain(KeyCode::Up), PALETTE, Action::PaletteMove(-1)),
                    (plain(KeyCode::Down), SEARCH, Action::PaletteMove(1)),
                    (plain(KeyCode::Tab), PALETTE, Action::PaletteMove(1)),
                    (plain(KeyCode::BackTab), REWIND, Action::PaletteMove(-1)),
                ],
            ),
            (
                H::Bands,
                "Enter",
                vec![
                    (plain(KeyCode::Enter), PALETTE, Action::PaletteAccept),
                    (plain(KeyCode::Enter), SEARCH, Action::PaletteAccept),
                ],
            ),
            (
                H::Bands,
                "Backspace",
                vec![(plain(KeyCode::Backspace), SEARCH, Action::PopupBackspace)],
            ),
            (
                H::Bands,
                "Esc / Ctrl+C / Ctrl+D",
                vec![
                    (plain(KeyCode::Esc), PALETTE, Action::ClosePopup),
                    (ctrl('c'), RUNNING_PALETTE, Action::ClosePopup),
                    (ctrl('d'), REWIND, Action::ClosePopup),
                ],
            ),
            (
                H::Roster,
                "j / k / Up / Down / Tab / Shift+Tab",
                vec![
                    (letter('j'), ROSTER, Action::RosterMove(1)),
                    (letter('k'), ROSTER, Action::RosterMove(-1)),
                    (plain(KeyCode::Up), ROSTER, Action::RosterMove(-1)),
                    (plain(KeyCode::Down), ROSTER, Action::RosterMove(1)),
                    (plain(KeyCode::Tab), ROSTER, Action::RosterMove(1)),
                    (plain(KeyCode::BackTab), ROSTER, Action::RosterMove(-1)),
                ],
            ),
            (
                H::Roster,
                "Ctrl+D / Ctrl+U",
                vec![
                    (ctrl('d'), ROSTER, Action::RosterHalfPage(1)),
                    (ctrl('u'), ROSTER, Action::RosterHalfPage(-1)),
                ],
            ),
            (
                H::Roster,
                "l / Right",
                vec![
                    (letter('l'), ROSTER, Action::RosterUnfold),
                    (plain(KeyCode::Right), ROSTER, Action::RosterUnfold),
                ],
            ),
            (
                H::Roster,
                "h / Left",
                vec![
                    (letter('h'), ROSTER, Action::RosterFold),
                    (plain(KeyCode::Left), ROSTER, Action::RosterFold),
                ],
            ),
            (
                H::Roster,
                "Space",
                vec![(plain(KeyCode::Char(' ')), ROSTER, Action::RosterToggle)],
            ),
            (
                H::Roster,
                "x",
                vec![(letter('x'), RUNNING_ROSTER, Action::RosterCancel)],
            ),
            (
                H::Roster,
                "o",
                vec![(letter('o'), ROSTER, Action::RosterOpen)],
            ),
            (
                H::Roster,
                "t / Alt+S",
                vec![
                    (letter('t'), ROSTER, Action::OpenThreads),
                    (
                        press(KeyCode::Char('s'), KeyModifiers::ALT),
                        ROSTER,
                        Action::OpenThreads,
                    ),
                ],
            ),
            (
                H::Roster,
                "Enter",
                vec![(plain(KeyCode::Enter), RUNNING_ROSTER, Action::RosterAnswer)],
            ),
            (
                H::Roster,
                "Ctrl+T",
                vec![(ctrl('t'), ROSTER, Action::OpenPager)],
            ),
            (H::Roster, "Mouse wheel", vec![]),
            (
                H::Roster,
                "q / Alt+Q / Esc / Ctrl+C / Alt+T",
                vec![
                    (letter('q'), ROSTER, Action::ToggleRoster),
                    (alt(KeyCode::Char('q')), ROSTER, Action::ToggleRoster),
                    (plain(KeyCode::Esc), ROSTER, Action::ToggleRoster),
                    (ctrl('c'), RUNNING_ROSTER, Action::ToggleRoster),
                    (
                        press(KeyCode::Char('t'), KeyModifiers::ALT),
                        ROSTER,
                        Action::ToggleRoster,
                    ),
                ],
            ),
            (
                H::ViNormal,
                "h / j / k / l",
                vec![
                    (letter('h'), VI_NORMAL, Action::ViMotion(ViMotion::Back)),
                    (letter('j'), VI_NORMAL, Action::ViMotion(ViMotion::Down)),
                    (letter('k'), VI_NORMAL, Action::ViMotion(ViMotion::Up)),
                    (letter('l'), VI_NORMAL, Action::ViMotion(ViMotion::Forward)),
                ],
            ),
            (
                H::ViNormal,
                "w / b",
                vec![
                    (
                        letter('w'),
                        VI_NORMAL,
                        Action::ViMotion(ViMotion::WordForward),
                    ),
                    (letter('b'), VI_NORMAL, Action::ViMotion(ViMotion::WordBack)),
                ],
            ),
            (
                H::ViNormal,
                "0 / $",
                vec![
                    (letter('0'), VI_NORMAL, Action::ViMotion(ViMotion::Head)),
                    (letter('$'), VI_NORMAL, Action::ViMotion(ViMotion::End)),
                ],
            ),
            (
                H::ViNormal,
                "x",
                vec![(letter('x'), VI_NORMAL, Action::ViDeleteChar)],
            ),
            (
                H::ViNormal,
                "dd",
                vec![(letter('d'), VI_NORMAL, Action::ViDeleteLine)],
            ),
            (
                H::ViNormal,
                "i / a / A",
                vec![
                    (letter('i'), VI_NORMAL, Action::ViInsert { append: None }),
                    (
                        letter('a'),
                        VI_NORMAL,
                        Action::ViInsert {
                            append: Some(ViMotion::Forward),
                        },
                    ),
                    (
                        shift(KeyCode::Char('A')),
                        VI_NORMAL,
                        Action::ViInsert {
                            append: Some(ViMotion::End),
                        },
                    ),
                ],
            ),
            (
                H::Pager,
                "j / k / Up / Down",
                vec![
                    (letter('j'), BROWSE, Action::PagerScroll(1)),
                    (letter('k'), BROWSE, Action::PagerScroll(-1)),
                    (plain(KeyCode::Up), BROWSE, Action::PagerScroll(-1)),
                    (plain(KeyCode::Down), BROWSE, Action::PagerScroll(1)),
                ],
            ),
            (
                H::Pager,
                "Space / PgDn / PgUp",
                vec![
                    (letter(' '), BROWSE, Action::PagerPage(1)),
                    (plain(KeyCode::PageDown), BROWSE, Action::PagerPage(1)),
                    (plain(KeyCode::PageUp), BROWSE, Action::PagerPage(-1)),
                ],
            ),
            (
                H::Pager,
                "Ctrl+D / Ctrl+U",
                vec![
                    (ctrl('d'), BROWSE, Action::PagerHalfPage(1)),
                    (ctrl('u'), BROWSE, Action::PagerHalfPage(-1)),
                ],
            ),
            (
                H::Pager,
                "g / Home / G / End",
                vec![
                    (letter('g'), BROWSE, Action::PagerTop),
                    (plain(KeyCode::Home), BROWSE, Action::PagerTop),
                    (letter('G'), BROWSE, Action::PagerBottom),
                    (plain(KeyCode::End), BROWSE, Action::PagerBottom),
                ],
            ),
            (
                H::Pager,
                "/",
                vec![(letter('/'), BROWSE, Action::PagerFindOpen)],
            ),
            (
                H::Pager,
                "n / N",
                vec![
                    (letter('n'), BROWSE, Action::PagerFindNext { forward: true }),
                    (
                        letter('N'),
                        BROWSE,
                        Action::PagerFindNext { forward: false },
                    ),
                ],
            ),
            (
                H::Pager,
                "Tab",
                vec![(plain(KeyCode::Tab), BROWSE, Action::OpenThreads)],
            ),
            (
                H::Pager,
                "Ctrl+Up / Ctrl+Down",
                vec![
                    (control(KeyCode::Up), CHILD_BROWSE, Action::PagerFocusPrev),
                    (control(KeyCode::Down), CHILD_BROWSE, Action::PagerFocusNext),
                ],
            ),
            (
                H::Pager,
                "Enter",
                vec![(
                    plain(KeyCode::Enter),
                    CHILD_BROWSE,
                    Action::PagerToggleFocused,
                )],
            ),
            (
                H::Pager,
                "Alt+C",
                vec![(
                    alt(KeyCode::Char('c')),
                    CHILD_BROWSE,
                    Action::CopyToolOutput,
                )],
            ),
            (H::Pager, "Mouse wheel", vec![]),
            (
                H::Pager,
                "q / Alt+Q / Esc / Ctrl+C / Ctrl+T",
                vec![
                    (letter('q'), BROWSE, Action::ClosePager),
                    (alt(KeyCode::Char('q')), BROWSE, Action::ClosePager),
                    (plain(KeyCode::Esc), BROWSE, Action::ClosePager),
                    (ctrl('c'), BROWSE, Action::ClosePager),
                    (ctrl('t'), BROWSE, Action::ClosePager),
                ],
            ),
            (
                H::PagerFind,
                "Enter",
                vec![(plain(KeyCode::Enter), FIND, Action::PagerFindSubmit)],
            ),
            (
                H::PagerFind,
                "Backspace",
                vec![(plain(KeyCode::Backspace), FIND, Action::PagerFindBackspace)],
            ),
            (
                H::PagerFind,
                "Esc / Ctrl+C",
                vec![
                    (plain(KeyCode::Esc), FIND, Action::PagerFindCancel),
                    (ctrl('c'), FIND, Action::PagerFindCancel),
                ],
            ),
            (
                H::ThreadPicker,
                "j / k / Up / Down",
                vec![
                    (letter('j'), PICKER, Action::ThreadPickerMove(1)),
                    (letter('k'), PICKER, Action::ThreadPickerMove(-1)),
                    (plain(KeyCode::Up), PICKER, Action::ThreadPickerMove(-1)),
                    (plain(KeyCode::Down), PICKER, Action::ThreadPickerMove(1)),
                ],
            ),
            (
                H::ThreadPicker,
                "Ctrl+D / Ctrl+U",
                vec![
                    (ctrl('d'), PICKER, Action::ThreadPickerHalfPage(1)),
                    (ctrl('u'), PICKER, Action::ThreadPickerHalfPage(-1)),
                ],
            ),
            (
                H::ThreadPicker,
                "l / Right",
                vec![
                    (letter('l'), PICKER, Action::ThreadPickerUnfold),
                    (plain(KeyCode::Right), PICKER, Action::ThreadPickerUnfold),
                ],
            ),
            (
                H::ThreadPicker,
                "h / Left",
                vec![
                    (letter('h'), PICKER, Action::ThreadPickerFold),
                    (plain(KeyCode::Left), PICKER, Action::ThreadPickerFold),
                ],
            ),
            (
                H::ThreadPicker,
                "Space",
                vec![(
                    plain(KeyCode::Char(' ')),
                    PICKER,
                    Action::ThreadPickerToggle,
                )],
            ),
            (
                H::ThreadPicker,
                "Enter / o",
                vec![
                    (plain(KeyCode::Enter), PICKER, Action::ThreadPickerChoose),
                    (letter('o'), PICKER, Action::ThreadPickerChoose),
                ],
            ),
            (
                H::ThreadPicker,
                "q / Alt+Q / Esc / Tab / Ctrl+C",
                vec![
                    (letter('q'), PICKER, Action::CloseThreadPicker),
                    (alt(KeyCode::Char('q')), PICKER, Action::CloseThreadPicker),
                    (plain(KeyCode::Esc), PICKER, Action::CloseThreadPicker),
                    (plain(KeyCode::Tab), PICKER, Action::CloseThreadPicker),
                    (ctrl('c'), PICKER, Action::CloseThreadPicker),
                ],
            ),
            (
                H::TodoPopup,
                "j / k / Up / Down",
                vec![
                    (letter('j'), TODO, Action::TodoPopupMove(1)),
                    (letter('k'), TODO, Action::TodoPopupMove(-1)),
                    (plain(KeyCode::Up), TODO, Action::TodoPopupMove(-1)),
                    (plain(KeyCode::Down), TODO, Action::TodoPopupMove(1)),
                ],
            ),
            (
                H::TodoPopup,
                "l / Right",
                vec![
                    (letter('l'), TODO, Action::TodoPopupUnfold),
                    (plain(KeyCode::Right), TODO, Action::TodoPopupUnfold),
                ],
            ),
            (
                H::TodoPopup,
                "h / Left",
                vec![
                    (letter('h'), TODO, Action::TodoPopupFold),
                    (plain(KeyCode::Left), TODO, Action::TodoPopupFold),
                ],
            ),
            (
                H::TodoPopup,
                "Space",
                vec![(letter(' '), TODO, Action::TodoPopupToggleFold)],
            ),
            (
                H::TodoPopup,
                "Enter",
                vec![(plain(KeyCode::Enter), TODO, Action::TodoPopupShowReason)],
            ),
            (
                H::TodoPopup,
                "PgUp / PgDn",
                vec![
                    (plain(KeyCode::PageUp), TODO, Action::TodoPopupPage(-1)),
                    (plain(KeyCode::PageDown), TODO, Action::TodoPopupPage(1)),
                ],
            ),
            (
                H::TodoPopup,
                "Ctrl+D / Ctrl+U",
                vec![
                    (ctrl('d'), TODO, Action::TodoPopupHalfPage(1)),
                    (ctrl('u'), TODO, Action::TodoPopupHalfPage(-1)),
                ],
            ),
            (
                H::TodoPopup,
                "Home / End",
                vec![
                    (plain(KeyCode::Home), TODO, Action::TodoPopupTop),
                    (plain(KeyCode::End), TODO, Action::TodoPopupBottom),
                ],
            ),
            (H::TodoPopup, "Mouse wheel", vec![]),
            (
                H::TodoPopup,
                "q / Alt+Q / Esc / Ctrl+C / Alt+X",
                vec![
                    (letter('q'), TODO, Action::ToggleTodoPopup),
                    (alt(KeyCode::Char('q')), TODO, Action::ToggleTodoPopup),
                    (plain(KeyCode::Esc), TODO, Action::ToggleTodoPopup),
                    (ctrl('c'), TODO, Action::ToggleTodoPopup),
                    (alt(KeyCode::Char('x')), TODO, Action::ToggleTodoPopup),
                ],
            ),
            (
                H::NoticeList,
                "j / k / Up / Down",
                vec![
                    (letter('j'), NOTICES, Action::NoticesMove(1)),
                    (letter('k'), NOTICES, Action::NoticesMove(-1)),
                    (plain(KeyCode::Up), NOTICES, Action::NoticesMove(-1)),
                    (plain(KeyCode::Down), NOTICES, Action::NoticesMove(1)),
                ],
            ),
            (
                H::NoticeList,
                "PgUp / PgDn",
                vec![
                    (plain(KeyCode::PageUp), NOTICES, Action::NoticesPage(-1)),
                    (plain(KeyCode::PageDown), NOTICES, Action::NoticesPage(1)),
                ],
            ),
            (
                H::NoticeList,
                "Enter",
                vec![(plain(KeyCode::Enter), NOTICES, Action::OpenNotice)],
            ),
            (
                H::NoticeList,
                "d",
                vec![(letter('d'), NOTICES, Action::DismissNotice)],
            ),
            (
                H::NoticeList,
                "D",
                vec![(letter('D'), NOTICES, Action::DismissAllNotices)],
            ),
            (H::NoticeList, "Mouse wheel", vec![]),
            (
                H::NoticeList,
                "q / Alt+Q / Esc / Ctrl+C / Alt+A",
                vec![
                    (letter('q'), NOTICES, Action::CloseNotices),
                    (alt(KeyCode::Char('q')), NOTICES, Action::CloseNotices),
                    (plain(KeyCode::Esc), NOTICES, Action::CloseNotices),
                    (ctrl('c'), NOTICES, Action::CloseNotices),
                    (alt(KeyCode::Char('a')), NOTICES, Action::CloseNotices),
                ],
            ),
            (
                H::NoticeOpen,
                "j / k / Up / Down",
                vec![
                    (letter('j'), NOTICE_BODY, Action::NoticeScroll(1)),
                    (letter('k'), NOTICE_BODY, Action::NoticeScroll(-1)),
                    (plain(KeyCode::Up), NOTICE_BODY, Action::NoticeScroll(-1)),
                    (plain(KeyCode::Down), NOTICE_BODY, Action::NoticeScroll(1)),
                    (letter('j'), NOTICE_LIST, Action::NoticesMove(1)),
                    (letter('k'), NOTICE_LIST, Action::NoticesMove(-1)),
                    (plain(KeyCode::Up), NOTICE_LIST, Action::NoticesMove(-1)),
                    (plain(KeyCode::Down), NOTICE_LIST, Action::NoticesMove(1)),
                ],
            ),
            (
                H::NoticeOpen,
                "PgUp / PgDn",
                vec![
                    (plain(KeyCode::PageUp), NOTICE_BODY, Action::NoticePage(-1)),
                    (plain(KeyCode::PageDown), NOTICE_BODY, Action::NoticePage(1)),
                    (plain(KeyCode::PageUp), NOTICE_LIST, Action::NoticesPage(-1)),
                    (
                        plain(KeyCode::PageDown),
                        NOTICE_LIST,
                        Action::NoticesPage(1),
                    ),
                ],
            ),
            (
                H::NoticeOpen,
                "c",
                vec![
                    (letter('c'), NOTICE_BODY, Action::NoticeToComposer),
                    (letter('c'), NOTICE_LIST, Action::NoticeToComposer),
                ],
            ),
            (
                H::NoticeOpen,
                "d",
                vec![
                    (letter('d'), NOTICE_BODY, Action::DismissNotice),
                    (letter('d'), NOTICE_LIST, Action::DismissNotice),
                ],
            ),
            (
                H::NoticeOpen,
                "D",
                vec![
                    (letter('D'), NOTICE_BODY, Action::DismissAllNotices),
                    (letter('D'), NOTICE_LIST, Action::DismissAllNotices),
                ],
            ),
            (
                H::NoticeOpen,
                "Tab / h / Left",
                vec![
                    (plain(KeyCode::Tab), NOTICE_BODY, Action::FocusNoticeList),
                    (letter('h'), NOTICE_BODY, Action::FocusNoticeList),
                    (plain(KeyCode::Left), NOTICE_BODY, Action::FocusNoticeList),
                ],
            ),
            (
                H::NoticeOpen,
                "Enter / l / Right",
                vec![
                    (plain(KeyCode::Enter), NOTICE_LIST, Action::FocusNoticeBody),
                    (letter('l'), NOTICE_LIST, Action::FocusNoticeBody),
                    (plain(KeyCode::Right), NOTICE_LIST, Action::FocusNoticeBody),
                ],
            ),
            (H::NoticeOpen, "Mouse wheel", vec![]),
            (
                H::NoticeOpen,
                "q / Alt+Q / Esc / Ctrl+C",
                vec![
                    (letter('q'), NOTICE_BODY, Action::CloseNotice),
                    (alt(KeyCode::Char('q')), NOTICE_BODY, Action::CloseNotice),
                    (plain(KeyCode::Esc), NOTICE_BODY, Action::CloseNotice),
                    (ctrl('c'), NOTICE_BODY, Action::CloseNotice),
                    (letter('q'), NOTICE_LIST, Action::CloseNotice),
                    (alt(KeyCode::Char('q')), NOTICE_LIST, Action::CloseNotice),
                    (plain(KeyCode::Esc), NOTICE_LIST, Action::CloseNotice),
                    (ctrl('c'), NOTICE_LIST, Action::CloseNotice),
                ],
            ),
            (H::Leader, "a", vec![opens('a', PopupId::Agents)]),
            (H::Leader, "s", vec![opens('s', PopupId::Sessions)]),
            (H::Leader, "o", vec![opens('o', PopupId::Models)]),
            (H::Leader, "r", vec![opens('r', PopupId::Roles)]),
            (H::Leader, "g", vec![opens('g', PopupId::Rags)]),
            (H::Leader, "t", vec![opens('t', PopupId::Tools)]),
            (H::Leader, "k", vec![opens('k', PopupId::Skills)]),
            (H::Leader, "m", vec![opens('m', PopupId::Mcp)]),
            (H::Leader, "v", vec![opens('v', PopupId::Vault)]),
            (H::Leader, "c", vec![opens('c', PopupId::Clients)]),
            (H::Leader, "e", vec![opens('e', PopupId::Mesh)]),
            (
                H::Leader,
                "Alt+O",
                vec![(alt(KeyCode::Char('o')), LEADER, Action::OpenLastPopup)],
            ),
            (
                H::Leader,
                "Esc",
                vec![(plain(KeyCode::Esc), LEADER, Action::DisarmLeader)],
            ),
            (
                H::Popups,
                "j / k / Up / Down",
                vec![
                    (letter('j'), POPUP_LIST, to_popup(PopupKey::Down)),
                    (letter('k'), POPUP_DETAIL, to_popup(PopupKey::Up)),
                    (plain(KeyCode::Up), POPUP_LIST, to_popup(PopupKey::Up)),
                    (plain(KeyCode::Down), POPUP_DETAIL, to_popup(PopupKey::Down)),
                ],
            ),
            (
                H::Popups,
                "PgUp / PgDn",
                vec![
                    (
                        plain(KeyCode::PageUp),
                        POPUP_LIST,
                        to_popup(PopupKey::PageUp),
                    ),
                    (
                        plain(KeyCode::PageDown),
                        POPUP_DETAIL,
                        to_popup(PopupKey::PageDown),
                    ),
                ],
            ),
            (
                H::Popups,
                "Left / Right",
                vec![
                    (plain(KeyCode::Left), POPUP_DETAIL, to_popup(PopupKey::Left)),
                    (plain(KeyCode::Right), POPUP_LIST, to_popup(PopupKey::Right)),
                ],
            ),
            (
                H::Popups,
                "Tab / Shift+Tab",
                vec![
                    (plain(KeyCode::Tab), POPUP_LIST, to_popup(PopupKey::Tab)),
                    (
                        plain(KeyCode::BackTab),
                        POPUP_DETAIL,
                        to_popup(PopupKey::BackTab),
                    ),
                ],
            ),
            (
                H::Popups,
                "Enter",
                vec![(plain(KeyCode::Enter), POPUP_LIST, to_popup(PopupKey::Enter))],
            ),
            (
                H::Popups,
                "Space",
                vec![(letter(' '), POPUP_LIST, to_popup(PopupKey::Space))],
            ),
            (
                H::Popups,
                "/",
                vec![(letter('/'), POPUP_LIST, to_popup(PopupKey::Filter))],
            ),
            (
                H::Popups,
                "v/1-9",
                ['v', '1', '2', '3', '4', '5', '6', '7', '8', '9']
                    .map(acts)
                    .to_vec(),
            ),
            (H::Popups, "c", vec![acts('c')]),
            (H::Popups, "r", vec![acts('r')]),
            (
                H::Popups,
                "?",
                vec![
                    (letter('?'), POPUP_LIST, Action::ToggleHelp),
                    (letter('?'), SIGN_IN, Action::ToggleHelp),
                ],
            ),
            (
                H::Popups,
                "Alt+M",
                vec![
                    (alt(KeyCode::Char('m')), POPUP_LIST, toggle_mesh()),
                    (alt(KeyCode::Char('m')), POPUP_FILTER, toggle_mesh()),
                ],
            ),
            (
                H::Popups,
                "Esc",
                vec![
                    (plain(KeyCode::Esc), POPUP_LIST, to_popup(PopupKey::Esc)),
                    (plain(KeyCode::Esc), POPUP_FILTER, to_popup(PopupKey::Esc)),
                ],
            ),
            (
                H::Popups,
                "q / Alt+Q / Ctrl+C",
                vec![
                    (letter('q'), POPUP_LIST, Action::PopupClose),
                    (alt(KeyCode::Char('q')), POPUP_FILTER, Action::PopupClose),
                    (ctrl('c'), POPUP_FORM, Action::PopupClose),
                ],
            ),
            (H::McpPopup, "e / d", vec![acts('e'), acts('d')]),
            (H::McpPopup, "a", vec![acts('a')]),
            (H::McpPopup, "n", vec![acts('n')]),
            (H::McpPopup, "E", vec![acts('E')]),
            (H::McpPopup, "v", vec![acts('v')]),
            (
                H::ToolsPopup,
                "Space",
                vec![(letter(' '), POPUP_LIST, to_popup(PopupKey::Space))],
            ),
            (
                H::SkillsPopup,
                "Enter",
                vec![(
                    plain(KeyCode::Enter),
                    POPUP_DETAIL,
                    to_popup(PopupKey::Enter),
                )],
            ),
            (
                H::SkillsPopup,
                "Space",
                vec![(letter(' '), POPUP_LIST, to_popup(PopupKey::Space))],
            ),
            (H::SkillsPopup, "e", vec![acts('e')]),
            (H::SkillsPopup, "n", vec![acts('n')]),
            (H::SkillsPopup, "D", vec![acts('D')]),
            (H::VaultPopup, "r", vec![acts('r')]),
            (H::VaultPopup, "u", vec![acts('u')]),
            (H::VaultPopup, "n", vec![acts('n')]),
            (H::VaultPopup, "D", vec![acts('D')]),
            (H::VaultPopup, "c", vec![acts('c')]),
            (H::ClientsPopup, "a", vec![acts('a')]),
            (H::ClientsPopup, "m", vec![acts('m')]),
            (H::ClientsPopup, "n", vec![acts('n')]),
            (H::ClientsPopup, "D", vec![acts('D')]),
            (H::ClientsPopup, "c", vec![acts('c')]),
            (
                H::ModelsPopup,
                "Enter",
                vec![(plain(KeyCode::Enter), POPUP_LIST, to_popup(PopupKey::Enter))],
            ),
            (
                H::RolesPopup,
                "Enter",
                vec![(plain(KeyCode::Enter), POPUP_LIST, to_popup(PopupKey::Enter))],
            ),
            (H::RolesPopup, "x", vec![acts('x')]),
            (H::RolesPopup, "n", vec![acts('n')]),
            (H::RolesPopup, "D", vec![acts('D')]),
            (
                H::RagsPopup,
                "Enter",
                vec![(plain(KeyCode::Enter), POPUP_LIST, to_popup(PopupKey::Enter))],
            ),
            (H::RagsPopup, "x", vec![acts('x')]),
            (H::RagsPopup, "R", vec![acts('R')]),
            (H::RagsPopup, "e", vec![acts('e')]),
            (H::RagsPopup, "s", vec![acts('s')]),
            (H::RagsPopup, "i", vec![acts('i')]),
            (H::RagsPopup, "n", vec![acts('n')]),
            (H::RagsPopup, "a", vec![acts('a')]),
            (
                H::SessionsPopup,
                "Enter",
                vec![(plain(KeyCode::Enter), POPUP_LIST, to_popup(PopupKey::Enter))],
            ),
            (H::SessionsPopup, "n", vec![acts('n')]),
            (H::SessionsPopup, "x", vec![acts('x')]),
            (H::SessionsPopup, "D", vec![acts('D')]),
            (H::SessionsPopup, "s", vec![acts('s')]),
            (
                H::AgentsPopup,
                "Enter",
                vec![(plain(KeyCode::Enter), POPUP_LIST, to_popup(PopupKey::Enter))],
            ),
            (H::AgentsPopup, "i", vec![acts('i')]),
            (H::AgentsPopup, "E", vec![acts('E')]),
            (H::AgentsPopup, "x", vec![acts('x')]),
            (
                H::PopupForm,
                "Tab / Shift+Tab",
                vec![
                    (plain(KeyCode::Tab), POPUP_FORM, to_popup(PopupKey::Tab)),
                    (
                        plain(KeyCode::BackTab),
                        POPUP_FORM,
                        to_popup(PopupKey::BackTab),
                    ),
                ],
            ),
            (
                H::PopupForm,
                "Left / Right",
                vec![
                    (plain(KeyCode::Left), POPUP_FORM, to_popup(PopupKey::Left)),
                    (plain(KeyCode::Right), POPUP_FORM, to_popup(PopupKey::Right)),
                ],
            ),
            (
                H::PopupForm,
                "Ctrl+S",
                vec![(ctrl('s'), POPUP_FORM, to_popup(PopupKey::Text(ctrl('s'))))],
            ),
            (
                H::PopupForm,
                "Delete",
                vec![(
                    plain(KeyCode::Delete),
                    POPUP_FORM,
                    to_popup(PopupKey::Text(plain(KeyCode::Delete))),
                )],
            ),
            (
                H::PopupForm,
                "Esc",
                vec![(plain(KeyCode::Esc), POPUP_FORM, to_popup(PopupKey::Esc))],
            ),
            (
                H::PopupDialog,
                "j / k / Up / Down",
                vec![
                    (letter('j'), POPUP_DIALOG, to_popup(PopupKey::Down)),
                    (letter('k'), POPUP_DIALOG, to_popup(PopupKey::Up)),
                    (plain(KeyCode::Up), POPUP_DIALOG, to_popup(PopupKey::Up)),
                    (plain(KeyCode::Down), POPUP_DIALOG, to_popup(PopupKey::Down)),
                ],
            ),
            (
                H::PopupDialog,
                "Enter",
                vec![(
                    plain(KeyCode::Enter),
                    POPUP_DIALOG,
                    to_popup(PopupKey::Enter),
                )],
            ),
            (
                H::PopupDialog,
                "Esc",
                vec![(plain(KeyCode::Esc), POPUP_DIALOG, to_popup(PopupKey::Esc))],
            ),
            (
                H::SignIn,
                "Enter",
                vec![(plain(KeyCode::Enter), SIGN_IN, to_popup(PopupKey::Enter))],
            ),
            (
                H::SignIn,
                "y",
                vec![(letter('y'), SIGN_IN, to_popup(PopupKey::Act('y')))],
            ),
            (
                H::SignIn,
                "o",
                vec![(letter('o'), SIGN_IN, to_popup(PopupKey::Act('o')))],
            ),
            (
                H::SignIn,
                "p",
                vec![(letter('p'), SIGN_IN, to_popup(PopupKey::Act('p')))],
            ),
            (
                H::SignIn,
                "Ctrl+C",
                vec![(ctrl('c'), SIGN_IN, Action::PopupClose)],
            ),
            (
                H::RunsScreen,
                "j / k / Up / Down",
                runs(&[
                    letter('j'),
                    letter('k'),
                    plain(KeyCode::Up),
                    plain(KeyCode::Down),
                ]),
            ),
            (
                H::RunsScreen,
                "Tab / Shift+Tab",
                runs(&[plain(KeyCode::Tab), plain(KeyCode::BackTab)]),
            ),
            (H::RunsScreen, "Enter", runs(&[plain(KeyCode::Enter)])),
            (H::RunsScreen, "Space", runs(&[letter(' ')])),
            (H::RunsScreen, "n", runs(&[letter('n')])),
            (H::RunsScreen, "Ctrl+E", runs(&[ctrl('e')])),
            (H::RunsScreen, "p / s", runs(&[letter('p'), letter('s')])),
            (H::RunsScreen, "x / d", runs(&[letter('x'), letter('d')])),
            (H::RunsScreen, "r", runs(&[letter('r')])),
            (H::RunsScreen, "i", runs(&[letter('i')])),
            (H::RunsScreen, "S / e", runs(&[letter('S'), letter('e')])),
            (
                H::RunsScreen,
                "Ctrl+N / Ctrl+P",
                runs(&[ctrl('n'), ctrl('p')]),
            ),
            (
                H::RunsScreen,
                "PgUp / PgDn",
                runs(&[plain(KeyCode::PageUp), plain(KeyCode::PageDown)]),
            ),
            (H::RunsScreen, "+ / -", runs(&[letter('+'), letter('-')])),
            (H::RunsScreen, "a", runs(&[letter('a')])),
            (H::RunsScreen, "/", runs(&[letter('/')])),
            (
                H::RunsScreen,
                "f / End",
                runs(&[letter('f'), plain(KeyCode::End)]),
            ),
            (H::RunsScreen, "c", runs(&[letter('c')])),
            (H::RunsScreen, "y / n", runs(&[letter('y'), letter('n')])),
            (H::RunsScreen, "?", runs(&[letter('?')])),
            (
                H::RunsScreen,
                "Esc / q",
                runs(&[plain(KeyCode::Esc), letter('q')]),
            ),
            (
                H::RunsScreen,
                "Ctrl+C / Alt+R",
                runs(&[ctrl('c'), alt(KeyCode::Char('r'))]),
            ),
            (
                H::KeyHelp,
                "j / k / Up / Down",
                vec![
                    (letter('j'), HELP, Action::HelpScroll(1)),
                    (letter('k'), HELP, Action::HelpScroll(-1)),
                    (plain(KeyCode::Up), RUNNING_HELP, Action::HelpScroll(-1)),
                    (plain(KeyCode::Down), HELP, Action::HelpScroll(1)),
                ],
            ),
            (
                H::KeyHelp,
                "PgUp / PgDn",
                vec![
                    (plain(KeyCode::PageUp), HELP, Action::HelpPage(-1)),
                    (plain(KeyCode::PageDown), HELP, Action::HelpPage(1)),
                ],
            ),
            (
                H::KeyHelp,
                "Ctrl+D / Ctrl+U",
                vec![
                    (ctrl('d'), RUNNING_HELP, Action::HelpHalfPage(1)),
                    (ctrl('u'), HELP, Action::HelpHalfPage(-1)),
                ],
            ),
            (H::KeyHelp, "Mouse wheel", vec![]),
            (
                H::KeyHelp,
                "? / q / Alt+Q / Esc / Ctrl+C",
                vec![
                    (letter('?'), RUNNING_HELP, Action::ToggleHelp),
                    (letter('q'), HELP, Action::ToggleHelp),
                    (alt(KeyCode::Char('q')), HELP, Action::ToggleHelp),
                    (plain(KeyCode::Esc), RUNNING_HELP, Action::ToggleHelp),
                    (ctrl('c'), HELP, Action::ToggleHelp),
                ],
            ),
        ]
    }

    /// The rows that name a mouse gesture rather than a key, so they
    /// replay nothing; the app's tests pin them.
    fn is_mouse_row(keys: &str) -> bool {
        matches!(keys, "Mouse wheel" | "Shift+drag / Option+drag")
    }

    /// Typing handed on to a field, a filter, the composer or the runs
    /// screen, or a key swallowed: what an unbound key produces.
    fn passes_through(action: &Action) -> bool {
        matches!(
            action,
            Action::ComposerInput(_)
                | Action::ModalInput(_)
                | Action::PopupChar(_)
                | Action::PagerFindChar(_)
                | Action::RunsKey(_)
                | Action::Nothing
        )
    }

    /// A letter or a field's key handed to the open pop-up, which alone
    /// knows what it does there; its area's help rows name the ones it
    /// binds.
    fn popup_decides(action: &Action) -> bool {
        matches!(
            action,
            Action::PopupInput(PopupKey::Act(_) | PopupKey::Text(_))
        )
    }

    /// Every printable ASCII key and every named key, function keys
    /// included, plain and under each modifier.
    fn key_universe() -> Vec<KeyEvent> {
        let modifiers = [
            KeyModifiers::NONE,
            KeyModifiers::SHIFT,
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ];
        let mut codes: Vec<KeyCode> = (b' '..=b'~')
            .map(|byte| KeyCode::Char(char::from(byte)))
            .collect();
        codes.extend([
            KeyCode::Esc,
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Backspace,
            KeyCode::Delete,
            KeyCode::Insert,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::PageUp,
            KeyCode::PageDown,
        ]);
        codes.extend((1..=12).map(KeyCode::F));
        codes
            .into_iter()
            .flat_map(|code| modifiers.map(|modifiers| press(code, modifiers)))
            .collect()
    }

    /// The help's own name for a key, as a label token spells it: the
    /// letter case-folded, Ctrl and Alt kept, and Shift kept only on a
    /// named key, since on a character it is the case or the symbol.
    /// The kitty protocol's Ctrl+Shift+- is the Ctrl+_ the help names.
    fn normalise(key: KeyEvent) -> (KeyCode, KeyModifiers) {
        if key == kitty_ctrl_underscore() {
            return (KeyCode::Char('_'), KeyModifiers::CONTROL);
        }
        let code = lowercase(key.code);
        let mut modifiers =
            key.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        if matches!(code, KeyCode::Char(_) | KeyCode::BackTab) {
            modifiers.remove(KeyModifiers::SHIFT);
        }
        (code, modifiers)
    }

    /// The keys a help row's label names, one token per ` / `-separated
    /// name; panics on a name it cannot read.
    fn label_keys(label: &str) -> Vec<(KeyCode, KeyModifiers)> {
        let mut keys = Vec::new();
        for token in label.split(" / ") {
            match token {
                "1-9" => keys.extend(('1'..='9').map(|c| (KeyCode::Char(c), KeyModifiers::NONE))),
                "v/1-9" => keys.extend(
                    ['v', '1', '2', '3', '4', '5', '6', '7', '8', '9']
                        .map(|c| (KeyCode::Char(c), KeyModifiers::NONE)),
                ),
                "dd" => keys.push((KeyCode::Char('d'), KeyModifiers::NONE)),
                "Shift+Tab" => keys.push((KeyCode::BackTab, KeyModifiers::NONE)),
                _ => {
                    let mut name = token;
                    let mut modifiers = KeyModifiers::NONE;
                    loop {
                        if let Some(rest) = name.strip_prefix("Ctrl+") {
                            modifiers |= KeyModifiers::CONTROL;
                            name = rest;
                        } else if let Some(rest) = name.strip_prefix("Alt+") {
                            modifiers |= KeyModifiers::ALT;
                            name = rest;
                        } else if let Some(rest) = name.strip_prefix("Shift+") {
                            modifiers |= KeyModifiers::SHIFT;
                            name = rest;
                        } else {
                            break;
                        }
                    }
                    let code = match name {
                        "Up" => KeyCode::Up,
                        "Down" => KeyCode::Down,
                        "Left" => KeyCode::Left,
                        "Right" => KeyCode::Right,
                        "Home" => KeyCode::Home,
                        "End" => KeyCode::End,
                        "PgUp" => KeyCode::PageUp,
                        "PgDn" => KeyCode::PageDown,
                        "Esc" => KeyCode::Esc,
                        "Enter" => KeyCode::Enter,
                        "Tab" => KeyCode::Tab,
                        "Space" => KeyCode::Char(' '),
                        "Backspace" => KeyCode::Backspace,
                        "Delete" => KeyCode::Delete,
                        _ => {
                            let mut chars = name.chars();
                            match (chars.next(), chars.next()) {
                                (Some(c), None) => KeyCode::Char(c),
                                _ => panic!("{label:?}: no key is called {token:?}"),
                            }
                        }
                    };
                    keys.push(normalise(press(code, modifiers)));
                }
            }
        }
        keys
    }

    /// `key` with each modifier the key map ignores for it in `ctx`
    /// taken off: Alt+Esc does what Esc does, so the help need not name
    /// it.
    fn without_ignored_modifiers(key: KeyEvent, ctx: &KeyContext) -> KeyEvent {
        let action = map_key(key, ctx);
        let mut key = key;
        for modifier in [
            KeyModifiers::SHIFT,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL,
        ] {
            if key.modifiers.contains(modifier) {
                let bare = press(key.code, key.modifiers - modifier);
                if map_key(bare, ctx) == action {
                    key = bare;
                }
            }
        }
        key
    }

    /// Each help row names a key that, in a context the row applies to,
    /// does what the row says, and no row documents a key that does
    /// nothing. A composer editing key must reach the text area as
    /// typed, or be one of the edits the app makes on it itself; any
    /// other row may also hand its key to the text area, as Ctrl+D does
    /// with a draft, so long as it binds the key somewhere. A runs screen
    /// row's key must reach the screen, whose own tests hold its bindings.
    #[test]
    fn every_help_row_replays_through_the_key_map() {
        let swept = swept_contexts();
        let examples = help_examples();
        assert_eq!(examples.len(), KEY_HELP.len(), "one replay per help row");
        for (row, (context, keys, replays)) in KEY_HELP.iter().zip(&examples) {
            assert_eq!((row.context, row.keys), (*context, *keys), "{row:?}");
            assert_eq!(
                replays.is_empty(),
                is_mouse_row(row.keys),
                "{row:?}: only a mouse row replays no key"
            );
            let handed_on = |key: KeyEvent| match row.context {
                HelpContext::RunsScreen => Action::RunsKey(key),
                _ => Action::ComposerInput(key),
            };
            if !matches!(
                row.context,
                HelpContext::ComposerEditing | HelpContext::RunsScreen
            ) && !replays.is_empty()
            {
                assert!(
                    replays.iter().any(|(_, _, action)| !passes_through(action)),
                    "{row:?} binds no key"
                );
            }
            for (key, ctx, expected) in replays {
                assert!(
                    swept
                        .iter()
                        .any(|(swept, applies)| swept == ctx && applies.contains(&row.context)),
                    "{row:?}: {ctx:?} is not a swept context the row applies to"
                );
                if passes_through(expected) {
                    assert_eq!(*expected, handed_on(*key), "{row:?}");
                } else if row.context == HelpContext::ComposerEditing {
                    assert!(
                        matches!(expected, Action::DeleteToLineHead | Action::Undo),
                        "{row:?}: {expected:?} is not a text edit"
                    );
                }
                assert_eq!(map_key(*key, ctx), *expected, "{row:?}: {key:?} in {ctx:?}");
            }
        }
    }

    /// Each row's label names exactly the keys its replays press: no
    /// label token goes unreplayed and no replayed key goes unnamed.
    #[test]
    fn every_help_label_names_the_keys_its_row_replays() {
        for (row, (_, _, replays)) in KEY_HELP.iter().zip(help_examples()) {
            if is_mouse_row(row.keys) {
                continue;
            }
            let named = label_keys(row.keys);
            let replayed: Vec<(KeyCode, KeyModifiers)> =
                replays.iter().map(|(key, _, _)| normalise(*key)).collect();
            for key in &named {
                assert!(
                    replayed.contains(key),
                    "{row:?} names {key:?}, never replayed"
                );
            }
            for key in &replayed {
                assert!(named.contains(key), "{row:?} replays {key:?}, not named");
            }
        }
    }

    /// A draft primed with something to undo and to paste, its cursor
    /// inside a word mid-way down.
    fn primed_composer() -> Composer {
        let mut composer = Composer::new(CommandPrefix::Dot);
        composer.set_text("one two three\n\nfour five six\nseven eight nine\n\nten eleven");
        composer.move_cursor(ViMotion::Up);
        composer.move_cursor(ViMotion::Up);
        composer.move_cursor(ViMotion::Head);
        composer.move_cursor(ViMotion::WordForward);
        composer.input(ctrl('k'));
        composer.move_cursor(ViMotion::Back);
        composer
    }

    /// Every key a help row hands to the text area edits the draft or
    /// moves its cursor there, so no row names a key the text area
    /// ignores; the edits the app makes itself are applied the same
    /// way. A marker typed after the key shows where the cursor went.
    #[test]
    fn every_key_the_help_hands_to_the_text_area_changes_the_draft() {
        let marker = plain(KeyCode::Char('|'));
        let mut unmoved = primed_composer();
        unmoved.input(marker);
        for (context, keys, replays) in help_examples() {
            for (key, _, action) in replays {
                let mut composer = primed_composer();
                match action {
                    Action::ComposerInput(typed) if typed == key => composer.input(key),
                    Action::DeleteToLineHead => composer.delete_line_by_head(),
                    Action::Undo => composer.undo(),
                    _ => continue,
                }
                composer.input(marker);
                assert_ne!(
                    composer.text(),
                    unmoved.text(),
                    "{context:?} {keys:?}: {key:?} left the draft and cursor alone"
                );
            }
        }
    }

    /// Alt+H reaches neither the composer's nor a question field's text
    /// area, which would cut the word before the cursor.
    #[test]
    fn alt_h_cuts_nothing() {
        let key = press(KeyCode::Char('h'), KeyModifiers::ALT);
        assert_eq!(map_key(key, &TYPING), Action::Nothing);
        for modal in [ModalKind::Input, ModalKind::Password] {
            let ctx = KeyContext {
                modal: Some(modal),
                ..IDLE
            };
            assert_eq!(map_key(key, &ctx), Action::Nothing, "{modal:?}");
        }
    }

    /// The toast's `+N more` line names the key the help lists for the
    /// notifications list, and that key opens it.
    #[test]
    fn the_toast_names_the_key_that_opens_the_notifications() {
        use crate::tui::notices::OPEN_KEY;
        let open = KEY_HELP
            .iter()
            .find(|row| row.does == "Open the notifications list")
            .expect("the help lists the notifications list");
        assert_eq!(open.keys, OPEN_KEY);
        let named = label_keys(OPEN_KEY);
        assert_eq!(named.len(), 1, "{named:?}");
        let (code, modifiers) = named[0];
        assert_eq!(map_key(press(code, modifiers), &IDLE), Action::OpenNotices);
    }

    #[test]
    fn every_bound_help_row_names_one_chord_that_fires_its_action() {
        let bound: Vec<_> = KEY_HELP.iter().filter(|row| row.action.is_some()).collect();
        assert!(!bound.is_empty());
        for row in bound {
            let action = row.action.clone().expect("filtered on a bound action");
            let named = label_keys(row.keys);
            assert_eq!(named.len(), 1, "{:?} names {named:?}", row.keys);
            let (code, modifiers) = named[0];
            for ctx in [IDLE, TYPING] {
                assert_eq!(
                    map_key(press(code, modifiers), &ctx),
                    action,
                    "{:?}",
                    row.keys
                );
            }
        }
    }

    /// Every binding the key map reaches, in every swept context, is
    /// that key with that action among the replays of a help row
    /// applying there; modifiers the key map ignores for the key do not
    /// count as a different key. A key the open pop-up decides on is left
    /// to its area's rows.
    #[test]
    fn every_binding_the_key_map_reaches_has_a_help_row() {
        let examples = help_examples();
        let mut missing = Vec::new();
        for (ctx, applies) in swept_contexts() {
            let documented: Vec<((KeyCode, KeyModifiers), &Action)> = examples
                .iter()
                .filter(|(context, _, _)| applies.contains(context))
                .flat_map(|(_, _, replays)| {
                    replays
                        .iter()
                        .map(|(key, _, action)| (normalise(*key), action))
                })
                .collect();
            for key in key_universe() {
                let action = map_key(key, &ctx);
                if passes_through(&action) || popup_decides(&action) {
                    continue;
                }
                let named = normalise(without_ignored_modifiers(key, &ctx));
                if !documented.contains(&(named, &action)) {
                    missing.push(format!("{key:?} in {ctx:?} -> {action:?}"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "bindings no help row names:\n{}",
            missing.join("\n")
        );
    }

    /// The help shows one heading per context, so each context's rows
    /// sit together.
    #[test]
    fn help_rows_are_grouped_by_context() {
        let mut seen: Vec<HelpContext> = Vec::new();
        for row in KEY_HELP {
            if seen.last() != Some(&row.context) {
                assert!(!seen.contains(&row.context), "{row:?} is out of its group");
                seen.push(row.context);
            }
        }
    }

    /// Terminal multiplexers own the function keys, so none is bound:
    /// each produces what any unbound key does.
    #[test]
    fn function_keys_are_unbound_everywhere() {
        for (ctx, _) in swept_contexts() {
            for n in 1..=12 {
                for modifiers in [
                    KeyModifiers::NONE,
                    KeyModifiers::SHIFT,
                    KeyModifiers::CONTROL,
                    KeyModifiers::ALT,
                ] {
                    let key = press(KeyCode::F(n), modifiers);
                    let action = map_key(key, &ctx);
                    assert!(passes_through(&action), "{key:?} in {ctx:?} -> {action:?}");
                }
            }
        }
    }

    /// The runs screen decides what its keys do, filter typing included,
    /// so the key map hands it every key but suspend and redraw: `?`,
    /// `q`, Alt+Q and Esc reach it rather than toggling the help or
    /// closing an overlay.
    #[test]
    fn the_runs_screen_gets_every_key_but_suspend_and_redraw() {
        for key in [
            plain(KeyCode::Char('?')),
            plain(KeyCode::Char('q')),
            press(KeyCode::Char('q'), KeyModifiers::ALT),
            press(KeyCode::Char('r'), KeyModifiers::ALT),
            plain(KeyCode::Esc),
            plain(KeyCode::Char(' ')),
            plain(KeyCode::Enter),
            plain(KeyCode::Char('x')),
            plain(KeyCode::Char('/')),
            ctrl('c'),
            ctrl('t'),
            plain(KeyCode::PageUp),
        ] {
            assert_eq!(map_key(key, &RUNS), Action::RunsKey(key), "{key:?}");
        }
        assert_eq!(map_key(ctrl('z'), &RUNS), Action::Suspend);
        assert_eq!(map_key(ctrl('l'), &RUNS), Action::ScheduleFrame);
    }

    /// `?` opens the help only on an empty composer with nothing over
    /// it; elsewhere it stays typing, or whatever the context makes of
    /// an unbound letter.
    #[test]
    fn question_mark_opens_the_help_only_on_a_bare_empty_composer() {
        let mark = plain(KeyCode::Char('?'));
        let shifted = press(KeyCode::Char('?'), KeyModifiers::SHIFT);
        let alt_mark = press(KeyCode::Char('?'), KeyModifiers::ALT);
        let cases = [
            (mark, IDLE, Action::ToggleHelp),
            (shifted, IDLE, Action::ToggleHelp),
            (mark, RUNNING, Action::ToggleHelp),
            (mark, FOCUSED, Action::ToggleHelp),
            (mark, VI_INSERT, Action::ToggleHelp),
            (mark, VI_NORMAL_EMPTY, Action::ToggleHelp),
            (mark, TYPING, Action::ComposerInput(mark)),
            (mark, RUNNING_TYPING, Action::ComposerInput(mark)),
            (alt_mark, IDLE, Action::ComposerInput(alt_mark)),
            (mark, VI_NORMAL, Action::Nothing),
            (mark, PALETTE, Action::ComposerInput(mark)),
            (mark, REWIND, Action::ComposerInput(mark)),
            (mark, SEARCH, Action::PopupChar('?')),
            (mark, ROSTER, Action::Nothing),
            (mark, CONFIRM, Action::Nothing),
            (mark, INPUT, Action::ModalInput(mark)),
            (mark, BROWSE, Action::Nothing),
            (mark, FIND, Action::PagerFindChar('?')),
            (mark, HELP, Action::ToggleHelp),
        ];
        for (key, ctx, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?} in {ctx:?}");
        }
    }

    /// The status strip shows `? = keys` by `question_mark_opens_help`,
    /// so on the composer that test and the key map must agree.
    #[test]
    fn the_question_mark_guard_matches_the_key_map() {
        let mark = plain(KeyCode::Char('?'));
        let cases = [
            (IDLE, true),
            (TYPING, false),
            (SEARCH, false),
            (PALETTE, false),
            (CONFIRM, false),
            (INPUT, false),
            (BROWSE, false),
        ];
        for (ctx, opens) in cases {
            assert_eq!(ctx.question_mark_opens_help(), opens, "{ctx:?}");
            let toggles = map_key(mark, &ctx) == Action::ToggleHelp;
            assert_eq!(toggles, opens, "{ctx:?}");
        }
        assert!(!HELP.question_mark_opens_help());
    }

    /// Every chord ratatui-textarea 0.9.4 binds in `TextArea::input`, by
    /// name: typed characters, the mouse and the clipboard keys aside.
    /// Shift extends a selection with the named keys that move.
    fn text_area_chords() -> Vec<(String, KeyEvent)> {
        let alt = |code: KeyCode| press(code, KeyModifiers::ALT);
        let control = |code: KeyCode| press(code, KeyModifiers::CONTROL);
        let ctrl_alt = |code: KeyCode| press(code, KeyModifiers::CONTROL | KeyModifiers::ALT);
        let mut chords: Vec<KeyEvent> = "mhdkjwnpfbaeuryxcv".chars().map(ctrl).collect();
        chords.extend("hdnpfb<>][v".chars().map(|c| alt(KeyCode::Char(c))));
        chords.extend([
            plain(KeyCode::Enter),
            plain(KeyCode::Tab),
            alt(KeyCode::Backspace),
            alt(KeyCode::Delete),
            plain(KeyCode::Backspace),
            plain(KeyCode::Delete),
        ]);
        for code in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::PageUp,
            KeyCode::PageDown,
        ] {
            chords.push(plain(code));
            chords.push(press(code, KeyModifiers::SHIFT));
        }
        for code in [KeyCode::Up, KeyCode::Down, KeyCode::Left, KeyCode::Right] {
            chords.push(control(code));
            chords.push(ctrl_alt(code));
        }
        chords.extend("bfpn".chars().map(|c| ctrl_alt(KeyCode::Char(c))));
        chords
            .into_iter()
            .map(|key| (chord_name(key), key))
            .collect()
    }

    fn chord_name(key: KeyEvent) -> String {
        let mut name = String::new();
        for (modifier, prefix) in [
            (KeyModifiers::CONTROL, "Ctrl+"),
            (KeyModifiers::ALT, "Alt+"),
            (KeyModifiers::SHIFT, "Shift+"),
        ] {
            if key.modifiers.contains(modifier) {
                name.push_str(prefix);
            }
        }
        match key.code {
            KeyCode::Char(c) if c.is_ascii_alphabetic() => name.push(c.to_ascii_uppercase()),
            KeyCode::Char(c) => name.push(c),
            KeyCode::PageUp => name.push_str("PgUp"),
            KeyCode::PageDown => name.push_str("PgDn"),
            code => name.push_str(&format!("{code:?}")),
        }
        name
    }

    /// The text area chords the key map keeps for itself in `ctx`, by name.
    fn shadowed(ctx: &KeyContext) -> Vec<String> {
        let mut names: Vec<String> = text_area_chords()
            .into_iter()
            .filter(|(_, key)| {
                !matches!(
                    map_key(*key, ctx),
                    Action::ComposerInput(_) | Action::ModalInput(_)
                )
            })
            .map(|(name, _)| name)
            .collect();
        names.sort();
        names
    }

    fn sorted(names: &[&str]) -> Vec<String> {
        let mut names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        names.sort();
        names
    }

    /// Each text area chord the key map takes before the text area sees
    /// it is listed here, so every shadowing is a choice: everything else
    /// the text area binds reaches it, in the composer and in a question's
    /// text field.
    #[test]
    fn the_key_map_shadows_only_the_listed_text_area_chords() {
        let always = [
            "Enter",
            "Ctrl+J",
            "Ctrl+C",
            "Ctrl+U",
            "Ctrl+X",
            "Alt+H",
            "Shift+Up",
            "Shift+Down",
            "PgUp",
            "PgDn",
            "Shift+PgUp",
            "Shift+PgDn",
        ];
        let composer = [
            &always[..],
            &[
                "Ctrl+R",
                "Ctrl+V",
                "Alt+V",
                "Ctrl+Up",
                "Ctrl+Down",
                "Ctrl+Alt+Up",
                "Ctrl+Alt+Down",
            ],
        ]
        .concat();
        let history = ["Up", "Down", "Ctrl+P", "Ctrl+N"];
        let empty_composer = [&composer[..], &["Ctrl+D"], &history[..]].concat();
        let one_line_draft = [&composer[..], &history[..]].concat();
        let cases = [
            (IDLE, sorted(&empty_composer)),
            (TYPING, sorted(&one_line_draft)),
            (MULTI_LINE, sorted(&composer)),
            (INPUT, sorted(&always)),
            (OVERFLOW_INPUT, sorted(&always)),
            (CUSTOM_FIELD, sorted(&always)),
        ];
        for (ctx, expected) in cases {
            assert_eq!(shadowed(&ctx), expected, "{ctx:?}");
        }
    }

    /// The readline chords users reach for first are handed on whole, so
    /// they edit the composer and a question's text field; Ctrl+U is cut
    /// to the line start, which the text area alone would take as undo.
    #[test]
    fn readline_chords_reach_the_composer_and_the_text_field() {
        let alt = |c: char| press(KeyCode::Char(c), KeyModifiers::ALT);
        let chords = [
            alt('f'),
            alt('b'),
            alt('d'),
            ctrl('w'),
            ctrl('k'),
            ctrl('y'),
            ctrl('e'),
        ];
        let composers = [IDLE, TYPING, MULTI_LINE, VI_INSERT_TYPING, RUNNING_TYPING];
        let fields = [INPUT, PASSWORD, CUSTOM_FIELD];
        for key in chords {
            for ctx in composers {
                assert_eq!(map_key(key, &ctx), Action::ComposerInput(key), "{ctx:?}");
            }
            for ctx in fields {
                assert_eq!(map_key(key, &ctx), Action::ModalInput(key), "{ctx:?}");
            }
        }
        for ctx in composers.iter().chain(&fields) {
            assert_eq!(map_key(ctrl('u'), ctx), Action::DeleteToLineHead, "{ctx:?}");
        }
    }

    /// The help covers everything: past suspend and repaint, no key
    /// reaches the composer, the transcript or a panel under it.
    #[test]
    fn the_help_takes_every_key_but_the_terminals() {
        let cases = [
            (plain(KeyCode::Char('x')), HELP),
            (plain(KeyCode::Enter), RUNNING_HELP),
            (plain(KeyCode::Home), HELP),
            (ctrl('x'), HELP),
            (ctrl('g'), HELP),
            (press(KeyCode::Char('t'), KeyModifiers::ALT), HELP),
            (ctrl('t'), HELP),
            (ctrl('j'), HELP),
        ];
        for (key, ctx) in cases {
            assert_eq!(map_key(key, &ctx), Action::Nothing, "{key:?} in {ctx:?}");
        }
    }

    /// Ctrl+D and Ctrl+U move half a page in the views that scroll or
    /// hold a list, where Ctrl+D scrolls rather than closes; the composer
    /// and a text field keep their readline meanings.
    #[test]
    fn ctrl_d_and_ctrl_u_move_half_a_page_outside_a_text_field() {
        let cases = [
            (HELP, Action::HelpHalfPage(1), Action::HelpHalfPage(-1)),
            (
                TODO,
                Action::TodoPopupHalfPage(1),
                Action::TodoPopupHalfPage(-1),
            ),
            (
                ROSTER,
                Action::RosterHalfPage(1),
                Action::RosterHalfPage(-1),
            ),
            (BROWSE, Action::PagerHalfPage(1), Action::PagerHalfPage(-1)),
            (
                PICKER,
                Action::ThreadPickerHalfPage(1),
                Action::ThreadPickerHalfPage(-1),
            ),
            (
                OVERFLOW_CONFIRM,
                Action::QuestionHalfPage(1),
                Action::QuestionHalfPage(-1),
            ),
        ];
        for (ctx, down, up) in cases {
            assert_eq!(map_key(ctrl('d'), &ctx), down, "{ctx:?}");
            assert_eq!(map_key(ctrl('u'), &ctx), up, "{ctx:?}");
        }
        assert_eq!(map_key(ctrl('d'), &IDLE), Action::Quit);
        assert_eq!(
            map_key(ctrl('d'), &TYPING),
            Action::ComposerInput(ctrl('d'))
        );
        for ctx in [IDLE, TYPING, INPUT, OVERFLOW_INPUT] {
            assert_eq!(
                map_key(ctrl('u'), &ctx),
                Action::DeleteToLineHead,
                "{ctx:?}"
            );
        }
        assert_eq!(map_key(ctrl('d'), &INPUT), Action::ModalInput(ctrl('d')));
        assert_eq!(
            map_key(ctrl('d'), &OVERFLOW_INPUT),
            Action::ModalInput(ctrl('d'))
        );
    }

    /// Alt+C copies wherever the transcript keys reach and over a child's
    /// thread, and the other overlays that cover the transcript keep it.
    #[test]
    fn alt_c_copies_from_the_transcript() {
        let alt_c = press(KeyCode::Char('c'), KeyModifiers::ALT);
        for ctx in [
            IDLE, TYPING, FOCUSED, RUNNING, VI_NORMAL, CONFIRM, INPUT, PASSWORD, SELECT, SEARCH,
        ] {
            assert_eq!(map_key(alt_c, &ctx), Action::CopyToolOutput, "{ctx:?}");
        }
        for ctx in [BROWSE, PICKER, HELP, ROSTER] {
            assert_eq!(map_key(alt_c, &ctx), Action::Nothing, "{ctx:?}");
        }
        assert_eq!(map_key(alt_c, &CHILD_BROWSE), Action::CopyToolOutput);
        assert_eq!(map_key(alt_c, &FIND), Action::PagerFindChar('c'));
    }

    /// Alt+C copies a selection in the composer ahead of any tool call,
    /// mid-turn too, but not from under a question, which has the keys.
    #[test]
    fn alt_c_copies_the_composers_selection_first() {
        let alt_c = press(KeyCode::Char('c'), KeyModifiers::ALT);
        for ctx in [
            SELECTED,
            KeyContext {
                focused: true,
                ..SELECTED
            },
            KeyContext {
                turn_running: true,
                ..SELECTED
            },
        ] {
            assert_eq!(
                map_key(alt_c, &ctx),
                Action::CopyComposerSelection,
                "{ctx:?}"
            );
        }
        let under_question = KeyContext {
            composer_selection: true,
            ..CONFIRM
        };
        assert_eq!(map_key(alt_c, &under_question), Action::CopyToolOutput);
    }

    /// Alt+X opens the todo pop-up from the composer and its bands, as
    /// Alt+T opens the tasks; a text field types it, and a question or
    /// another overlay keeps it.
    #[test]
    fn alt_x_opens_the_todo_popup_from_the_composer() {
        let alt_x = press(KeyCode::Char('x'), KeyModifiers::ALT);
        for ctx in [IDLE, TYPING, RUNNING, VI_NORMAL, PALETTE, SEARCH, REWIND] {
            assert_eq!(map_key(alt_x, &ctx), Action::ToggleTodoPopup, "{ctx:?}");
        }
        for ctx in [CONFIRM, SELECT, CHECKBOX, ROSTER, PICKER, HELP, BROWSE] {
            assert_eq!(map_key(alt_x, &ctx), Action::Nothing, "{ctx:?}");
        }
        assert_eq!(map_key(alt_x, &INPUT), Action::ModalInput(alt_x));
    }

    /// Alt+Q closes every layer a bare q closes, Ctrl+Q and Ctrl+Alt+Q
    /// close none of them, and the find field types the q.
    #[test]
    fn alt_q_closes_wherever_q_does() {
        let alt_q = press(KeyCode::Char('q'), KeyModifiers::ALT);
        let ctrl_alt_q = press(
            KeyCode::Char('q'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        let cases = [
            (HELP, Action::ToggleHelp),
            (BROWSE, Action::ClosePager),
            (ROSTER, Action::ToggleRoster),
            (TODO, Action::ToggleTodoPopup),
            (PICKER, Action::CloseThreadPicker),
            (NOTICES, Action::CloseNotices),
            (NOTICE_BODY, Action::CloseNotice),
            (NOTICE_LIST, Action::CloseNotice),
        ];
        for (ctx, closes) in cases {
            assert_eq!(map_key(plain(KeyCode::Char('q')), &ctx), closes, "{ctx:?}");
            assert_eq!(map_key(alt_q, &ctx), closes, "{ctx:?}");
            assert_eq!(map_key(ctrl('q'), &ctx), Action::Nothing, "{ctx:?}");
            assert_eq!(map_key(ctrl_alt_q, &ctx), Action::Nothing, "{ctx:?}");
        }
        assert_eq!(map_key(alt_q, &FIND), Action::PagerFindChar('q'));
    }

    /// Ctrl+C and Alt+Q close a pop-up from any pane and `q` from the
    /// panes that do not type, where a capital `Q` is an action; Esc goes
    /// to the pop-up from any pane. The Sign in pop-up takes them the same.
    #[test]
    fn popup_close_keys_close_it_and_a_field_types_q() {
        let alt_q = press(KeyCode::Char('q'), KeyModifiers::ALT);
        let q = plain(KeyCode::Char('q'));
        for pane in [
            PopupPane::List,
            PopupPane::Detail,
            PopupPane::Form,
            PopupPane::Dialog,
            PopupPane::Filter,
        ] {
            for overlay in [OverlayKind::Popup(pane), OverlayKind::SignIn(pane)] {
                let ctx = KeyContext {
                    overlay: Some(overlay),
                    ..IDLE
                };
                assert_eq!(
                    map_key(plain(KeyCode::Esc), &ctx),
                    Action::PopupInput(PopupKey::Esc),
                    "{ctx:?}"
                );
                for close in [ctrl('c'), alt_q] {
                    assert_eq!(
                        map_key(close, &ctx),
                        Action::PopupClose,
                        "{close:?} {ctx:?}"
                    );
                }
                let typed = if matches!(pane, PopupPane::Form | PopupPane::Filter) {
                    Action::PopupInput(PopupKey::Text(q))
                } else {
                    Action::PopupClose
                };
                assert_eq!(map_key(q, &ctx), typed, "{ctx:?}");
                for upper_q in [
                    plain(KeyCode::Char('Q')),
                    press(KeyCode::Char('q'), KeyModifiers::SHIFT),
                    press(KeyCode::Char('Q'), KeyModifiers::SHIFT),
                ] {
                    let typed = if matches!(pane, PopupPane::Form | PopupPane::Filter) {
                        Action::PopupInput(PopupKey::Text(upper_q))
                    } else {
                        Action::PopupInput(PopupKey::Act('Q'))
                    };
                    assert_eq!(map_key(upper_q, &ctx), typed, "{upper_q:?} {ctx:?}");
                }
            }
        }
    }

    /// A list pane takes letters as actions in the case typed, and the
    /// chords of the panels under it reach nothing.
    #[test]
    fn a_popup_list_takes_letters_as_actions() {
        let ctx = KeyContext {
            overlay: Some(OverlayKind::Popup(PopupPane::List)),
            ..IDLE
        };
        let cases = [
            (
                plain(KeyCode::Char('d')),
                Action::PopupInput(PopupKey::Act('d')),
            ),
            (
                plain(KeyCode::Char('D')),
                Action::PopupInput(PopupKey::Act('D')),
            ),
            (
                press(KeyCode::Char('d'), KeyModifiers::SHIFT),
                Action::PopupInput(PopupKey::Act('D')),
            ),
            (
                plain(KeyCode::Char('Q')),
                Action::PopupInput(PopupKey::Act('Q')),
            ),
            (
                plain(KeyCode::Char('/')),
                Action::PopupInput(PopupKey::Filter),
            ),
            (
                plain(KeyCode::Char(' ')),
                Action::PopupInput(PopupKey::Space),
            ),
            (plain(KeyCode::Up), Action::PopupInput(PopupKey::Up)),
            (
                plain(KeyCode::BackTab),
                Action::PopupInput(PopupKey::BackTab),
            ),
            (plain(KeyCode::Enter), Action::PopupInput(PopupKey::Enter)),
            (plain(KeyCode::Backspace), Action::Nothing),
            (
                press(KeyCode::Char('t'), KeyModifiers::ALT),
                Action::Nothing,
            ),
            (ctrl('t'), Action::Nothing),
        ];
        for (key, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?}");
        }
    }

    /// A page has no list, so bare `j` and `k` reach the pop-up as
    /// actions while the arrows still move and the shared keys still work.
    #[test]
    fn a_popup_page_takes_j_and_k_as_actions() {
        let ctx = KeyContext {
            overlay: Some(OverlayKind::Popup(PopupPane::Page)),
            ..IDLE
        };
        let cases = [
            (
                plain(KeyCode::Char('j')),
                Action::PopupInput(PopupKey::Act('j')),
            ),
            (
                plain(KeyCode::Char('k')),
                Action::PopupInput(PopupKey::Act('k')),
            ),
            (
                plain(KeyCode::Char('J')),
                Action::PopupInput(PopupKey::Act('J')),
            ),
            (plain(KeyCode::Down), Action::PopupInput(PopupKey::Down)),
            (plain(KeyCode::Up), Action::PopupInput(PopupKey::Up)),
            (plain(KeyCode::Char('q')), Action::PopupClose),
            (ctrl('c'), Action::PopupClose),
            (plain(KeyCode::Char('?')), Action::ToggleHelp),
            (plain(KeyCode::Esc), Action::PopupInput(PopupKey::Esc)),
        ];
        for (key, expected) in cases {
            assert_eq!(map_key(key, &ctx), expected, "{key:?}");
        }
    }

    /// Every pane but a page and the typing fields moves on `j` and `k`.
    #[test]
    fn j_and_k_move_on_every_pane_with_a_list() {
        for pane in [PopupPane::List, PopupPane::Detail, PopupPane::Dialog] {
            let ctx = KeyContext {
                overlay: Some(OverlayKind::Popup(pane)),
                ..IDLE
            };
            assert_eq!(
                map_key(plain(KeyCode::Char('j')), &ctx),
                Action::PopupInput(PopupKey::Down),
                "{pane:?}"
            );
            assert_eq!(
                map_key(plain(KeyCode::Char('k')), &ctx),
                Action::PopupInput(PopupKey::Up),
                "{pane:?}"
            );
        }
    }

    /// A form or filter field gets the Ctrl chords, so a form can save on
    /// Ctrl+S, and `?`; a list ignores the chords and opens the help on
    /// `?`. Ctrl+C closes from both.
    #[test]
    fn a_popup_field_takes_the_ctrl_chords_and_the_question_mark() {
        let mark = plain(KeyCode::Char('?'));
        for ctx in [POPUP_FORM, POPUP_FILTER] {
            for key in [ctrl('s'), ctrl('u'), ctrl('w'), mark] {
                assert_eq!(
                    map_key(key, &ctx),
                    Action::PopupInput(PopupKey::Text(key)),
                    "{key:?} in {ctx:?}"
                );
            }
            assert_eq!(map_key(ctrl('c'), &ctx), Action::PopupClose, "{ctx:?}");
            assert_eq!(map_key(plain(KeyCode::F(2)), &ctx), Action::Nothing);
        }
        for ctx in [POPUP_LIST, POPUP_DETAIL, POPUP_DIALOG] {
            assert_eq!(map_key(ctrl('s'), &ctx), Action::Nothing, "{ctx:?}");
            assert_eq!(map_key(mark, &ctx), Action::ToggleHelp, "{ctx:?}");
        }
    }

    /// `j` and `k` move down and up outside a field, a field types them,
    /// and Shift+J and Shift+K stay the pop-up's actions.
    #[test]
    fn j_and_k_move_in_a_popup_and_a_field_types_them() {
        let j = plain(KeyCode::Char('j'));
        let k = plain(KeyCode::Char('k'));
        for ctx in [POPUP_LIST, POPUP_DETAIL, POPUP_DIALOG, SIGN_IN] {
            assert_eq!(
                map_key(j, &ctx),
                Action::PopupInput(PopupKey::Down),
                "{ctx:?}"
            );
            assert_eq!(
                map_key(k, &ctx),
                Action::PopupInput(PopupKey::Up),
                "{ctx:?}"
            );
            for (key, upper) in [
                (press(KeyCode::Char('j'), KeyModifiers::SHIFT), 'J'),
                (press(KeyCode::Char('K'), KeyModifiers::SHIFT), 'K'),
                (plain(KeyCode::Char('J')), 'J'),
            ] {
                assert_eq!(
                    map_key(key, &ctx),
                    Action::PopupInput(PopupKey::Act(upper)),
                    "{key:?} in {ctx:?}"
                );
            }
        }
        for ctx in [POPUP_FILTER, POPUP_FORM] {
            for key in [j, k] {
                assert_eq!(
                    map_key(key, &ctx),
                    Action::PopupInput(PopupKey::Text(key)),
                    "{key:?} in {ctx:?}"
                );
            }
        }
    }

    /// Alt+O waits for a pop-up's letter on the composer and under a band.
    /// Every pane of a pop-up swallows it, so it types nothing into a
    /// field; a question or another overlay keeps it.
    #[test]
    fn alt_o_arms_the_leader_from_the_composer_and_does_nothing_in_a_popup() {
        let alt_o = press(KeyCode::Char('o'), KeyModifiers::ALT);
        for ctx in [IDLE, TYPING, RUNNING, PALETTE, SEARCH, VI_NORMAL] {
            assert_eq!(map_key(alt_o, &ctx), Action::ArmLeader, "{ctx:?}");
        }
        for ctx in [
            POPUP_LIST,
            POPUP_DETAIL,
            POPUP_FILTER,
            POPUP_FORM,
            POPUP_DIALOG,
            SIGN_IN,
        ] {
            assert_eq!(map_key(alt_o, &ctx), Action::Nothing, "{ctx:?}");
        }
        for ctx in [CONFIRM, INPUT, SELECT, HELP, ROSTER, BROWSE, TODO, NOTICES] {
            assert_ne!(map_key(alt_o, &ctx), Action::ArmLeader, "{ctx:?}");
        }
    }

    /// Once armed, an area's letter opens its pop-up whatever its case,
    /// Alt+O the last one and Esc backs out; any other key does nothing
    /// but back out, and the terminal's own keys still work.
    #[test]
    fn the_leader_takes_one_key_and_reaches_nothing_else() {
        let letter = |c: char| plain(KeyCode::Char(c));
        let cases = [
            (letter('m'), Action::OpenPopup(PopupId::Mcp)),
            (letter('M'), Action::OpenPopup(PopupId::Mcp)),
            (
                press(KeyCode::Char('m'), KeyModifiers::SHIFT),
                Action::OpenPopup(PopupId::Mcp),
            ),
            (letter('g'), Action::OpenPopup(PopupId::Rags)),
            (
                press(KeyCode::Char('o'), KeyModifiers::ALT),
                Action::OpenLastPopup,
            ),
            (plain(KeyCode::Esc), Action::DisarmLeader),
            (letter('x'), Action::Nothing),
            (letter('q'), Action::Nothing),
            (letter('?'), Action::Nothing),
            (plain(KeyCode::Enter), Action::Nothing),
            (ctrl('c'), Action::Nothing),
            (ctrl('m'), Action::Nothing),
            (
                press(KeyCode::Char('t'), KeyModifiers::ALT),
                Action::Nothing,
            ),
            (ctrl('z'), Action::Suspend),
            (ctrl('l'), Action::ScheduleFrame),
        ];
        for (key, expected) in &cases {
            assert_eq!(map_key(*key, &LEADER), *expected, "{key:?}");
        }
    }

    /// Alt+M toggles the mesh screen from the composer, under a band and
    /// from every pane of a pop-up, the mesh screen's own included; the
    /// leader's `e` opens it.
    #[test]
    fn alt_m_and_the_leader_e_reach_the_mesh_screen() {
        let alt_m = press(KeyCode::Char('m'), KeyModifiers::ALT);
        let toggle = Action::TogglePopup(PopupId::Mesh);
        for ctx in [
            IDLE,
            TYPING,
            RUNNING,
            PALETTE,
            POPUP_LIST,
            POPUP_DETAIL,
            POPUP_FILTER,
            POPUP_FORM,
            POPUP_DIALOG,
            SIGN_IN,
        ] {
            assert_eq!(map_key(alt_m, &ctx), toggle, "{ctx:?}");
        }
        assert_eq!(
            map_key(plain(KeyCode::Char('e')), &LEADER),
            Action::OpenPopup(PopupId::Mesh)
        );
    }

    /// Alt+U flips the rich view on the composer and under a question; Alt+M does not.
    #[test]
    fn alt_u_toggles_the_rich_view_and_alt_m_does_not() {
        let alt_u = press(KeyCode::Char('u'), KeyModifiers::ALT);
        let alt_m = press(KeyCode::Char('m'), KeyModifiers::ALT);
        for ctx in [IDLE, TYPING, CONFIRM, INPUT] {
            assert_eq!(map_key(alt_u, &ctx), Action::ToggleRichView, "{ctx:?}");
            assert_ne!(map_key(alt_m, &ctx), Action::ToggleRichView, "{ctx:?}");
        }
    }

    #[test]
    fn alt_m_opens_the_mesh_screen_and_alt_m_again_closes_it() {
        let mut harness = crate::tui::tests::Harness::with_control(120, 36);
        let alt_m = press(KeyCode::Char('m'), KeyModifiers::ALT);
        harness.app.handle_key(alt_m);
        assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
        harness.app.handle_key(alt_m);
        assert_eq!(harness.app.top_popup(), None);
    }

    /// The todo pop-up moves its highlight, folds, scrolls and closes; no
    /// other key reaches the composer, the transcript or a panel under it.
    #[test]
    fn the_todo_popup_moves_closes_and_takes_every_other_key() {
        let cases = [
            (plain(KeyCode::Char('j')), Action::TodoPopupMove(1)),
            (plain(KeyCode::Char('k')), Action::TodoPopupMove(-1)),
            (plain(KeyCode::Down), Action::TodoPopupMove(1)),
            (plain(KeyCode::Up), Action::TodoPopupMove(-1)),
            (plain(KeyCode::Char('h')), Action::TodoPopupFold),
            (plain(KeyCode::Char('l')), Action::TodoPopupUnfold),
            (plain(KeyCode::Char(' ')), Action::TodoPopupToggleFold),
            (plain(KeyCode::Enter), Action::TodoPopupShowReason),
            (plain(KeyCode::PageDown), Action::TodoPopupPage(1)),
            (plain(KeyCode::PageUp), Action::TodoPopupPage(-1)),
            (ctrl('d'), Action::TodoPopupHalfPage(1)),
            (ctrl('u'), Action::TodoPopupHalfPage(-1)),
            (plain(KeyCode::Home), Action::TodoPopupTop),
            (plain(KeyCode::End), Action::TodoPopupBottom),
            (plain(KeyCode::Esc), Action::ToggleTodoPopup),
            (plain(KeyCode::Char('q')), Action::ToggleTodoPopup),
            (ctrl('c'), Action::ToggleTodoPopup),
            (
                press(KeyCode::Char('x'), KeyModifiers::ALT),
                Action::ToggleTodoPopup,
            ),
            (ctrl('z'), Action::Suspend),
            (plain(KeyCode::Char('x')), Action::Nothing),
            (plain(KeyCode::Tab), Action::Nothing),
            (plain(KeyCode::Char('?')), Action::Nothing),
            (ctrl('x'), Action::Nothing),
            (ctrl('t'), Action::Nothing),
            (ctrl('j'), Action::Nothing),
            (
                press(KeyCode::Char('t'), KeyModifiers::ALT),
                Action::Nothing,
            ),
            (press(KeyCode::PageDown, KeyModifiers::ALT), Action::Nothing),
        ];
        for (key, expected) in cases {
            assert_eq!(map_key(key, &TODO), expected, "{key:?}");
        }
    }

    /// With the reason box open its close keys close only the box, and
    /// every other key, j included, does nothing.
    #[test]
    fn the_reason_box_takes_its_close_keys_and_nothing_else() {
        let reason = KeyContext {
            overlay: Some(OverlayKind::Todo { reason_open: true }),
            ..IDLE
        };
        let cases = [
            (plain(KeyCode::Enter), Action::TodoReasonClose),
            (plain(KeyCode::Esc), Action::TodoReasonClose),
            (plain(KeyCode::Char('q')), Action::TodoReasonClose),
            (ctrl('c'), Action::TodoReasonClose),
            (
                press(KeyCode::Char('q'), KeyModifiers::ALT),
                Action::TodoReasonClose,
            ),
            (
                press(KeyCode::Char('x'), KeyModifiers::ALT),
                Action::TodoReasonClose,
            ),
            (plain(KeyCode::Char('j')), Action::Nothing),
            (plain(KeyCode::Char('h')), Action::Nothing),
            (plain(KeyCode::PageDown), Action::Nothing),
        ];
        for (key, expected) in cases {
            assert_eq!(map_key(key, &reason), expected, "{key:?}");
        }
    }

    const WIKI_DIR: &str = "COYOTE_WIKI_DIR";
    const WIKI_PAGE: &str = "TUI.md";

    /// The wiki checkout `COYOTE_WIKI_DIR` names, a relative value taken
    /// from the crate root, or `None` after printing `skipping:` when the
    /// variable is unset. A set value with no `TUI.md` fails rather than
    /// passing against nothing.
    fn wiki_dir() -> Option<std::path::PathBuf> {
        let Some(value) = std::env::var_os(WIKI_DIR).filter(|value| !value.is_empty()) else {
            eprintln!(
                "skipping: {WIKI_DIR} unset; point it at a coyote.wiki checkout and run \
                 `COYOTE_WIKI_DIR=../coyote.wiki cargo test --bin coyote keys::`"
            );
            return None;
        };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(value);
        assert!(
            dir.join(WIKI_PAGE).is_file(),
            "{WIKI_DIR}={} has no {WIKI_PAGE}; point it at a coyote.wiki checkout",
            dir.display()
        );
        Some(dir)
    }

    /// The lines of `page` under the heading line `heading`, up to the
    /// next heading of the same or a higher level outside a code fence.
    fn section<'a>(page: &'a str, heading: &str) -> Vec<&'a str> {
        let level = heading.bytes().take_while(|b| *b == b'#').count();
        let mut lines = page.lines().skip_while(|line| *line != heading);
        assert!(
            lines.next().is_some(),
            "{WIKI_PAGE} has no {heading:?} heading"
        );
        let mut fenced = false;
        lines
            .take_while(|line| {
                if line.trim_start().starts_with("```") {
                    fenced = !fenced;
                }
                let depth = line.bytes().take_while(|b| *b == b'#').count();
                fenced || !((1..=level).contains(&depth) && line[depth..].starts_with(' '))
            })
            .collect()
    }

    /// The cells of a markdown table row, split on unescaped pipes and
    /// trimmed, with `\|` read as a literal pipe.
    fn table_cells(row: &str) -> Vec<String> {
        let mut cells = vec![String::new()];
        let mut chars = row.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\\' if chars.peek() == Some(&'|') => {
                    chars.next();
                    cells.last_mut().unwrap().push('|');
                }
                '|' => cells.push(String::new()),
                c => cells.last_mut().unwrap().push(c),
            }
        }
        let outer = cells.len() - 1;
        cells
            .drain(1..outer)
            .map(|cell| cell.trim().to_string())
            .collect()
    }

    /// The cells of every body row of every table in `lines`: header and
    /// separator rows left out.
    fn table_rows(lines: &[&str]) -> Vec<Vec<String>> {
        let mut rows = Vec::new();
        let mut header_seen = false;
        for line in lines {
            if !line.starts_with('|') {
                header_seen = false;
            } else if !header_seen {
                header_seen = true;
            } else if !line.starts_with("|-") && !line.starts_with("| -") {
                rows.push(table_cells(line));
            }
        }
        rows
    }

    /// Every `` `...` `` span of `text`, in order.
    fn code_spans(text: &str) -> Vec<&str> {
        text.split('`').skip(1).step_by(2).collect()
    }

    type AppliesIn = fn(&KeyContext) -> bool;

    /// The contexts of the wiki's keys table, each with the test of
    /// whether a swept context is one its keys apply in.
    const WIKI_CONTEXTS: [(&str, AppliesIn); 20] = [
        ("Anywhere", |_| true),
        ("Transcript", |ctx| {
            ctx.overlay.is_none() && !ctx.leader_armed
        }),
        ("Confirm", |ctx| {
            matches!(ctx.modal, Some(ModalKind::Confirm { .. }))
        }),
        ("Text field", |ctx| {
            matches!(
                ctx.modal,
                Some(
                    ModalKind::Input
                        | ModalKind::Password
                        | ModalKind::Select {
                            custom_field_open: true
                        }
                )
            )
        }),
        ("List", |ctx| {
            matches!(
                ctx.modal,
                Some(
                    ModalKind::Select {
                        custom_field_open: false
                    } | ModalKind::Checkbox
                )
            )
        }),
        ("Composer", |ctx| {
            ctx.modal.is_none() && ctx.popup.is_none() && ctx.overlay.is_none() && !ctx.leader_armed
        }),
        ("Roster", |ctx| ctx.overlay == Some(OverlayKind::Tasks)),
        ("Popup", |ctx| ctx.popup.is_some()),
        ("Vim insert", |ctx| ctx.vi == Some(ViMode::Insert)),
        ("Vim mode", |ctx| ctx.vi == Some(ViMode::Normal)),
        ("Key help", |ctx| ctx.overlay == Some(OverlayKind::Help)),
        ("Transcript view find", |ctx| {
            ctx.overlay == Some(OverlayKind::Pager(PagerMode::Find))
        }),
        ("Thread picker", |ctx| {
            ctx.overlay == Some(OverlayKind::Threads)
        }),
        ("Todo pop-up", |ctx| {
            matches!(ctx.overlay, Some(OverlayKind::Todo { .. }))
        }),
        ("Notifications", |ctx| {
            ctx.overlay == Some(OverlayKind::Notices)
        }),
        ("Opened notification", |ctx| {
            matches!(ctx.overlay, Some(OverlayKind::Notice(_)))
        }),
        ("Transcript view", |ctx| {
            ctx.overlay == Some(OverlayKind::Pager(PagerMode::Browse))
        }),
        ("Leader", |ctx| ctx.leader_armed),
        ("Pop-ups", |ctx| {
            matches!(
                ctx.overlay,
                Some(OverlayKind::Popup(_) | OverlayKind::SignIn(_))
            )
        }),
        ("Runs screen", |ctx| ctx.overlay == Some(OverlayKind::Runs)),
    ];

    /// The swept contexts a keys table context of the wiki stands for;
    /// panics on a label the table should not use.
    fn wiki_context(label: &str) -> Vec<KeyContext> {
        let (_, applies) = WIKI_CONTEXTS
            .iter()
            .find(|(name, _)| *name == label)
            .unwrap_or_else(|| panic!("{WIKI_PAGE}: no keys table context is called {label:?}"));
        swept_contexts()
            .into_iter()
            .map(|(ctx, _)| ctx)
            .filter(applies)
            .collect()
    }

    /// The keys a chord of the wiki's keys table names, as a terminal
    /// sends them. The wiki spells PgUp and PgDn out, names the kitty
    /// Ctrl+_ by the keys held, and writes a capital as `G` or
    /// `Shift+G`; otherwise it spells a key the way a help label does.
    fn wiki_chord(spelling: &str) -> Vec<KeyEvent> {
        if spelling == "Ctrl+Shift+-" {
            return vec![kitty_ctrl_underscore()];
        }
        let unshifted = spelling.strip_prefix("Shift+").unwrap_or(spelling);
        let mut chars = unshifted.chars();
        if let (Some(c), None) = (chars.next(), chars.next())
            && c.is_ascii_uppercase()
        {
            return vec![press(KeyCode::Char(c), KeyModifiers::SHIFT)];
        }
        let label = spelling
            .replace("PageUp", "PgUp")
            .replace("PageDown", "PgDn");
        label_keys(&label)
            .into_iter()
            .map(|(code, modifiers)| press(code, modifiers))
            .collect()
    }

    /// The wiki's name for a key: like `normalise`, except that a
    /// character keeps its case and Shift on a letter is its capital, so
    /// `Shift+g` and `G` are one name and `g` another.
    fn wiki_key_name(key: KeyEvent) -> (KeyCode, KeyModifiers) {
        if key == kitty_ctrl_underscore() {
            return (KeyCode::Char('_'), KeyModifiers::CONTROL);
        }
        let mut modifiers =
            key.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        let code = match key.code {
            KeyCode::Char(c) if modifiers.contains(KeyModifiers::SHIFT) => {
                KeyCode::Char(c.to_ascii_uppercase())
            }
            other => other,
        };
        if matches!(code, KeyCode::Char(_) | KeyCode::BackTab) {
            modifiers.remove(KeyModifiers::SHIFT);
        }
        (code, modifiers)
    }

    #[test]
    fn the_wiki_contexts_are_the_keys_table_labels() {
        let labels: Vec<&str> = WIKI_CONTEXTS.iter().map(|(label, _)| *label).collect();
        for label in &labels {
            assert!(!wiki_context(label).is_empty(), "{label} covers no context");
        }
        for (ctx, _) in swept_contexts() {
            assert!(
                labels
                    .iter()
                    .filter(|label| !matches!(**label, "Anywhere" | "Transcript"))
                    .any(|label| wiki_context(label).contains(&ctx)),
                "{ctx:?} has no context of its own on the keys table"
            );
        }
    }

    /// The keys table of the wiki's `TUI.md` agrees with the key map
    /// both ways: each chord it lists does something in a context its
    /// row names (a runs screen chord need only reach the screen, whose
    /// own tests hold its bindings), each key help replay that binds a
    /// key is listed, case kept, under a context covering the replay's
    /// and does there what the replay does, and no context lists a chord
    /// twice. Runs only with `COYOTE_WIKI_DIR` set, since the wiki is a
    /// separate clone.
    #[test]
    fn the_wiki_keys_table_matches_the_key_map_both_ways() {
        let Some(wiki) = wiki_dir() else { return };
        let page = std::fs::read_to_string(wiki.join(WIKI_PAGE)).unwrap();
        let rows = table_rows(&section(&page, "# Keys"));
        let mut documented: Vec<(&str, &str)> = Vec::new();
        for row in &rows {
            let [label, keys, _] = &row[..] else {
                panic!("a keys row has three cells: {row:?}");
            };
            let chords = code_spans(keys);
            assert!(!chords.is_empty(), "a keys row names a key: {row:?}");
            documented.extend(chords.into_iter().map(|chord| (label.as_str(), chord)));
        }

        let mut seen = std::collections::BTreeSet::new();
        let repeated: Vec<_> = documented
            .iter()
            .filter(|pair| !seen.insert(**pair))
            .collect();
        assert!(repeated.is_empty(), "{WIKI_PAGE} lists twice: {repeated:?}");
        let labels: std::collections::BTreeSet<&str> =
            documented.iter().map(|(label, _)| *label).collect();
        let expected: std::collections::BTreeSet<&str> =
            WIKI_CONTEXTS.iter().map(|(label, _)| *label).collect();
        assert_eq!(
            labels, expected,
            "the contexts {WIKI_PAGE} lists keys under"
        );

        let mut unbound = Vec::new();
        for (label, chord) in &documented {
            let contexts = wiki_context(label);
            for key in wiki_chord(chord) {
                let binds = |ctx: &KeyContext| match *label {
                    "Runs screen" => map_key(key, ctx) == Action::RunsKey(key),
                    _ => !passes_through(&map_key(key, ctx)),
                };
                if !contexts.iter().any(binds) {
                    unbound.push(format!("{label}: {chord} ({key:?})"));
                }
            }
        }
        assert!(
            unbound.is_empty(),
            "{WIKI_PAGE} lists keys the key map does not bind there:\n{}",
            unbound.join("\n")
        );

        let listed: Vec<_> = documented
            .iter()
            .map(|(label, chord)| (wiki_context(label), wiki_chord(chord)))
            .collect();
        let mut undocumented = Vec::new();
        for (context, label, replays) in help_examples() {
            for (key, ctx, action) in replays {
                if passes_through(&action) {
                    continue;
                }
                let named = wiki_key_name(key);
                if !listed.iter().any(|(contexts, keys)| {
                    contexts.contains(&ctx)
                        && keys.iter().any(|wiki_key| {
                            wiki_key_name(*wiki_key) == named && map_key(*wiki_key, &ctx) == action
                        })
                }) {
                    undocumented.push(format!("{context:?} {label:?}: {key:?} in {ctx:?}"));
                }
            }
        }
        assert!(
            undocumented.is_empty(),
            "key help replays {WIKI_PAGE} does not list:\n{}",
            undocumented.join("\n")
        );
    }
}
