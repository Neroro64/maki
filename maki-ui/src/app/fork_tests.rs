use super::tests::{
    CLAIM_DELIVERED, HANDLER_TIMEOUT, POPUP_NEVER_SHOWN, SUB_COST, SUB_TOKENS, SUBAGENT_NAME,
    TASK_ID, TEST_AREA, TYPED_TEXT, app_with_subagent, cmd, draw_to_buffer, hosted_app, new_host,
    plugin_key, press, rendered, subagent_msg, test_app, took_a_key, type_and_submit, type_keys,
    type_text, with_text,
};
use super::{App, MCP_AUTH_USAGE, Msg};
use crate::agent::shared_queue::QueuedMessage;
use crate::components::command::CommandPalette;
use crate::components::keybindings::key as kb;
use crate::components::{Action, ExitRequest, Overlay, Status, key};
use crate::repaint::Cadence;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_agent::command::{CommandScope, CustomCommand};
use maki_agent::tools::FileAccess;
use maki_agent::{AgentEvent, McpSnapshotReader, SharedBuf, TurnCompleteEvent};
use maki_config::PluginsConfig;
use maki_lua::test_support::wait_next;
use maki_lua::{
    FloatConfig, InputRequest, LuaCommandReader, PluginPermissions, PluginReach, UiAction,
    WinCommand, WinEvent,
};
use maki_providers::{Model, ModelTier};
use std::fs;
use std::sync::Arc;
use tempfile::TempDir;
use test_case::test_case;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const SPLASH_PROMPT: &str = "x";

const TAB_SKILLS: &str = r#"
require("maki.skills").publish(function()
  return { { name = "complete-code" }, { name = "complete-disabled", enabled = false } }
end)
"#;

const TAB_FILE: &str = "completed.txt";

const SEARCH_HISTORY: [&str; 2] = ["first prompt", "second prompt"];

const SEARCH_DRAFT: &str = "draft text";

const SEARCH_COMMAND: &str = "/help";

/// Two commands the palette matches at once: `Ctrl+R` lands on the last one
/// and shows a preview the palette also wants the arrows for.
const PACK_COMMAND: &str = "/pack";

const PACK_HISTORY: [&str; 2] = ["/packupdate", PACK_COMMAND];

const PACK_QUERY: &str = "pack";

#[test]
fn subagent_status_bar_uses_subagent_context_window() {
    const SUB_CONTEXT_WINDOW: u32 = 1_000_000;
    const SUB_CONTEXT_SIZE: u32 = 174_000;
    let mut app = app_with_subagent();
    app.state.model.context_window = 200_000;
    app.update(subagent_msg(
        AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
            message: Default::default(),
            usage: SUB_TOKENS,
            model: "global.anthropic.claude-haiku-5-5-1m".into(),
            provider: Arc::from("bedrock"),
            cost: SUB_COST,
            subsidised_list_cost: None,
            context_size: Some(SUB_CONTEXT_SIZE),
            context_window: SUB_CONTEXT_WINDOW,
        })),
        TASK_ID,
        Some(SUBAGENT_NAME),
    ));

    app.set_active_chat(1);
    let sub_view = rendered(&mut app);
    assert!(
        sub_view.contains("174.0k/1.0m"),
        "expected subagent 1.0m window in status bar, got: {sub_view}"
    );

    app.set_active_chat(0);
    let main_view = rendered(&mut app);
    assert!(
        main_view.contains("/200.0k"),
        "expected main chat 200.0k window in status bar, got: {main_view}"
    );
}

#[test_case(Msg::Key(key(KeyCode::Char('x'))); "typed_prompt")]
#[test_case(Msg::Paste(SPLASH_PROMPT.into()); "pasted_prompt")]
fn editing_first_prompt_settles_splash_animation(input: Msg) {
    let mut app = test_app();
    assert_eq!(app.cadence(), Cadence::SMOOTH);

    app.update(input);
    let _ = app.tick();
    assert_eq!(app.input_box.buffer.value(), SPLASH_PROMPT);
    assert_eq!(app.cadence(), Cadence::IDLE);

    app.update(Msg::Key(key(KeyCode::Backspace)));
    let _ = app.tick();
    assert!(app.input_box.buffer.value().is_empty());
    assert_eq!(app.cadence(), Cadence::IDLE);
}

#[test_case(ModelTier::Weak, kb::MODEL_NEXT.to_key_event(), ModelTier::Medium ; "next_from_weak")]
#[test_case(ModelTier::Medium, kb::MODEL_NEXT.to_key_event(), ModelTier::Strong ; "next_from_medium")]
#[test_case(ModelTier::Strong, kb::MODEL_NEXT.to_key_event(), ModelTier::Weak ; "next_wraps")]
#[test_case(ModelTier::Strong, kb::MODEL_PREVIOUS.to_key_event(), ModelTier::Medium ; "previous_from_strong")]
#[test_case(ModelTier::Medium, kb::MODEL_PREVIOUS.to_key_event(), ModelTier::Weak ; "previous_from_medium")]
#[test_case(ModelTier::Weak, kb::MODEL_PREVIOUS.to_key_event(), ModelTier::Strong ; "previous_wraps")]
fn model_tier_shortcuts_cycle_without_editing_input(
    current: ModelTier,
    shortcut: KeyEvent,
    expected: ModelTier,
) {
    let mut app = test_app();
    app.state
        .update_model(&Model::from_tier("anthropic", current).unwrap());
    with_text(&mut app);

    let actions = app.update(Msg::Key(shortcut));

    let [Action::ChangeModel(spec)] = actions.as_slice() else {
        panic!("expected a model change");
    };
    assert_eq!(Model::from_spec(spec).unwrap().tier, expected);
    assert_eq!(app.input_box.buffer.value(), TYPED_TEXT);
}

#[test]
fn orchestrate_toggle_and_objective_kickoff() {
    let mut app = test_app();
    assert!(!app.orchestrate);

    // bare command toggles on and arms the full protocol
    app.execute_command(cmd("/orchestrate"), 0);
    assert!(app.orchestrate && app.orchestrate_armed);
    let flash = app.status_bar.flash_text().unwrap();
    assert!(flash.contains("ON"), "flash={flash:?}");

    // the next message carries the full protocol, then the flag disarms
    let actions = app.submit_or_queue(QueuedMessage {
        text: "build the thing".into(),
        images: Vec::new(),
    });
    let Some(Action::SendMessage(input)) = actions.into_iter().next() else {
        panic!("expected a send");
    };
    assert!(input.message.contains("# ORCHESTRATE MODE"));
    assert!(input.message.ends_with("build the thing"));
    assert!(!app.orchestrate_armed);
    assert!(app.orchestrate, "toggle stays on for later turns");

    // agent is streaming now, so the next message queues instead of sending
    let actions = app.submit_or_queue(QueuedMessage {
        text: "keep going".into(),
        images: Vec::new(),
    });
    assert!(actions.is_empty(), "queued while streaming");
}

#[test]
fn orchestrate_with_objective_starts_the_run_immediately() {
    let mut app = test_app();
    assert!(!app.orchestrate);

    let actions = app.execute_command(cmd("/orchestrate ship the feature"), 0);
    assert!(app.orchestrate, "mode stays on for later turns");
    assert!(
        !app.orchestrate_armed,
        "protocol was consumed by the kickoff"
    );
    let Some(Action::SendMessage(input)) = actions.into_iter().next() else {
        panic!("expected the objective to go out as a turn");
    };
    assert!(input.message.contains("# ORCHESTRATE MODE"));
    assert!(input.message.ends_with("ship the feature"));
    // armed was consumed by the kickoff message
    assert!(!app.orchestrate_armed);
}

#[test]
fn orchestrate_off_sends_messages_untouched() {
    let mut app = test_app();
    let actions = app.submit_or_queue(QueuedMessage {
        text: "plain message".into(),
        images: Vec::new(),
    });
    let Some(Action::SendMessage(input)) = actions.into_iter().next() else {
        panic!("expected a send");
    };
    assert_eq!(input.message, "plain message");
}

/// The toggle is per-session like yolo, so it has to reach the log, and the
/// flash is the only place the user learns which way it went.
#[test]
fn checkpoint_command_records_the_toggle_in_meta() {
    let mut app = test_app();
    let access = FileAccess::fresh();
    app.file_access = Some(Arc::clone(&access));
    let session = app.state.session.id.to_string();
    access.begin_snapshot_turn(&session, 0);
    assert!(!access.needs_snapshot());
    app.checkpoint();
    assert_eq!(app.state.session.meta.checkpoint, None);

    app.execute_command(cmd("/checkpoint"), 0);
    app.checkpoint();
    assert_eq!(app.state.session.meta.checkpoint, Some(true));
    access.begin_snapshot_turn(&session, 1);
    assert!(access.needs_snapshot());
    let flash = app.status_bar.flash_text().unwrap();
    assert!(flash.contains("on"), "flash={flash:?}");

    app.execute_command(cmd("/checkpoint"), 0);
    app.checkpoint();
    assert_eq!(app.state.session.meta.checkpoint, Some(false));
    assert!(!access.needs_snapshot());
    access.begin_snapshot_turn(&session, 2);
    assert!(!access.needs_snapshot());
    let flash = app.status_bar.flash_text().unwrap();
    assert!(flash.contains("off"), "flash={flash:?}");
}

#[test_case("/mcp auth github", Some("github") ; "auth_names_the_server")]
#[test_case("/mcp auth", None ; "auth_without_a_server_is_usage")]
#[test_case("/mcp wrong github", None ; "another_subcommand_is_usage")]
fn mcp_auth_command(cmdline: &str, expected: Option<&str>) {
    let mut app = test_app();
    let actions = app.execute_command(cmd(cmdline), 0);
    match expected {
        Some(server) => assert!(matches!(
            &actions[..],
            [Action::AuthMcp(name)] if name == server
        )),
        None => {
            assert!(actions.is_empty());
            assert_eq!(app.status_bar.flash_text(), Some(MCP_AUTH_USAGE));
        }
    }
}

#[test_case("./comp", "./completed.txt" ; "relative_path")]
#[test_case(".\\comp", "./completed.txt" ; "windows_path")]
#[test_case("/cd ./comp", "/cd ./completed.txt" ; "command_argument_path")]
#[test_case("/cd .\\comp", "/cd ./completed.txt" ; "command_argument_windows_path")]
#[test_case("/skill:complete", "/skill:complete-code" ; "skill_name_prefix")]
#[test_case("/skill:code", "/skill:complete-code" ; "skill_name_contains")]
fn tab_completes_the_token_while_typing(text: &str, completed: &str) {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join(TAB_FILE), "").unwrap();
    let mut host = new_host();
    host.load_builtins(&PluginsConfig {
        enabled: true,
        names: vec!["tabcomplete".into()],
        ..PluginsConfig::default()
    })
    .unwrap();
    host.load_source("skills", TAB_SKILLS).unwrap();
    let (mut app, mut ui) = hosted_app(&mut host);
    type_keys(&mut app, text);
    let mode = app.state.mode;

    app.update(Msg::Key(key(KeyCode::Tab)));
    assert_eq!(app.state.mode, mode);
    let mut _popup = None;
    loop {
        match wait_next(&mut ui, HANDLER_TIMEOUT).expect(POPUP_NEVER_SHOWN) {
            UiAction::Input {
                req: InputRequest::Read,
                reply_tx,
            } => {
                let _ = reply_tx.send(Ok(app.input_snapshot()));
            }
            UiAction::Session { reply_tx, .. } => {
                let _ = reply_tx.send(Ok(serde_json::json!({ "cwd": tmp.path() })));
            }
            UiAction::KeybindDone(ticket) => {
                app.keybind_done(ticket);
            }
            UiAction::OpenWin {
                event_tx,
                mut cmd_rx,
                ..
            } => {
                while !matches!(
                    wait_next(&mut cmd_rx, HANDLER_TIMEOUT).expect(POPUP_NEVER_SHOWN),
                    WinCommand::SetVisible(true)
                ) {}
                event_tx
                    .send(WinEvent::Key {
                        key: plugin_key(KeyCode::Tab, KeyModifiers::NONE),
                    })
                    .unwrap();
                _popup = Some((event_tx, cmd_rx));
            }
            UiAction::Input {
                req: InputRequest::Edit(edit),
                reply_tx,
            } => {
                let reply = app.apply_input_edit(edit, TEST_AREA);
                assert!(reply.is_ok(), "{reply:?}");
                let _ = reply_tx.send(reply);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(app.input_box.buffer.value(), completed);
    assert_eq!(app.state.mode, mode);
}

/// A caret-anchored unfocused popup claiming {key}, as tab-complete opens one.
fn open_caret_claiming_popup(
    app: &mut App,
    key: &str,
) -> (UnboundedReceiver<WinEvent>, UnboundedSender<WinCommand>) {
    let (event_tx, event_rx) = unbounded_channel::<WinEvent>();
    let (cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
    let config = FloatConfig {
        anchor: maki_lua::Anchor::InputCaret,
        keys: vec![maki_lua::Key::parse(key).expect("nameable key")],
        ..FloatConfig::default()
    };
    app.float_mgr
        .open(Arc::new(SharedBuf::new()), config, false, event_tx, cmd_rx);
    let _ = draw_to_buffer(app);
    (event_rx, cmd_tx)
}

/// Tab is the mode-toggle key. A popup that claims it must take it before the
/// toggle, the way the `@` popup takes `<CR>` before the message sends.
#[test]
fn a_caret_popup_claiming_tab_takes_it_from_the_mode_toggle() {
    let mut app = test_app();
    let (mut events, _cmd_tx) = open_caret_claiming_popup(&mut app, "<Tab>");
    let before = app.state.mode;
    app.update(Msg::Key(key(KeyCode::Tab)));
    assert_eq!(
        app.state.mode, before,
        "Tab must not toggle mode while the popup claims it"
    );
    assert!(took_a_key(&mut events), "{CLAIM_DELIVERED}");
}

fn app_with_prompt_history() -> App {
    let mut app = test_app();
    for prompt in SEARCH_HISTORY {
        type_and_submit(&mut app, prompt);
    }
    type_text(&mut app, SEARCH_DRAFT);
    app
}

fn press_ctrl(app: &mut App, code: KeyCode) {
    app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::CONTROL)));
}

#[test]
fn ctrl_r_reverse_search_walks_the_history_and_enter_accepts_the_match() {
    let mut app = app_with_prompt_history();
    app.status = Status::Idle;

    press_ctrl(&mut app, KeyCode::Char('r'));
    assert!(app.input_box.in_history_search());
    assert_eq!(app.input_box.buffer.value(), SEARCH_HISTORY[1]);

    press_ctrl(&mut app, KeyCode::Char('r'));
    assert_eq!(app.input_box.buffer.value(), SEARCH_HISTORY[0]);

    press(&mut app, KeyCode::Up);
    assert_eq!(app.input_box.buffer.value(), SEARCH_HISTORY[1]);

    press(&mut app, KeyCode::Enter);
    assert!(!app.input_box.in_history_search());
    assert_eq!(app.input_box.buffer.value(), SEARCH_HISTORY[1]);
    assert_eq!(app.input_box.draft_text(), SEARCH_DRAFT);

    app.input_box.history_down();
    assert_eq!(app.input_box.buffer.value(), SEARCH_DRAFT);

    type_text(&mut app, "x");
    assert_eq!(app.input_box.buffer.value(), format!("x{SEARCH_DRAFT}"));
}

#[test]
fn ctrl_r_search_typing_filters_and_esc_gives_the_draft_back() {
    let mut app = app_with_prompt_history();

    press_ctrl(&mut app, KeyCode::Char('r'));
    type_text(&mut app, "first");
    assert_eq!(app.input_box.buffer.value(), SEARCH_HISTORY[0]);
    type_text(&mut app, "?nomatch");
    assert_eq!(
        app.input_box.buffer.value(),
        "",
        "no match clears the input"
    );

    press(&mut app, KeyCode::Esc);
    assert!(!app.input_box.in_history_search());
    assert_eq!(app.input_box.buffer.value(), SEARCH_DRAFT);
}

/// A previewed `/command` is only on screen: `Enter` takes it into the input
/// for editing, it never runs what the palette shows.
#[test]
fn ctrl_r_enter_on_a_command_preview_edits_it_instead_of_running_it() {
    let mut app = test_app();
    app.input_box.push_history(SEARCH_COMMAND.into());
    type_text(&mut app, SEARCH_DRAFT);

    press_ctrl(&mut app, KeyCode::Char('r'));
    assert_eq!(app.input_box.buffer.value(), SEARCH_COMMAND);

    press(&mut app, KeyCode::Enter);
    assert!(!app.input_box.in_history_search());
    assert_eq!(app.input_box.buffer.value(), SEARCH_COMMAND);
    assert!(!app.help_modal.is_open());
}

#[test]
fn ctrl_r_esc_on_a_command_preview_aborts_the_search() {
    let mut app = test_app();
    app.input_box.push_history(SEARCH_COMMAND.into());
    type_text(&mut app, SEARCH_DRAFT);

    press_ctrl(&mut app, KeyCode::Char('r'));
    assert_eq!(app.input_box.buffer.value(), SEARCH_COMMAND);

    press(&mut app, KeyCode::Esc);
    assert!(!app.input_box.in_history_search());
    assert_eq!(app.input_box.buffer.value(), SEARCH_DRAFT);
    assert!(!app.command_palette.matches_input(SEARCH_DRAFT));
}

#[test]
fn ctrl_r_arrows_walk_the_matches_behind_a_command_preview() {
    let mut app = test_app();
    app.command_palette = CommandPalette::new(
        Arc::from([CustomCommand {
            name: PACK_COMMAND.into(),
            description: String::new(),
            content: String::new(),
            scope: CommandScope::User,
            accepts_args: false,
            argument_hint: None,
        }]),
        McpSnapshotReader::empty(),
        LuaCommandReader::empty(),
    );
    for entry in PACK_HISTORY {
        app.input_box.push_history(entry.into());
    }

    press_ctrl(&mut app, KeyCode::Char('r'));
    type_text(&mut app, PACK_QUERY);
    assert_eq!(app.input_box.buffer.value(), PACK_HISTORY[1]);

    press(&mut app, KeyCode::Down);
    assert_eq!(app.input_box.buffer.value(), PACK_HISTORY[0]);
    press(&mut app, KeyCode::Up);
    assert_eq!(app.input_box.buffer.value(), PACK_HISTORY[1]);
    assert!(app.input_box.in_history_search());
}

/// Ctrl+C inside a search behaves like Ctrl+C on a draft: the first press
/// discards the input (the parked text with it) and closes the search, and
/// the next press quits from the now-empty box.
#[test]
fn ctrl_c_inside_a_search_clears_then_quits() {
    let mut app = app_with_prompt_history();
    app.status = Status::Idle;

    press_ctrl(&mut app, KeyCode::Char('r'));
    assert_eq!(app.input_box.buffer.value(), SEARCH_HISTORY[1]);

    press_ctrl(&mut app, KeyCode::Char('c'));
    assert!(!app.input_box.in_history_search());
    assert!(app.input_box.is_empty());
    assert_eq!(app.exit_request, ExitRequest::None);

    press_ctrl(&mut app, KeyCode::Char('c'));
    assert_eq!(app.exit_request, ExitRequest::Success);
}

#[test]
fn command_history_completion_records_and_cycles_executed_commands() {
    let mut app = test_app();
    app.input_box.set_history(Default::default());
    app.status = Status::Idle;

    for cmd in ["/review HEAD~2", "/review HEAD~1"] {
        type_and_submit(&mut app, cmd);
        app.review.close();
    }
    type_and_submit(&mut app, "regular prompt");
    type_and_submit(&mut app, "/skill:alpha first");
    type_and_submit(&mut app, "/skill:beta second");

    type_text(&mut app, "/review ");
    press(&mut app, KeyCode::Up);
    assert_eq!(app.input_box.buffer.value(), "/review HEAD~1");
    press(&mut app, KeyCode::Up);
    assert_eq!(app.input_box.buffer.value(), "/review HEAD~2");
    press(&mut app, KeyCode::Up);
    assert_eq!(app.input_box.buffer.value(), "/review HEAD~2");
    press(&mut app, KeyCode::Down);
    assert_eq!(app.input_box.buffer.value(), "/review HEAD~1");
    press(&mut app, KeyCode::Down);
    assert_eq!(app.input_box.buffer.value(), "/review ");

    app.input_box.discard();
    type_text(&mut app, "/skill");
    press(&mut app, KeyCode::Up);
    assert_eq!(app.input_box.buffer.value(), "/skill:beta second");
    press(&mut app, KeyCode::Up);
    assert_eq!(app.input_box.buffer.value(), "/skill:alpha first");
    press(&mut app, KeyCode::Down);
    assert_eq!(app.input_box.buffer.value(), "/skill:beta second");
    press(&mut app, KeyCode::Down);
    assert_eq!(app.input_box.buffer.value(), "/skill");
}

#[test]
fn plugin_completed_skill_and_review_commands_cycle_with_up_arrow() {
    let mut app = test_app();
    app.status = Status::Idle;
    let completer = PluginReach::new(PluginPermissions::trusted());

    let write_and_submit = |app: &mut App, text: &str| {
        let before = app.input_box.buffer.version();
        type_text(app, text);
        app.input_box.buffer.written_by(&completer, before);
        press(app, KeyCode::Enter);
    };

    write_and_submit(&mut app, "/review HEAD~1");
    app.review.close();
    write_and_submit(&mut app, "/skill:alpha first");

    type_text(&mut app, "/skill:");
    press(&mut app, KeyCode::Up);
    assert_eq!(app.input_box.buffer.value(), "/skill:alpha first");

    for _ in 0.."/skill:alpha first".len() {
        press(&mut app, KeyCode::Backspace);
    }
    type_text(&mut app, "/review ");
    press(&mut app, KeyCode::Up);
    assert_eq!(app.input_box.buffer.value(), "/review HEAD~1");
}
