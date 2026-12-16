//! Keyboard, mouse, screenshot, and clipboard control for the desktop.
//!
//! Input uses enigo on X11 and arboard for the clipboard. Windows captures the
//! virtual desktop through GDI. macOS captures the main display. Wayland uses
//! the RemoteDesktop portal or virtual pointer/keyboard protocols.

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use maki_lua_macro::{lua_fn, lua_table};
use mlua::{Lua, Result as LuaResult, Table};

#[cfg(not(windows))]
use enigo::Coordinate;
use enigo::{Axis, Button, Direction, Enigo, Key, Keyboard, Mouse, Settings};
#[cfg(not(any(windows, target_os = "macos")))]
use image::Rgba;
use image::{DynamicImage, RgbaImage};
use tokio::task::spawn_blocking;

use crate::api::image::LuaImage;
use crate::api::util::convert::TableExt;
use crate::api::util::pair::{Pair, pair, try_pair};
use crate::plugin_permissions::PluginPermissions;

#[cfg(target_os = "linux")]
#[path = "computer_wayland.rs"]
mod wayland;
#[cfg(target_os = "linux")]
use wayland::{Input, Screen};

#[cfg(windows)]
#[path = "computer_windows.rs"]
mod windows;
#[cfg(windows)]
use windows::capture_screen;

const SCREENSHOTS_DIR: &str = "screenshots";
const NO_DISPLAY: &str = "cannot reach an interactive desktop";
const KEY_UNKNOWN: &str = "unknown key; use names like enter, escape, tab, up, ctrl+c, cmd+v, f1";
const MOUSE_ACTION_REQUIRED: &str = "action must be move, click, press, release, scroll, or drag";
const MOUSE_BUTTON_UNKNOWN: &str = "button must be left, right, or middle";
const MOUSE_AXIS_UNKNOWN: &str = "axis must be vertical or horizontal";
const MOUSE_COORDINATES_PAIR: &str = "x and y must be given together";
const MOVE_NEEDS_COORDINATES: &str = "move needs x and y";
const DRAG_COUNT: &str = "mouse drag needs 2 to 128 points";
const DRAG_COORDINATES: &str = "mouse drag points need integer x and y";
const DRAG_INTERVAL: Duration = Duration::from_millis(20);
const DEFAULT_SCROLL_AMOUNT: i32 = 3;
#[cfg(all(unix, not(target_os = "macos")))]
const PORTAL_TIMEOUT: Duration = Duration::from_secs(60);

fn enigo() -> Result<Enigo, String> {
    Enigo::new(&Settings::default()).map_err(|e| format!("{NO_DISPLAY}: {e}"))
}

fn parse_key(name: &str) -> Option<Key> {
    let key = match name {
        "return" | "enter" => Key::Return,
        "escape" | "esc" => Key::Escape,
        "tab" => Key::Tab,
        "backspace" => Key::Backspace,
        "space" => Key::Space,
        "delete" | "del" => Key::Delete,
        "up" => Key::UpArrow,
        "down" => Key::DownArrow,
        "left" => Key::LeftArrow,
        "right" => Key::RightArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "pgup" => Key::PageUp,
        "pagedown" | "pgdn" => Key::PageDown,
        "ctrl" | "control" => Key::Control,
        "shift" => Key::Shift,
        "alt" | "option" => Key::Alt,
        "meta" | "super" | "cmd" | "command" | "win" => Key::Meta,
        "capslock" => Key::CapsLock,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        _ => return None,
    };
    Some(key)
}

fn parse_combo(input: &str) -> Result<Vec<Key>, &'static str> {
    let input = input.to_ascii_lowercase();
    let mut parts = input.split('+').map(str::trim).peekable();
    let mut keys = Vec::new();
    while let Some(part) = parts.next() {
        let key = match part.as_bytes() {
            [c] if parts.peek().is_none() && c.is_ascii_alphanumeric() => {
                Key::Unicode(char::from(*c))
            }
            _ => parse_key(part).ok_or(KEY_UNKNOWN)?,
        };
        keys.push(key);
    }
    Ok(keys)
}

#[cfg(target_os = "macos")]
fn shortcut_key(key: Key) -> Key {
    use core_graphics::event::KeyCode;
    let Key::Unicode(c) = key else {
        return key;
    };
    let code = match c {
        'a' => KeyCode::ANSI_A,
        'b' => KeyCode::ANSI_B,
        'c' => KeyCode::ANSI_C,
        'd' => KeyCode::ANSI_D,
        'e' => KeyCode::ANSI_E,
        'f' => KeyCode::ANSI_F,
        'g' => KeyCode::ANSI_G,
        'h' => KeyCode::ANSI_H,
        'i' => KeyCode::ANSI_I,
        'j' => KeyCode::ANSI_J,
        'k' => KeyCode::ANSI_K,
        'l' => KeyCode::ANSI_L,
        'm' => KeyCode::ANSI_M,
        'n' => KeyCode::ANSI_N,
        'o' => KeyCode::ANSI_O,
        'p' => KeyCode::ANSI_P,
        'q' => KeyCode::ANSI_Q,
        'r' => KeyCode::ANSI_R,
        's' => KeyCode::ANSI_S,
        't' => KeyCode::ANSI_T,
        'u' => KeyCode::ANSI_U,
        'v' => KeyCode::ANSI_V,
        'w' => KeyCode::ANSI_W,
        'x' => KeyCode::ANSI_X,
        'y' => KeyCode::ANSI_Y,
        'z' => KeyCode::ANSI_Z,
        '0' => KeyCode::ANSI_0,
        '1' => KeyCode::ANSI_1,
        '2' => KeyCode::ANSI_2,
        '3' => KeyCode::ANSI_3,
        '4' => KeyCode::ANSI_4,
        '5' => KeyCode::ANSI_5,
        '6' => KeyCode::ANSI_6,
        '7' => KeyCode::ANSI_7,
        '8' => KeyCode::ANSI_8,
        '9' => KeyCode::ANSI_9,
        _ => return key,
    };
    Key::Other(u32::from(code))
}

fn parse_button(name: Option<&str>) -> Option<Button> {
    match name {
        None | Some("left") => Some(Button::Left),
        Some("right") => Some(Button::Right),
        Some("middle") => Some(Button::Middle),
        Some(_) => None,
    }
}

#[derive(Debug, PartialEq)]
enum MouseStep {
    Move(i32, i32),
    Button(Button, Direction),
    Scroll(i32, Axis),
}

fn mouse_request(
    action: Option<&str>,
    x: Option<i32>,
    y: Option<i32>,
    button: Option<&str>,
    amount: Option<i32>,
    axis: Option<&str>,
) -> Result<impl Iterator<Item = MouseStep>, &'static str> {
    let Some(action) = action else {
        return Err(MOUSE_ACTION_REQUIRED);
    };
    let position = match (x, y) {
        (Some(x), Some(y)) => Some(MouseStep::Move(x, y)),
        (None, None) => None,
        _ => return Err(MOUSE_COORDINATES_PAIR),
    };
    let button = parse_button(button).ok_or(MOUSE_BUTTON_UNKNOWN)?;
    let axis = match axis {
        None | Some("vertical") => Axis::Vertical,
        Some("horizontal") => Axis::Horizontal,
        _ => return Err(MOUSE_AXIS_UNKNOWN),
    };
    let step = match action {
        "move" if position.is_none() => return Err(MOVE_NEEDS_COORDINATES),
        "move" => None,
        "click" => Some(MouseStep::Button(button, Direction::Click)),
        "press" => Some(MouseStep::Button(button, Direction::Press)),
        "release" => Some(MouseStep::Button(button, Direction::Release)),
        "scroll" => Some(MouseStep::Scroll(
            amount.unwrap_or(DEFAULT_SCROLL_AMOUNT),
            axis,
        )),
        _ => return Err(MOUSE_ACTION_REQUIRED),
    };
    Ok(position.into_iter().chain(step))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn grab<C>(
    conn: &C,
    drawable: u32,
    width: u16,
    height: u16,
) -> Result<x11rb::protocol::xproto::GetImageReply, String>
where
    C: x11rb::connection::Connection + x11rb::protocol::xproto::ConnectionExt,
{
    use x11rb::protocol::xproto::ImageFormat;
    conn.get_image(
        ImageFormat::Z_PIXMAP,
        drawable,
        0,
        0,
        width,
        height,
        0xFFFF_FFFF,
    )
    .map_err(|e| e.to_string())?
    .reply()
    .map_err(|e| e.to_string())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn capture_screen() -> Result<(RgbaImage, i32, i32), String> {
    use x11rb::connection::Connection;

    let (conn, idx) = x11rb::connect(None).map_err(|_| NO_DISPLAY.to_owned())?;
    let root = &conn.setup().roots[idx];
    let width = root.width_in_pixels;
    let height = root.height_in_pixels;
    let reply = match grab(&conn, root.root, width, height) {
        Ok(reply) => reply,
        // Compositors redirect the root and reject GetImage on it; the
        // composite overlay window holds the composited screen.
        Err(_) => {
            let overlay = x11rb::protocol::composite::get_overlay_window(&conn, root.root)
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?
                .overlay_win;
            grab(&conn, overlay, width, height)?
        }
    };
    if reply.depth != 24 {
        return Err(format!("unsupported X11 screen depth {}", reply.depth));
    }
    let img = RgbaImage::from_fn(u32::from(width), u32::from(height), |x, y| {
        let i = (y as usize * usize::from(width) + x as usize) * 4;
        let b = reply.data.get(i).copied().unwrap_or(0);
        let g = reply.data.get(i + 1).copied().unwrap_or(0);
        let r = reply.data.get(i + 2).copied().unwrap_or(0);
        Rgba([r, g, b, 255])
    });
    Ok((img, 0, 0))
}

#[cfg(target_os = "macos")]
fn capture_screen() -> Result<(RgbaImage, i32, i32), String> {
    use core_graphics::display::CGDisplay;
    use image::imageops::FilterType;
    use std::process::Command;

    const CAPTURE_ERROR: &str =
        "macOS screenshot failed; check Screen Recording permission for the app running maki";
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let path = dir.path().join("screen.png");
    let output = Command::new("/usr/sbin/screencapture")
        .args(["-x", "-m", "-t", "png"])
        .arg(&path)
        .output()
        .map_err(|e| format!("{CAPTURE_ERROR}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{CAPTURE_ERROR}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let image = image::open(path).map_err(|e| format!("{CAPTURE_ERROR}: {e}"))?;
    let size = CGDisplay::main().bounds().size;
    let (width, height) = (size.width as u32, size.height as u32);
    if width == 0 || height == 0 {
        return Err(NO_DISPLAY.to_owned());
    }
    let image = if (image.width(), image.height()) == (width, height) {
        image
    } else {
        image.resize_exact(width, height, FilterType::Triangle)
    };
    Ok((image.into_rgba8(), 0, 0))
}

async fn desktop_capture() -> Result<(RgbaImage, i32, i32), String> {
    #[cfg(target_os = "linux")]
    if wayland::active() {
        return Ok((wayland::screenshot().await?, 0, 0));
    }
    let capture = spawn_blocking(capture_screen)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(not(any(windows, target_os = "macos")))]
    if capture.is_err() {
        return Ok((portal_screenshot().await?, 0, 0));
    }
    capture
}

fn default_screenshot_path() -> Result<PathBuf, String> {
    let dir = maki_storage::paths::state_dir()
        .map_err(|e| e.to_string())?
        .join(SCREENSHOTS_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    Ok(dir.join(format!("maki-{stamp}.png")))
}

fn save_png(img: &RgbaImage, path: &Path) -> Result<(), String> {
    let mut file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    img.write_to(&mut file, image::ImageFormat::Png)
        .map_err(|e| e.to_string())
}

fn rgba_to_image(width: usize, height: usize, bytes: &[u8]) -> Option<RgbaImage> {
    let len = width.checked_mul(height)?.checked_mul(4)?;
    RgbaImage::from_raw(width as u32, height as u32, bytes.get(..len)?.to_vec())
}

/// Capture a PNG in mouse coordinates: Windows virtual desktop, macOS main display, X11 root, or Unix portal.
///
/// @param opts table Options. Fields:
///   - path (string): file to write. Default: a timestamped file under the
///     maki state dir. Set `preview = true` to include a scaled `image` in the result.
/// @return (table, string?) Pair: `{ path, width, height, x, y, image? }` or `(nil, err)`. Scale preview coordinates to full size, then add the x/y origin for mouse input.
#[lua_fn(guard = Run, name = "screenshot")]
async fn computer_screenshot(lua: Lua, opts: Table) -> LuaResult<Pair<Table>> {
    let target = match opts.opt::<String>("path")? {
        Some(path) => PathBuf::from(path),
        None => try_pair!(default_screenshot_path()),
    };
    let preview = opts.opt_bool("preview").unwrap_or(false);
    let (image, x, y) = try_pair!(desktop_capture().await);
    let (width, height) = image.dimensions();
    let path = target.to_string_lossy().into_owned();
    let thumbnail = try_pair!(
        spawn_blocking(move || {
            save_png(&image, &target)?;
            preview
                .then(|| LuaImage::screen_preview(DynamicImage::ImageRgba8(image)))
                .transpose()
        })
        .await
        .map_err(mlua::Error::external)?
    );
    #[cfg(target_os = "linux")]
    if wayland::active() {
        lua.set_app_data(Screen(width, height));
    }
    let tbl = lua.create_table()?;
    tbl.set("path", path)?;
    tbl.set("width", width)?;
    tbl.set("height", height)?;
    tbl.set("x", x)?;
    tbl.set("y", y)?;
    tbl.set("image", thumbnail)?;
    Ok((Some(tbl), None))
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn portal_screenshot() -> Result<RgbaImage, String> {
    use ashpd::desktop::screenshot::Screenshot;
    let request = async {
        let shot = Screenshot::request()
            .interactive(false)
            .send()
            .await
            .map_err(|e| format!("desktop portal screenshot failed: {e}"))?
            .response()
            .map_err(|e| format!("portal screenshot failed: {e}"))?;
        Ok::<_, String>(shot)
    };
    let shot = match tokio::time::timeout(PORTAL_TIMEOUT, request).await {
        Ok(res) => res?,
        Err(_) => {
            return Err(format!(
                "desktop portal screenshot timed out after {}s",
                PORTAL_TIMEOUT.as_secs()
            ));
        }
    };
    let source = shot
        .uri()
        .to_file_path()
        .map_err(|_| "portal screenshot is not a local file".to_owned())?;
    spawn_blocking(move || image::open(source).map(DynamicImage::into_rgba8))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[cfg(not(any(unix, windows)))]
async fn portal_screenshot() -> Result<RgbaImage, String> {
    Err(format!(
        "no X11 capture ({NO_DISPLAY}); no portal fallback on this platform"
    ))
}

fn drag_points(opts: &Table) -> Result<Vec<(i32, i32)>, &'static str> {
    if opts.contains_key("x").unwrap_or(false) || opts.contains_key("y").unwrap_or(false) {
        return Err("mouse drag takes points, not x/y");
    }
    let points = opts.get::<Table>("points").map_err(|_| DRAG_COUNT)?;
    let count = points.raw_len();
    if !(2..=128).contains(&count) {
        return Err(DRAG_COUNT);
    }
    (1..=count)
        .map(|i| {
            let point = points.raw_get::<Table>(i).map_err(|_| DRAG_COORDINATES)?;
            let coord = |key: &str| {
                let n = point.get::<f64>(key).map_err(|_| DRAG_COORDINATES)?;
                let value = n as i32;
                if f64::from(value) != n {
                    return Err(DRAG_COORDINATES);
                }
                Ok(value)
            };
            Ok((coord("x")?, coord("y")?))
        })
        .collect()
}

fn drag(
    points: &[(i32, i32)],
    button: Button,
    mut send: impl FnMut(MouseStep) -> Result<(), String>,
) -> Result<(), String> {
    let (&(x, y), rest) = points.split_first().ok_or(DRAG_COUNT)?;
    send(MouseStep::Move(x, y))?;
    send(MouseStep::Button(button, Direction::Press))?;
    let moved = rest
        .iter()
        .try_for_each(|&(x, y)| send(MouseStep::Move(x, y)));
    moved.and(send(MouseStep::Button(button, Direction::Release)))
}

fn mouse_step(device: &mut Enigo, step: MouseStep) -> Result<(), String> {
    match step {
        #[cfg(windows)]
        MouseStep::Move(x, y) => return windows::move_pointer(x, y),
        #[cfg(not(windows))]
        MouseStep::Move(x, y) => device.move_mouse(x, y, Coordinate::Abs),
        MouseStep::Button(button, direction) => device.button(button, direction),
        MouseStep::Scroll(amount, axis) => device.scroll(amount, axis),
    }
    .map_err(|e| e.to_string())
}

/// Move, click, press, release, scroll, or drag the mouse.
///
/// @param opts table Options. Fields:
///   - action (string): move | click | press | release | scroll | drag. Required.
///   - points (array): for drag, 2 to 128 absolute `{x,y}` points instead of x and y. Press at the first point and release at the last.
///   - x (integer), y (integer): absolute target before the action. Required for move, optional together otherwise.
///   - button (string): left | right | middle. Default left.
///   - amount (integer): scroll clicks. Default 3.
///   - axis (string): vertical | horizontal. Default vertical.
/// @return (boolean, string?) `(true, nil)` on success, `(nil, err)`.
#[lua_fn(guard = Run, name = "mouse")]
async fn computer_mouse(_lua: Lua, opts: Table) -> LuaResult<Pair<bool>> {
    let action: Option<String> = opts.opt("action")?;
    let button: Option<String> = opts.opt("button")?;
    let axis: Option<String> = opts.opt("axis")?;
    if action.as_deref() == Some("drag") {
        let points = try_pair!(drag_points(&opts));
        let button = try_pair!(parse_button(button.as_deref()).ok_or(MOUSE_BUTTON_UNKNOWN));
        #[cfg(target_os = "linux")]
        if wayland::active() {
            return Ok(pair(
                wayland::send(&_lua, Input::Drag(points, button)).await,
            ));
        }
        let result = spawn_blocking(move || {
            #[cfg(windows)]
            let _dpi = windows::desktop_dpi()?;
            let mut device = enigo()?;
            drag(&points, button, |step| {
                mouse_step(&mut device, step)?;
                thread::sleep(DRAG_INTERVAL);
                Ok(())
            })
        })
        .await
        .map_err(mlua::Error::external)?;
        return Ok(pair(result.map(|()| true)));
    }
    let mut steps = try_pair!(mouse_request(
        action.as_deref(),
        opts.opt("x")?,
        opts.opt("y")?,
        button.as_deref(),
        opts.opt("amount")?,
        axis.as_deref(),
    ));
    #[cfg(target_os = "linux")]
    if wayland::active() {
        return Ok(pair(
            wayland::send(&_lua, Input::Mouse(steps.collect())).await,
        ));
    }
    #[cfg(windows)]
    let _dpi = try_pair!(windows::desktop_dpi());
    let mut device = try_pair!(enigo());
    let result = steps.try_for_each(|step| mouse_step(&mut device, step));
    Ok(pair(result.map(|()| true)))
}

/// Type text, or press a key / key combo (e.g. "ctrl+c").
///
/// @param opts table Options. Fields:
///   - text (string): literal text to type.
///   - key (string): key name, optionally a "+"-joined combo like ctrl+shift+s.
/// @return (boolean, string?) `(true, nil)` on success, `(nil, err)`.
#[lua_fn(guard = Run, name = "keyboard")]
async fn computer_keyboard(_lua: Lua, opts: Table) -> LuaResult<Pair<bool>> {
    let text: Option<String> = opts.opt("text")?;
    let key: Option<String> = opts.opt("key")?;
    if let Some(text) = text {
        #[cfg(target_os = "linux")]
        if wayland::active() {
            return Ok(pair(wayland::send(&_lua, Input::Text(text)).await));
        }
        return match try_pair!(enigo()).text(&text) {
            Ok(()) => Ok((Some(true), None)),
            Err(e) => Ok((None, Some(e.to_string()))),
        };
    }
    let Some(key) = key else {
        return Ok((None, Some("text or key is required".to_owned())));
    };
    let mut keys = try_pair!(parse_combo(&key));
    #[cfg(target_os = "linux")]
    if wayland::active() {
        return Ok(pair(wayland::send(&_lua, Input::Combo(keys)).await));
    }
    let mut enigo = try_pair!(enigo());
    let main = try_pair!(keys.pop().ok_or(KEY_UNKNOWN));
    #[cfg(target_os = "macos")]
    let main = shortcut_key(main);
    let mut held = 0;
    let mut result = keys
        .iter()
        .try_for_each(|&key| {
            enigo.key(key, Direction::Press)?;
            held += 1;
            Ok(())
        })
        .and_then(|()| enigo.key(main, Direction::Click));
    for &key in keys[..held].iter().rev() {
        result = result.and(enigo.key(key, Direction::Release));
    }
    Ok(pair(result.map(|()| true)))
}

/// Report the mouse pointer position.
///
/// @param _opts table Unused.
/// @return (table, string?) Pair: `{ x, y }` on success, `(nil, err)`.
#[lua_fn(guard = Run, name = "position")]
fn computer_position(lua: &Lua, _opts: Table) -> LuaResult<Pair<Table>> {
    #[cfg(target_os = "linux")]
    if wayland::active() {
        return Ok((None, Some("Wayland does not expose global pointer position; use absolute screenshot coordinates".into())));
    }
    #[cfg(windows)]
    let _dpi = try_pair!(windows::desktop_dpi());
    let enigo = match enigo() {
        Ok(e) => e,
        Err(e) => return Ok((None, Some(e))),
    };
    match enigo.location() {
        Ok((x, y)) => {
            let tbl = lua.create_table()?;
            tbl.set("x", x)?;
            tbl.set("y", y)?;
            Ok((Some(tbl), None))
        }
        Err(e) => Ok((None, Some(e.to_string()))),
    }
}

/// Report the main display size.
///
/// @param _opts table Unused.
/// @return (table, string?) Pair: `{ width, height }` on success, `(nil, err)`.
#[lua_fn(guard = Run, name = "display")]
async fn computer_display(lua: Lua, _opts: Table) -> LuaResult<Pair<Table>> {
    #[cfg(target_os = "linux")]
    if wayland::active() {
        let Screen(width, height) = match Screen::current(&lua) {
            Some(screen) => screen,
            None => {
                let (w, h) = try_pair!(wayland::screenshot().await).dimensions();
                lua.set_app_data(Screen(w, h));
                Screen(w, h)
            }
        };
        let tbl = lua.create_table()?;
        tbl.set("width", width)?;
        tbl.set("height", height)?;
        return Ok((Some(tbl), None));
    }
    #[cfg(windows)]
    let _dpi = try_pair!(windows::desktop_dpi());
    let enigo = match enigo() {
        Ok(e) => e,
        Err(e) => return Ok((None, Some(e))),
    };
    match enigo.main_display() {
        Ok((width, height)) => {
            let tbl = lua.create_table()?;
            tbl.set("width", width)?;
            tbl.set("height", height)?;
            Ok((Some(tbl), None))
        }
        Err(e) => Ok((None, Some(e.to_string()))),
    }
}

static CLIPBOARD: std::sync::OnceLock<std::sync::Mutex<Result<arboard::Clipboard, ()>>> =
    std::sync::OnceLock::new();

fn clipboard<R>(f: impl FnOnce(&mut arboard::Clipboard) -> R) -> Result<R, String> {
    let cell =
        CLIPBOARD.get_or_init(|| std::sync::Mutex::new(arboard::Clipboard::new().map_err(|_| ())));
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    let clip = guard.as_mut().map_err(|_| NO_DISPLAY.to_owned())?;
    Ok(f(clip))
}

/// Read or write the system clipboard.
///
/// @param opts table Options. Fields:
///   - text (string): set the clipboard text to this.
///   - image_path (string): set the clipboard image from this PNG file.
///   - path (string): save the clipboard image to this file (get mode).
///   - get (boolean): request text (default) or, with path, an image.
/// @return (table, string?) Pair: `{ text }` or `{ path, width, height }` on
///   get, `(true, nil)` on set, `(nil, err)` on failure.
#[lua_fn(guard = Run, name = "clipboard")]
fn computer_clipboard(lua: &Lua, opts: Table) -> LuaResult<Pair<Table>> {
    let text: Option<String> = opts.opt("text")?;
    let image_path: Option<String> = opts.opt("image_path")?;
    let get_path: Option<String> = opts.opt("path")?;
    let get: bool = opts.opt_bool("get").unwrap_or(true);

    if let Some(text) = text {
        return match clipboard(|c| c.set_text(text)) {
            Ok(Ok(())) => {
                let tbl = lua.create_table()?;
                tbl.set("set", true)?;
                Ok((Some(tbl), None))
            }
            Ok(Err(e)) => Ok((None, Some(e.to_string()))),
            Err(e) => Ok((None, Some(e))),
        };
    }
    if let Some(image_path) = image_path {
        let loaded = match image::open(&image_path) {
            Ok(img) => img.to_rgba8(),
            Err(e) => return Ok((None, Some(e.to_string()))),
        };
        let (width, height) = loaded.dimensions();
        let data = arboard::ImageData {
            width: width as usize,
            height: height as usize,
            bytes: std::borrow::Cow::Owned(loaded.into_raw()),
        };
        return match clipboard(|c| c.set_image(data)) {
            Ok(Ok(())) => {
                let tbl = lua.create_table()?;
                tbl.set("set", true)?;
                Ok((Some(tbl), None))
            }
            Ok(Err(e)) => Ok((None, Some(e.to_string()))),
            Err(e) => Ok((None, Some(e))),
        };
    }
    if !get {
        return Ok((
            None,
            Some("text, image_path, or get is required".to_owned()),
        ));
    }
    match get_path {
        Some(path) => {
            let img = match clipboard(|c| c.get_image()) {
                Ok(Ok(img)) => img,
                Ok(Err(e)) => return Ok((None, Some(e.to_string()))),
                Err(e) => return Ok((None, Some(e))),
            };
            let Some(rgba) = rgba_to_image(img.width, img.height, &img.bytes) else {
                return Ok((
                    None,
                    Some("clipboard image has a truncated buffer".to_owned()),
                ));
            };
            let path = PathBuf::from(path);
            if let Err(e) = save_png(&rgba, &path) {
                return Ok((None, Some(e)));
            }
            let tbl = lua.create_table()?;
            tbl.set("path", path.to_string_lossy().into_owned())?;
            tbl.set("width", img.width)?;
            tbl.set("height", img.height)?;
            Ok((Some(tbl), None))
        }
        None => match clipboard(|c| c.get_text()) {
            Ok(Ok(text)) => {
                let tbl = lua.create_table()?;
                tbl.set("text", text)?;
                Ok((Some(tbl), None))
            }
            Ok(Err(e)) => Ok((None, Some(e.to_string()))),
            Err(e) => Ok((None, Some(e))),
        },
    }
}

lua_table! {
    /// Desktop control: `maki.computer.screenshot` captures the screen,
    /// `mouse`/`keyboard` drive pointer and keys, `position`/`display` report
    /// state, `clipboard` reads and writes the system clipboard. Requires an
    /// interactive desktop; calls fail cleanly when its backend is unavailable.
    "maki.computer" => pub(crate) fn create_computer_table(perms: &PluginPermissions), DOCS [
        computer_screenshot(perms),
        computer_mouse(perms),
        computer_keyboard(perms),
        computer_position(perms),
        computer_display(perms),
        computer_clipboard(perms),
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_SCROLL_AMOUNT, MOUSE_ACTION_REQUIRED, MOUSE_AXIS_UNKNOWN, MOUSE_BUTTON_UNKNOWN,
        MOUSE_COORDINATES_PAIR, MOVE_NEEDS_COORDINATES, MouseStep, drag, mouse_request,
        parse_button, parse_combo, parse_key, rgba_to_image,
    };
    use enigo::{Axis, Button, Direction, Key};
    use image::{Rgba, RgbaImage};
    use test_case::test_case;

    const RED: [u8; 4] = [255, 0, 0, 255];
    const MOVE_ERROR: &str = "motion failed";

    #[test_case("cmd+v", Key::Meta, 'v')]
    #[test_case("Meta + V", Key::Meta, 'v')]
    #[test_case("super+v", Key::Meta, 'v')]
    #[test_case("ctrl+c", Key::Control, 'c')]
    fn shortcuts(combo: &str, modifier: Key, letter: char) {
        assert_eq!(
            parse_combo(combo).unwrap(),
            [modifier, Key::Unicode(letter)]
        );
    }

    #[test_case(false; "complete_stroke")]
    #[test_case(true; "release_on_motion_error")]
    fn drag_holds_button_until_end(fail: bool) {
        let mut sent = Vec::new();
        let result = drag(&[(-5, 6), (1, 2), (3, 4)], Button::Left, |step| {
            let failed = fail && step == MouseStep::Move(1, 2);
            sent.push(step);
            if failed {
                Err(MOVE_ERROR.to_owned())
            } else {
                Ok(())
            }
        });
        let mut expected = vec![
            MouseStep::Move(-5, 6),
            MouseStep::Button(Button::Left, Direction::Press),
            MouseStep::Move(1, 2),
        ];
        if !fail {
            expected.push(MouseStep::Move(3, 4));
        }
        expected.push(MouseStep::Button(Button::Left, Direction::Release));
        assert_eq!(sent, expected);
        assert_eq!(result.err().as_deref(), fail.then_some(MOVE_ERROR));
    }

    #[test_case("enter" => Some(Key::Return); "enter")]
    #[test_case("esc" => Some(Key::Escape); "esc")]
    #[test_case("pgup" => Some(Key::PageUp); "pgup")]
    #[test_case("ctrl" => Some(Key::Control); "ctrl")]
    #[test_case("f12" => Some(Key::F12); "f12")]
    #[test_case("nosuchkey" => None; "unknown")]
    fn key_names(name: &str) -> Option<Key> {
        parse_key(name)
    }

    #[test_case(Some("right") => Some(Button::Right); "right")]
    #[test_case(Some("middle") => Some(Button::Middle); "middle")]
    #[test_case(None => Some(Button::Left); "default_left")]
    #[test_case(Some("bogus") => None; "unknown")]
    fn buttons(name: Option<&str>) -> Option<Button> {
        parse_button(name)
    }

    #[test_case(None, None, None, None, None => Some(MOUSE_ACTION_REQUIRED); "missing_action")]
    #[test_case(Some("wiggle"), None, None, None, None => Some(MOUSE_ACTION_REQUIRED); "unknown_action")]
    #[test_case(Some("click"), Some(1), None, None, None => Some(MOUSE_COORDINATES_PAIR); "lone_x")]
    #[test_case(Some("click"), None, Some(1), None, None => Some(MOUSE_COORDINATES_PAIR); "lone_y")]
    #[test_case(Some("move"), None, None, None, None => Some(MOVE_NEEDS_COORDINATES); "move_without_position")]
    #[test_case(Some("click"), None, None, Some("bogus"), None => Some(MOUSE_BUTTON_UNKNOWN); "unknown_button")]
    #[test_case(Some("scroll"), None, None, None, Some("diagonal") => Some(MOUSE_AXIS_UNKNOWN); "unknown_axis")]
    fn invalid_requests_are_rejected(
        action: Option<&str>,
        x: Option<i32>,
        y: Option<i32>,
        button: Option<&str>,
        axis: Option<&str>,
    ) -> Option<&'static str> {
        mouse_request(action, x, y, button, None, axis).err()
    }

    #[test_case("click", Some((-5, 6)), vec![MouseStep::Move(-5, 6), MouseStep::Button(Button::Left, Direction::Click)]; "target_before_click")]
    #[test_case("click", None, vec![MouseStep::Button(Button::Left, Direction::Click)]; "current_pointer")]
    #[test_case("scroll", Some((4, 3)), vec![MouseStep::Move(4, 3), MouseStep::Scroll(DEFAULT_SCROLL_AMOUNT, Axis::Vertical)]; "target_before_scroll")]
    #[test_case("move", Some((7, 8)), vec![MouseStep::Move(7, 8)]; "move_only")]
    fn mouse_steps(action: &str, position: Option<(i32, i32)>, expected: Vec<MouseStep>) {
        let (x, y) = position.unzip();
        let steps = mouse_request(Some(action), x, y, None, None, None).unwrap();
        assert_eq!(steps.collect::<Vec<_>>(), expected);
    }

    #[test]
    fn rgba_to_image_keeps_the_channel_order() {
        let img = RgbaImage::from_pixel(1, 1, Rgba(RED));
        let back = rgba_to_image(1, 1, &img.into_raw()).expect("known pixel");
        assert_eq!(back.get_pixel(0, 0).0, RED);
    }

    #[test]
    fn rgba_to_image_rejects_short_buffers() {
        assert!(rgba_to_image(2, 2, &[0, 0, 0, 0]).is_none());
    }
}
