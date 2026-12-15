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
    "error: action must be one of screenshot, mouse, keyboard, position, display, clipboard";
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

fn exec(reg: &ToolRegistry, input: Value) -> String {
    let entry = reg
        .get("computer")
        .unwrap_or_else(|| panic!("tool computer not registered"));
    let inv = entry.tool.parse(&input).expect("parse failed");
    let ctx = stub_ctx(&AgentMode::Build);
    let res = runtime().block_on(async { inv.execute(&ctx).await }).output;
    match res {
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
