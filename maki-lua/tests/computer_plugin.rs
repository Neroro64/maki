use std::sync::Arc;

use maki_agent::tools::ToolRegistry;
use maki_agent::tools::test_support::stub_ctx;
use maki_agent::{AgentMode, ToolOutput};
use maki_lua::PluginHost;
use maki_lua::test_support::runtime;
use serde_json::{Map, Value, json};
use tempfile::tempdir;
use test_case::test_case;

const COMPUTER_PLUGIN_SRC: &str = include_str!("../../plugins/computer/init.lua");

const BAD_ACTION: &str =
    "error: action must be one of screenshot, mouse, keyboard, position, display, clipboard, batch";
const BATCH_ERROR_PREFIX: &str = "error: batch";
const BATCH_STEP_FAILURE: &str = "error: batch step 2: denied";
const BATCH_SCREENSHOT_CAPTION: &str = "saved screen.png (2048x2048, origin -1024,0), preview 1x1";
const DESKTOP_MOCKS: &str = r#"
local computer_log = {}
local function record(entry) computer_log[#computer_log + 1] = entry end
maki.computer.mouse = function(o)
  record("mouse:" .. o.action .. ":" .. tostring(o.x) .. ":" .. tostring(o.y))
  if o.x == 999 then return nil, "denied" end
  return {}
end
maki.computer.keyboard = function(o)
  record("key:" .. (o.key or o.text))
  return {}
end
maki.computer.position = function()
  return { x = table.concat(computer_log, "|"), y = 0 }
end
maki.computer.screenshot = function(opts)
  assert(opts.preview)
  local png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
  local image = assert(maki.image.decode(maki.base64.decode(png)))
  return { path = "screen.png", width = 2048, height = 2048, x = -1024, y = 0, image = image }
end
"#;
const DRAG_POINT_COUNT_ERROR: &str = "error: mouse drag needs 2 to 128 points";
const DRAG_INTEGER_ERROR: &str = "error: mouse drag points need integer x and y";
const DRAG_TOP_LEVEL_ERROR: &str = "error: mouse drag takes points, not x/y";
const CLIPBOARD_TEXT: &str = "maki-e2e-clipboard-round-trip";

fn load_computer_host() -> (Arc<ToolRegistry>, PluginHost) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("computer", COMPUTER_PLUGIN_SRC).unwrap();
    (reg, host)
}

fn execute(reg: &ToolRegistry, input: Value) -> Result<ToolOutput, String> {
    let entry = reg
        .get("computer")
        .unwrap_or_else(|| panic!("tool computer not registered"));
    let inv = entry.tool.parse(&input).expect("parse failed");
    let ctx = stub_ctx(&AgentMode::Build);
    runtime().block_on(async { inv.execute(&ctx).await }).output
}

fn exec(reg: &ToolRegistry, input: Value) -> String {
    match execute(reg, input) {
        Ok(ToolOutput::Plain(s) | ToolOutput::Markdown(s)) => s.text,
        Ok(other) => panic!("unexpected output: {other:?}"),
        Err(e) => e,
    }
}

#[test_case("keyboard", true, true)]
#[test_case("clipboard", true, true)]
#[test_case("mouse", true, true)]
#[test_case("screenshot", true, false)]
#[test_case("keyboard", false, false)]
fn confirmation_preserves_action_scopes(action: &str, confirm: bool, expected: bool) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let mut options = Map::new();
    options.insert("confirm_input".into(), json!(confirm));
    host.load_source_with_opts("computer", COMPUTER_PLUGIN_SRC, options)
        .unwrap();
    let entry = reg.get("computer").unwrap();
    let invocation = entry.tool.parse(&json!({ "action": action })).unwrap();
    let scopes = runtime().block_on(invocation.permission_scopes()).unwrap();
    assert_eq!(scopes.scopes, [action]);
    assert_eq!(scopes.force_prompt, expected);
}

#[test]
fn screenshot_preview_reaches_the_model_with_desktop_coordinates() {
    const SCREENSHOT: &str = r#"
maki.computer.screenshot = function(opts)
  assert(opts.preview)
  local png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
  local image = assert(maki.image.decode(maki.base64.decode(png)))
  return { path = "screen.png", width = 2048, height = 2048, x = -1024, y = 0, image = image }
end
"#;
    const CAPTION: &str = "saved screen.png (2048x2048, origin -1024,0), preview 1x1";
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("computer", &format!("{SCREENSHOT}{COMPUTER_PLUGIN_SRC}"))
        .unwrap();
    let entry = reg.get("computer").unwrap();
    let inv = entry
        .tool
        .parse(&json!({ "action": "screenshot", "preview": true }))
        .unwrap();
    let ctx = stub_ctx(&AgentMode::Build);
    let result = runtime().block_on(inv.execute(&ctx)).output.unwrap();
    let ToolOutput::Image { text, .. } = result else {
        panic!("missing screenshot: {result:?}");
    };
    assert_eq!(text, CAPTION);
}

#[test]
fn computer_tool_is_registered() {
    let (reg, _host) = load_computer_host();
    assert!(reg.get("computer").is_some());
}

#[test]
fn computer_rejects_unknown_action() {
    let (reg, _host) = load_computer_host();
    let out = exec(&reg, json!({ "action": "teleport" }));
    assert_eq!(out, BAD_ACTION);
}

fn load_desktop_mocks() -> (Arc<ToolRegistry>, PluginHost) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("computer", &format!("{DESKTOP_MOCKS}{COMPUTER_PLUGIN_SRC}"))
        .unwrap();
    (reg, host)
}

fn recorded_steps(reg: &ToolRegistry) -> String {
    exec(reg, json!({ "action": "position" }))
        .strip_suffix(",0")
        .expect("position mock suffix")
        .to_string()
}

fn click(x: i64, y: i64) -> Value {
    json!({ "action": "mouse", "mouse_action": "click", "x": x, "y": y })
}

fn key(name: &str) -> Value {
    json!({ "action": "keyboard", "key": name })
}

fn batch(actions: Vec<Value>) -> Value {
    json!({ "action": "batch", "actions": actions })
}

fn clicks(count: i64) -> Vec<Value> {
    (0..count).map(|i| click(i, i)).collect()
}

#[test]
fn batch_runs_mouse_and_keyboard_steps_in_order() {
    let (reg, _host) = load_desktop_mocks();
    let out = exec(
        &reg,
        batch(vec![click(1, 2), key("enter"), click(3, 4), click(5, 6)]),
    );
    assert_eq!(out, "ok (4 steps)");
    assert_eq!(
        recorded_steps(&reg),
        "mouse:click:1:2|key:enter|mouse:click:3:4|mouse:click:5:6"
    );
}

#[test]
fn batch_keyboard_text_and_key_steps_run_in_order() {
    let (reg, _host) = load_desktop_mocks();
    let out = exec(
        &reg,
        batch(vec![
            key("ctrl+c"),
            json!({ "action": "keyboard", "text": "hi" }),
        ]),
    );
    assert_eq!(out, "ok (2 steps)");
    assert_eq!(recorded_steps(&reg), "key:ctrl+c|key:hi");
}

#[test]
fn batch_final_screenshot_returns_preview_image() {
    let (reg, _host) = load_desktop_mocks();
    let out = execute(
        &reg,
        batch(vec![
            click(1, 2),
            json!({ "action": "screenshot", "preview": true }),
        ]),
    )
    .unwrap();
    let ToolOutput::Image { text, .. } = out else {
        panic!("missing screenshot: {out:?}");
    };
    assert_eq!(text, BATCH_SCREENSHOT_CAPTION);
    assert_eq!(recorded_steps(&reg), "mouse:click:1:2");
}

#[test]
fn batch_stops_at_first_failing_step() {
    let (reg, _host) = load_desktop_mocks();
    let out = exec(&reg, batch(vec![click(1, 2), click(999, 0), key("enter")]));
    assert_eq!(out, BATCH_STEP_FAILURE);
    assert_eq!(recorded_steps(&reg), "mouse:click:1:2|mouse:click:999:0");
}

#[test]
fn batch_accepts_exactly_thirty_two_steps() {
    let (reg, _host) = load_desktop_mocks();
    assert_eq!(exec(&reg, batch(clicks(32))), "ok (32 steps)");
}

#[test_case(json!({ "action": "batch" }) ; "missing_actions")]
#[test_case(batch(vec![]) ; "empty_actions")]
#[test_case(batch(clicks(33)) ; "over_max_actions")]
#[test_case(batch(vec![batch(clicks(1))]) ; "nested_batch")]
#[test_case(batch(vec![json!({ "action": "position" })]) ; "position_step")]
#[test_case(batch(vec![json!({ "action": "clipboard", "text": "x" })]) ; "clipboard_step")]
#[test_case(batch(vec![click(1, 2), json!({ "action": "teleport" })]) ; "unknown_step")]
#[test_case(batch(vec![json!({ "action": "screenshot" }), click(1, 2)]) ; "screenshot_not_last")]
fn invalid_batches_fail_without_executing(input: Value) {
    let (reg, _host) = load_desktop_mocks();
    let out = exec(&reg, input);
    assert!(out.starts_with(BATCH_ERROR_PREFIX), "{out}");
    assert_eq!(recorded_steps(&reg), "");
}

#[test_case(vec![click(1, 2), click(3, 4)], false, &["mouse"], false ; "mouse_without_confirm")]
#[test_case(vec![click(1, 2), key("enter")], true, &["mouse", "keyboard"], true ; "sensitive_with_confirm")]
#[test_case(vec![click(1, 2), json!({ "action": "screenshot" })], true, &["mouse", "screenshot"], true ; "screenshot_keeps_order")]
#[test_case(vec![key("enter"), json!({ "action": "screenshot" })], false, &["keyboard", "screenshot"], false ; "no_confirm_no_prompt")]
fn batch_scopes_are_unique_in_first_seen_order(
    actions: Vec<Value>,
    confirm: bool,
    expected_scopes: &[&str],
    expected_force: bool,
) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    let mut options = Map::new();
    options.insert("confirm_input".into(), json!(confirm));
    host.load_source_with_opts("computer", COMPUTER_PLUGIN_SRC, options)
        .unwrap();
    let entry = reg.get("computer").unwrap();
    let invocation = entry.tool.parse(&batch(actions)).unwrap();
    let scopes = runtime().block_on(invocation.permission_scopes()).unwrap();
    assert_eq!(scopes.scopes, expected_scopes);
    assert_eq!(scopes.force_prompt, expected_force);
}

fn drag_points(count: i64) -> Value {
    Value::Array((0..count).map(|i| json!({ "x": i, "y": i })).collect())
}

#[test_case(json!(null), DRAG_POINT_COUNT_ERROR ; "missing_points")]
#[test_case(drag_points(1), DRAG_POINT_COUNT_ERROR ; "single_point")]
#[test_case(drag_points(129), DRAG_POINT_COUNT_ERROR ; "over_max_points")]
#[test_case(json!([{ "x": 2147483648_i64, "y": 2 }, { "x": 3, "y": 4 }]), DRAG_INTEGER_ERROR ; "coordinate_overflow")]
#[test_case(json!([{ "x": 1 }, { "x": 3, "y": 4 }]), DRAG_INTEGER_ERROR ; "missing_coordinate")]
fn invalid_drag_points_fail_without_desktop(points: Value, expected: &str) {
    let (reg, _host) = load_computer_host();
    let out = exec(
        &reg,
        json!({ "action": "mouse", "mouse_action": "drag", "points": points }),
    );
    assert_eq!(out, expected);
}

#[test]
fn drag_rejects_top_level_coordinates() {
    let (reg, _host) = load_computer_host();
    let out = exec(
        &reg,
        json!({
            "action": "mouse",
            "mouse_action": "drag",
            "x": 1,
            "y": 2,
            "points": drag_points(2),
        }),
    );
    assert_eq!(out, DRAG_TOP_LEVEL_ERROR);
}

#[test]
#[ignore = "needs a live desktop; moves the real cursor to its current spot"]
fn computer_position_display_and_mouse_move_work() {
    let (reg, _host) = load_computer_host();

    let out = exec(&reg, json!({ "action": "position" }));
    let (x, y) = out
        .split_once(',')
        .unwrap_or_else(|| panic!("position output: {out}"));
    let x: i64 = x.parse().expect("x coordinate");
    let y: i64 = y.parse().expect("y coordinate");

    let out = exec(&reg, json!({ "action": "display" }));
    let (w, h) = out
        .split_once('x')
        .unwrap_or_else(|| panic!("display output: {out}"));
    assert!(
        w.parse::<u32>().expect("width") > 0 && h.parse::<u32>().expect("height") > 0,
        "display output: {out}"
    );

    let out = exec(
        &reg,
        json!({ "action": "mouse", "mouse_action": "move", "x": x, "y": y }),
    );
    assert_eq!(out, "ok", "moving to the current position must not fail");
}

#[test]
#[ignore = "needs a live display with a clipboard manager"]
fn computer_clipboard_text_round_trips() {
    let (reg, _host) = load_computer_host();
    let out = exec(
        &reg,
        json!({ "action": "clipboard", "text": CLIPBOARD_TEXT }),
    );
    assert_eq!(out, "clipboard set");
    let out = exec(&reg, json!({ "action": "clipboard", "get": true }));
    assert_eq!(out, CLIPBOARD_TEXT);
}

#[test]
#[ignore = "environment-dependent: passes on bare X11/Xvfb, reports a clean error under mutter"]
fn computer_screenshot_captures_or_reports_cleanly() {
    let (reg, _host) = load_computer_host();
    let dir = tempdir().unwrap();
    let path = dir.path().join("screen.png");
    let out = exec(
        &reg,
        json!({ "action": "screenshot", "path": path.to_string_lossy() }),
    );
    if out.starts_with("saved ") {
        let (width, height) = image::image_dimensions(&path).unwrap();
        assert!(width > 0 && height > 0);
        assert!(out.contains(&format!("{width}x{height}")));
        #[cfg(target_os = "macos")]
        assert_eq!(
            exec(&reg, json!({ "action": "display" })),
            format!("{width}x{height}")
        );
    } else {
        assert!(
            cfg!(not(any(windows, target_os = "macos"))) && out.starts_with("error: "),
            "{out}"
        );
        assert!(!path.exists(), "a failed capture must not write a file");
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an isolated Wayland portal test session; sends a drag and Ctrl+C"]
fn wayland_portal_input() {
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_some());
    let (reg, _host) = load_computer_host();
    let dir = tempdir().unwrap();
    let path = dir.path().join("desktop.png");
    let out = exec(&reg, json!({"action":"screenshot", "path":path}));
    assert!(out.starts_with("saved "), "{out}");
    let (w, h) = image::image_dimensions(&path).unwrap();
    assert_eq!(exec(&reg, json!({"action":"display"})), format!("{w}x{h}"));
    assert_eq!(
        exec(
            &reg,
            json!({"action":"mouse", "mouse_action":"drag", "points":[{"x":10,"y":20},{"x":30,"y":40}]})
        ),
        "ok"
    );
    assert_eq!(
        exec(&reg, json!({"action":"keyboard", "key":"ctrl+c"})),
        "ok"
    );
}
