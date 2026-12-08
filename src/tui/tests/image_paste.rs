use super::*;
use crate::client::Model;
use crate::repl::PreparedPaste;
use crate::tui::run_loop::read_clipboard_paste;
use crate::utils::ClipboardContent;

/// The loop's paste without its worker thread: the read and the save run
/// in line, and the result lands as the worker's message would.
fn paste_clipboard_with(
    app: &mut App,
    model: Option<&Model>,
    read: impl FnOnce() -> anyhow::Result<ClipboardContent>,
) {
    app.handle_msg(UiMsg::ClipboardPasted(read_clipboard_paste(model, read)));
}

fn paste(harness: &mut Harness, model: Option<&Model>, content: ClipboardContent) {
    paste_clipboard_with(&mut harness.app, model, || Ok(content));
}

/// Pastes the image file `<name>` in the temp dir. The path must be absolute
/// on every OS (`/tmp` has no drive on Windows and resolves against the
/// working directory, which other tests move).
fn paste_image(harness: &mut Harness, name: &str) -> String {
    let path = std::env::temp_dir().join(name);
    paste(
        harness,
        None,
        ClipboardContent::ImageFiles(vec![path.clone()]),
    );
    path.to_str().unwrap().to_string()
}

/// `[Image #1]` in the draft: a pasted image's placeholder, or the same
/// text typed by hand.
fn image_placeholder(harness: &mut Harness, pasted: bool) {
    if pasted {
        paste_image(harness, "shot.png");
    } else {
        harness.type_text("[Image #1]");
    }
}

/// A turn sent from a draft with `[Image #1]` and a typed `[Image #9]`,
/// started as the loop starts a submitted line, and answered.
fn image_turn(no_color: bool, pasted: bool) -> Harness {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(no_color);
    harness.type_text("see ");
    image_placeholder(&mut harness, pasted);
    harness.type_text(" and [Image #9]");
    let Some(Command::Submit(line, images)) = harness.press(KeyCode::Enter) else {
        panic!("the line is sent");
    };
    harness
        .app
        .begin_turn_with_images(&line, false, images.len());
    harness
        .app
        .handle_msg(UiMsg::AssistantText("a reply".to_string()));
    harness.app.end_turn(false, &TurnOutcome::default());
    harness
}

fn draft_with_image(harness: &mut Harness, pasted: bool) {
    harness.type_text("next ");
    image_placeholder(harness, pasted);
    harness.type_text(" and [Image #9]");
}

/// The cells `needle` takes on row `y` of the last frame.
fn cells_of<'a>(harness: &'a Harness, y: u16, needle: &str) -> Vec<&'a ratatui::buffer::Cell> {
    let row = row_text(harness, y);
    let at = row
        .find(needle)
        .unwrap_or_else(|| panic!("{needle} in {row}"));
    let x = u16::try_from(row[..at].chars().count()).unwrap();
    let width = u16::try_from(needle.len()).unwrap();
    let buffer = harness.terminal.backend().buffer();
    (x..x + width).map(|x| &buffer[(x, y)]).collect()
}

/// On row `y`, the pasted image's placeholder is in the accent and the
/// typed one is not, both in the row's own boldness.
fn assert_placeholders_on_row(harness: &Harness, y: u16, bold: bool, frame: &str) {
    let accent = harness.app.theme.image_placeholder.fg.unwrap();
    for cell in cells_of(harness, y, "[Image #1]") {
        assert_eq!(cell.fg, accent, "{frame}");
        assert_eq!(cell.modifier.contains(Modifier::BOLD), bold, "{frame}");
    }
    for cell in cells_of(harness, y, "[Image #9]") {
        assert_eq!(cell.fg, Color::Reset, "{frame}");
        assert_eq!(cell.modifier.contains(Modifier::BOLD), bold, "{frame}");
    }
}

#[test]
fn a_sent_lines_image_placeholder_is_coloured_in_the_transcript_and_the_pager() {
    let mut harness = image_turn(false, true);
    let frame = harness.draw();
    insta::assert_snapshot!("image_placeholder_transcript_80x24", &frame);
    let row = screen_row(&harness, "\u{258E} see [Image #1] and [Image #9]");
    assert_placeholders_on_row(&harness, row, true, &frame);
    let tint = harness.app.theme.user_prompt_tint.bg.unwrap();
    assert!(
        cells_of(&harness, row, "[Image #1]")
            .iter()
            .all(|cell| cell.bg == tint),
        "{frame}"
    );

    harness.app.handle_key(ctrl(KeyCode::Char('t')));
    let frame = harness.draw();
    assert!(
        harness.app.pager().is_some(),
        "Ctrl+T opened no pager:\n{frame}"
    );
    let row = screen_row(&harness, "\u{258E} see [Image #1] and [Image #9]");
    assert_placeholders_on_row(&harness, row, true, &frame);
}

#[test]
fn a_drafts_image_placeholder_is_coloured_in_the_composer() {
    let mut harness = image_turn(false, true);
    draft_with_image(&mut harness, true);
    let frame = harness.draw();
    insta::assert_snapshot!("image_placeholder_composer_80x24", &frame);
    assert_placeholders_on_row(&harness, COMPOSER_TEXT_ROW, false, &frame);
}

/// Under `NO_COLOR` a pasted image's placeholder is drawn exactly as the
/// same text typed by hand.
#[test]
fn no_color_draws_an_image_placeholder_as_plain_text() {
    let mut harness = image_turn(true, true);
    draft_with_image(&mut harness, true);
    let frame = harness.draw();
    insta::assert_snapshot!("image_placeholder_no_color_80x24", &frame);
    let mut typed = image_turn(true, false);
    draft_with_image(&mut typed, false);
    assert_eq!(typed.draw(), frame);
    assert_eq!(
        typed.terminal.backend().buffer(),
        harness.terminal.backend().buffer()
    );
    for cell in cells_of(&harness, COMPOSER_TEXT_ROW, "[Image #1]") {
        assert_eq!(cell.fg, Color::Reset, "{frame}");
    }
}

#[test]
fn ctrl_v_and_alt_v_ask_the_loop_to_paste() {
    let mut harness = Harness::standalone(80, 24);
    for key in [ctrl(KeyCode::Char('v')), alt(KeyCode::Char('v'))] {
        assert_eq!(
            harness.app.handle_key(key),
            Some(Command::PasteImage),
            "{key:?}"
        );
    }
}

#[test]
fn each_pasted_image_gets_the_next_placeholder_and_its_path_is_kept() {
    let mut harness = Harness::standalone(80, 24);
    let first = paste_image(&mut harness, "shot.png");
    assert_eq!(harness.app.composer_text(), "[Image #1]");
    harness.type_text(" and ");
    let second = paste_image(&mut harness, "other.png");
    assert_eq!(harness.app.composer_text(), "[Image #1] and [Image #2]");
    assert_eq!(harness.app.pasted_images, vec![first, second]);
}

#[test]
fn a_text_clipboard_is_pasted_as_text() {
    let mut harness = Harness::standalone(80, 24);
    paste(
        &mut harness,
        None,
        ClipboardContent::Text("one\r\ntwo".to_string()),
    );
    assert_eq!(harness.app.composer.lines(), ["one", "two"]);
    assert!(harness.app.pasted_images.is_empty());
}

#[test]
fn an_empty_clipboard_changes_nothing() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("draft");
    paste(&mut harness, None, ClipboardContent::Empty);
    assert_eq!(harness.app.composer_text(), "draft");
    assert!(harness.app.pasted_images.is_empty());
}

#[test]
fn what_cannot_be_pasted_is_said_in_the_transcript() {
    let mut harness = Harness::standalone(120, 24);
    paste(&mut harness, None, ClipboardContent::NonImageFiles(2));
    paste_clipboard_with(&mut harness.app, None, || {
        Err(anyhow::anyhow!("no system clipboard"))
    });
    let frame = harness.draw();
    assert!(frame.contains("Copied files are not images."), "{frame}");
    assert!(
        frame.contains("Clipboard unavailable: no system clipboard"),
        "{frame}"
    );
    assert_eq!(harness.app.composer_text(), "");
}

/// With the context in hand the model is checked at paste time, as the
/// REPL does; during a turn the image is taken and the send checks it.
#[test]
fn an_image_for_a_model_without_vision_is_refused_while_idle() {
    let ctx = chat_ctx();
    assert!(!ctx.current_model().supports_vision());
    let mut harness = Harness::new(200, 24, plain_config(), FooterInfo::default());
    paste(
        &mut harness,
        Some(ctx.current_model()),
        ClipboardContent::ImageFiles(vec![PathBuf::from("shot.png")]),
    );
    let frame = harness.draw();
    assert!(frame.contains("does not accept images"), "{frame}");
    assert_eq!(harness.app.composer_text(), "");
    assert!(harness.app.pasted_images.is_empty());

    paste_image(&mut harness, "shot.png");
    assert_eq!(harness.app.composer_text(), "[Image #1]");
}

#[test]
fn backspace_and_delete_take_a_pasted_placeholder_whole() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("see ");
    paste_image(&mut harness, "shot.png");
    harness.type_text(" now");
    for _ in 0..4 {
        harness.press(KeyCode::Left);
    }
    harness.press(KeyCode::Backspace);
    assert_eq!(harness.app.composer_text(), "see  now");

    harness.app.set_composer_text("[Image #1] now");
    harness.press(KeyCode::Home);
    harness.press(KeyCode::Delete);
    assert_eq!(harness.app.composer_text(), " now");
}

#[test]
fn a_placeholder_naming_no_pasted_image_is_edited_char_by_char() {
    let mut harness = Harness::standalone(80, 24);
    paste_image(&mut harness, "shot.png");
    harness.type_text(" [Image #9]");
    harness.press(KeyCode::Backspace);
    assert_eq!(harness.app.composer_text(), "[Image #1] [Image #9");

    harness.app.set_composer_text("[Image #9]");
    harness.press(KeyCode::Home);
    harness.press(KeyCode::Delete);
    assert_eq!(harness.app.composer_text(), "Image #9]");
}

#[test]
fn an_idle_submit_hands_the_pasted_paths_on_with_the_line() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("look at ");
    let path = paste_image(&mut harness, "shot.png");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(
            "look at [Image #1]".to_string(),
            vec![path]
        ))
    );
    assert!(harness.app.pasted_images.is_empty());
}

#[test]
fn clearing_or_replacing_the_line_forgets_the_pasted_images() {
    let mut harness = Harness::standalone(80, 24);
    paste_image(&mut harness, "shot.png");
    harness.app.handle_key(ctrl(KeyCode::Char('c')));
    assert_eq!(harness.app.composer_text(), "");
    assert!(harness.app.pasted_images.is_empty());

    harness.type_text("earlier");
    harness.press(KeyCode::Enter);
    paste_image(&mut harness, "shot.png");
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "earlier");
    assert!(harness.app.pasted_images.is_empty());
}

#[test]
fn walking_the_history_and_back_keeps_the_drafts_images() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.history.push("earlier");
    harness.type_text("look at ");
    let path = paste_image(&mut harness, "shot.png");
    harness.press(KeyCode::Up);
    assert_eq!(harness.app.composer_text(), "earlier");
    assert!(harness.app.pasted_images.is_empty());
    harness.press(KeyCode::Down);
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(
            "look at [Image #1]".to_string(),
            vec![path]
        ))
    );
}

#[test]
fn sending_a_recalled_entry_drops_the_drafts_images_for_good() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.history.push("earlier");
    harness.type_text("look at ");
    paste_image(&mut harness, "shot.png");
    harness.press(KeyCode::Up);
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit("earlier".to_string(), Vec::new()))
    );
    harness.press(KeyCode::Down);
    assert!(harness.app.pasted_images.is_empty());
    harness.press(KeyCode::Up);
    harness.press(KeyCode::Down);
    assert_eq!(harness.app.composer_text(), "");
    assert!(harness.app.pasted_images.is_empty());
    harness.type_text("fresh [Image #1]");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit("fresh [Image #1]".to_string(), Vec::new()))
    );
}

#[test]
fn a_line_with_images_is_queued_mid_turn_with_its_images() {
    let mut harness = Harness::new(120, 24, plain_config(), FooterInfo::default());
    harness.app.begin_turn("explain", false);
    harness.type_text("and this ");
    let path = paste_image(&mut harness, "shot.png");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Queue(
            "and this [Image #1]".to_string(),
            vec![path.clone()]
        ))
    );
    assert_eq!(harness.app.composer_text(), "");
    assert!(harness.app.pasted_images.is_empty());
    assert_eq!(
        harness.app.queued,
        vec![QueuedLine {
            text: "and this [Image #1]".to_string(),
            images: vec![path],
            command: false,
        }]
    );
    let frame = harness.draw();
    assert!(frame.contains("pending: 1"), "{frame}");
}

/// The whole way of an image line typed mid-turn: Enter queues it, the
/// next tool round hands it to the model with the image attached to that
/// round's result, the request built next still carries the image, and
/// the transcript records the line with its placeholder.
#[test]
#[serial]
fn an_image_line_queued_mid_turn_reaches_the_next_request_and_the_transcript() {
    let recording = crate::events::RecordingSink::install();
    let shot = crate::utils::temp_file("-mid-turn-request-", ".png");
    let _shot_guard = crate::utils::fs::TempFileGuard::new(vec![shot.clone()]);
    image::RgbaImage::new(2, 2)
        .save_with_format(&shot, image::ImageFormat::Png)
        .unwrap();
    let mut harness = Harness::new(120, 24, plain_config(), FooterInfo::default());
    harness.app.begin_turn("explain", false);
    harness.type_text("look at ");
    let path = paste_image(&mut harness, shot.file_name().unwrap().to_str().unwrap());
    let Some(Command::Queue(text, images)) = harness.press(KeyCode::Enter) else {
        panic!("the image line was not queued");
    };

    let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
    let model = vision_model();
    ctx.model = model.clone();
    queued::queue_user_message(&ctx.notification_queue, &text, images);
    let call = crate::function::ToolCall::new(
        "unknown_tool".into(),
        serde_json::json!({}),
        Some("call_1".into()),
    );
    let results = run_async(crate::function::eval_tool_calls(&mut ctx, vec![call])).unwrap();
    let sources: Vec<&str> = results[0]
        .attachments
        .iter()
        .map(|image| image.source.as_str())
        .collect();
    assert_eq!(sources, [path.as_str()]);

    let mut input = Input::from_str(&ctx, "explain", None)
        .unwrap()
        .merge_tool_results(String::new(), results);
    input.set_role_model(model.clone());
    let request = input.prepare_completion_data(&model, false).unwrap();
    let round = request
        .messages
        .iter()
        .find_map(|message| match &message.content {
            crate::client::MessageContent::ToolCalls(calls) => Some(calls),
            _ => None,
        })
        .expect("the request has the tool round");
    let result = &round.tool_results[0];
    assert_eq!(result.attachments.len(), 1, "{:?}", result.output);
    assert!(!result.attachments[0].data.is_empty());
    assert_eq!(
        result.output["system_notifications"][0]["text"],
        "look at [Image #1]"
    );

    let sent = recording
        .drain()
        .into_iter()
        .find_map(|event| match event {
            Event::QueuedInputSent { text, images } if text == "look at [Image #1]" => {
                Some((text, images))
            }
            _ => None,
        })
        .expect("the line was not reported sent");
    harness
        .app
        .handle_msg(UiMsg::QueuedInputSent(sent.0, sent.1));
    assert!(harness.app.queued.is_empty());
    let frame = harness.draw();
    assert!(
        frame.contains("look at [Image #1] (sent mid-turn)"),
        "{frame}"
    );
}

/// A model without vision refuses the line mid-turn as it would after
/// the turn, and the draft stays for the user to change.
#[test]
fn a_line_with_images_is_refused_mid_turn_by_a_model_without_vision() {
    let mut ctx = chat_ctx();
    let refusal = crate::config::vision_unsupported_message(ctx.current_model());
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("explain", false);
    harness.type_text("and this ");
    let path = paste_image(&mut harness, "shot.png");
    assert_eq!(harness.press(KeyCode::Enter), None);
    assert_eq!(harness.app.composer_text(), "and this [Image #1]");
    assert_eq!(harness.app.pasted_images, vec![path]);
    assert!(harness.app.queued.is_empty());
    let notices: Vec<&str> = harness
        .app
        .transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell {
            Cell::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(notices, [refusal.as_str()]);
}

/// Alt+Up queues the draft in place of the line it takes back, so on a
/// model without vision a draft with images is refused the same way and
/// the held line stays held.
#[test]
fn alt_up_refuses_a_draft_with_images_on_a_model_without_vision() {
    let mut ctx = chat_ctx();
    let refusal = crate::config::vision_unsupported_message(ctx.current_model());
    let mut harness = Harness::for_ctx(&ctx);
    harness.app.sync_from_ctx(&mut ctx);
    harness.app.begin_turn("explain", false);
    harness.type_text("held");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Queue("held".to_string(), Vec::new()))
    );
    harness.type_text("and this ");
    let path = paste_image(&mut harness, "shot.png");
    assert_eq!(harness.app.handle_key(alt(KeyCode::Up)), None);
    assert_eq!(harness.app.composer_text(), "and this [Image #1]");
    assert_eq!(harness.app.pasted_images, vec![path]);
    assert_eq!(
        harness.app.queued,
        vec![QueuedLine::prompt("held", Vec::new())]
    );
    let notices: Vec<&str> = harness
        .app
        .transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell {
            Cell::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(notices, [refusal.as_str()]);
}

/// Alt+Up gives a held image line back with its images, so its
/// placeholders still name them.
#[test]
fn taking_a_held_image_line_back_restores_its_images() {
    let mut harness = Harness::new(120, 24, plain_config(), FooterInfo::default());
    harness.app.begin_turn("explain", false);
    harness.type_text("see ");
    let path = paste_image(&mut harness, "shot.png");
    assert!(matches!(
        harness.press(KeyCode::Enter),
        Some(Command::Queue(..))
    ));
    assert_eq!(
        harness.app.handle_key(alt(KeyCode::Up)),
        Some(Command::Unqueue {
            held: Some(QueuedLine::prompt("see [Image #1]", vec![path.clone()])),
            draft: None,
        })
    );
    assert_eq!(harness.app.composer_text(), "see [Image #1]");
    assert_eq!(harness.app.pasted_images, vec![path]);
}

/// The line the model was handed mid-turn keeps its placeholder, drawn
/// apart as in a line sent after the turn.
#[test]
fn a_line_sent_mid_turn_colours_its_image_placeholder() {
    let mut harness = Harness::standalone(80, 24);
    harness.app.set_no_color(false);
    harness.app.begin_turn("explain", false);
    harness.app.handle_msg(UiMsg::QueuedInputSent(
        "see [Image #1] and [Image #9]".to_string(),
        vec!["/tmp/shot.png".to_string()],
    ));
    let frame = harness.draw();
    let row = (0..24)
        .find(|&y| row_text(&harness, y).contains("see [Image #1] and [Image #9]"))
        .unwrap_or_else(|| panic!("no mid-turn row:\n{frame}"));
    let accent = harness.app.theme.image_placeholder.fg.unwrap();
    for cell in cells_of(&harness, row, "[Image #1]") {
        assert_eq!(cell.fg, accent, "{frame}");
    }
    for cell in cells_of(&harness, row, "[Image #9]") {
        assert_ne!(cell.fg, accent, "{frame}");
    }
}

#[test]
fn taking_a_held_line_back_forgets_the_pasted_images() {
    let mut harness = Harness::new(120, 24, plain_config(), FooterInfo::default());
    harness.app.begin_turn("explain", false);
    harness.type_text("held");
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Queue("held".to_string(), Vec::new()))
    );
    paste_image(&mut harness, "shot.png");
    harness.press(KeyCode::Backspace);
    assert_eq!(harness.app.composer_text(), "");
    assert!(!harness.app.pasted_images.is_empty());
    harness.app.handle_key(alt(KeyCode::Up));
    assert_eq!(harness.app.composer_text(), "held");
    assert!(harness.app.pasted_images.is_empty());
}

#[test]
fn ctrl_v_and_alt_v_paste_during_a_turn_too() {
    let mut harness = Harness::new(120, 24, plain_config(), FooterInfo::default());
    harness.app.begin_turn("explain", false);
    for key in [ctrl(KeyCode::Char('v')), alt(KeyCode::Char('v'))] {
        assert_eq!(
            harness.app.handle_key(key),
            Some(Command::PasteImage),
            "{key:?}"
        );
    }
}

#[test]
fn ctrl_v_and_alt_v_leave_the_cursor_of_a_long_draft_where_it_was() {
    let mut harness = Harness::standalone(40, 8);
    let draft: Vec<String> = (0..30).map(|n| format!("line{n}")).collect();
    harness.app.set_composer_text(&draft.join("\n"));
    for _ in 0..30 {
        harness.press(KeyCode::Up);
    }
    harness.press(KeyCode::Home);
    harness.draw();
    harness.app.handle_key(ctrl(KeyCode::Char('v')));
    harness.app.handle_key(alt(KeyCode::Char('v')));
    harness.type_text("X");
    assert_eq!(harness.app.composer.lines()[0], "Xline0");
    assert_eq!(harness.app.composer.lines().len(), 30);
}

#[test]
fn one_clipboard_holding_two_images_gets_a_placeholder_for_each() {
    let mut harness = Harness::standalone(80, 24);
    paste(
        &mut harness,
        None,
        ClipboardContent::ImageFiles(vec![PathBuf::from("a.png"), PathBuf::from("b.png")]),
    );
    let text = harness.app.composer_text();
    assert!(text.contains("[Image #1]"), "{text}");
    assert!(text.contains("[Image #2]"), "{text}");
    assert_eq!(harness.app.pasted_images.len(), 2);
}

#[test]
fn a_placeholder_removed_whole_leaves_a_plain_line_to_send() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("hi ");
    paste_image(&mut harness, "shot.png");
    harness.press(KeyCode::Backspace);
    assert_eq!(harness.app.composer_text(), "hi ");
    assert!(matches!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(line, _)) if line == "hi"
    ));
    assert!(harness.app.pasted_images.is_empty());
}

#[test]
fn pastes_are_numbered_in_the_order_they_land() {
    let mut harness = Harness::standalone(80, 24);
    let second = PreparedPaste::Images(vec!["/tmp/second.png".to_string()]);
    let first = PreparedPaste::Images(vec!["/tmp/first.png".to_string()]);
    harness.app.handle_msg(UiMsg::ClipboardPasted(second));
    harness.type_text(" ");
    harness.app.handle_msg(UiMsg::ClipboardPasted(first));
    assert_eq!(harness.app.composer_text(), "[Image #1] [Image #2]");
    assert_eq!(
        harness.app.pasted_images,
        ["/tmp/second.png", "/tmp/first.png"]
    );
}

#[test]
fn a_paste_landing_after_the_send_goes_into_the_next_draft() {
    let mut harness = Harness::standalone(80, 24);
    harness.type_text("sent");
    assert!(matches!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(..))
    ));
    harness.type_text("next ");
    harness
        .app
        .handle_msg(UiMsg::ClipboardPasted(PreparedPaste::Images(vec![
            "/tmp/late.png".to_string(),
        ])));
    assert_eq!(harness.app.composer_text(), "next [Image #1]");
    assert_eq!(harness.app.pasted_images, ["/tmp/late.png"]);
}

#[test]
fn a_prefill_replacing_the_draft_forgets_the_pasted_images() {
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    paste_image(&mut harness, "shot.png");
    ctx.pending_prefill = Some("edited line".to_string());
    harness.app.sync_from_ctx(&mut ctx);
    assert_eq!(harness.app.composer_text(), "edited line");
    assert!(harness.app.pasted_images.is_empty());
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit("edited line".to_string(), Vec::new()))
    );
}

#[test]
fn an_undone_image_line_comes_back_with_its_images() {
    let mut ctx = chat_ctx();
    let mut harness = Harness::for_ctx(&ctx);
    paste_image(&mut harness, "shot.png");
    ctx.pending_prefill = Some("look at [Image #1]".to_string());
    ctx.pending_prefill_images = vec!["/tmp/undone.png".to_string()];
    harness.app.sync_from_ctx(&mut ctx);
    assert_eq!(harness.app.composer_text(), "look at [Image #1]");
    assert_eq!(harness.app.pasted_images, ["/tmp/undone.png"]);
    assert!(ctx.pending_prefill_images.is_empty());
    assert_eq!(
        harness.press(KeyCode::Enter),
        Some(Command::Submit(
            "look at [Image #1]".to_string(),
            vec!["/tmp/undone.png".to_string()]
        ))
    );
}

#[test]
fn undoing_an_answered_image_prompt_gives_the_line_back_with_its_image() {
    let (mut ctx, mut harness, path, _shot) = answered_image_prompt();
    harness.app.begin_turn(".undo", true);
    ctx.undo_last_exchange().unwrap();
    harness.app.end_turn(true, &TurnOutcome::default());
    harness.app.sync_from_ctx(&mut ctx);
    assert!(
        !harness
            .app
            .transcript
            .cells()
            .iter()
            .any(|cell| matches!(cell, Cell::User { .. }))
    );
    assert!(!ctx.session.as_ref().unwrap().has_user_messages());
    assert_eq!(harness.app.composer_text(), "look at [Image #1]");
    assert_eq!(harness.app.pasted_images, [path]);
}
