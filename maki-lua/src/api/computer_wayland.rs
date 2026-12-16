use std::env;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use ashpd::desktop::remote_desktop::{
    Axis as PortalAxis, DeviceType, KeyState, RemoteDesktop, SelectedDevices,
};
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use ashpd::desktop::{PersistMode, Session};
use enigo::{Axis, Button, Direction, Key};
use image::imageops::{self, FilterType};
use image::{Rgba, RgbaImage};
use mlua::Lua;
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use tokio::sync::{mpsc, oneshot};
use tokio::task::spawn_blocking;
use tokio::time::{sleep, timeout};
use wayland_client::protocol::{
    wl_buffer, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};
use xkeysym::Keysym;

use super::{DRAG_INTERVAL, MouseStep};

const CONSENT_TIMEOUT: Duration = Duration::from_secs(90);
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const NO_WLR_SCREENCOPY: &str = "Wayland compositor does not support wlr-screencopy";
const NO_OUTPUTS: &str = "Wayland compositor reported no active outputs";
const FRAME_FAILED: &str = "Wayland screencopy failed";
const FRAME_TIMEOUT: &str = "Wayland screenshot timed out";
const SCALE_TOLERANCE: f64 = 0.01;
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const BTN_MIDDLE: i32 = 0x112;
const SESSION_ENDED: &str = "Wayland remote desktop session ended; retry to request access";
const SELECT_ALL: &str = "Wayland needs all desktop monitors shared through the ScreenCast portal";
const VIRTUAL_INPUT_UNAVAILABLE: &str =
    "Wayland compositor exposes neither wlr-virtual-pointer nor virtual-keyboard";
const VIRTUAL_POINTER_UNAVAILABLE: &str = "Wayland compositor does not expose wlr-virtual-pointer";
const VIRTUAL_KEYBOARD_UNAVAILABLE: &str = "Wayland compositor does not expose virtual-keyboard";
const VIRTUAL_KEYBOARD_NEEDS_SEAT: &str = "Wayland virtual keyboard requires a wl_seat";
const KEY_UNSUPPORTED: &str = "key is not supported by the Wayland virtual keyboard";
const KEYMAP_FORMAT_XKB_V1: u32 = 1;
const XKB_KEYCODE_OFFSET: u32 = 8;
const ASCII_KEY_FIRST: u32 = 0x21;
const ASCII_KEY_LAST: u32 = 0x7e;
const ASCII_KEY_BASE: u32 = 128;
const ASCII_CASE_OFFSET: u32 = 0x20;
const SPARE_KEY_BASE: u32 = 223;
const SPARE_KEY_COUNT: usize = 25;
const MOD_SHIFT: u32 = 0x01;
const MOD_CONTROL: u32 = 0x04;
const MOD_ALT: u32 = 0x08;
const MOD_META: u32 = 0x40;
const SCROLL_STEP: f64 = 15.0;
const KEY_ESCAPE: u32 = 1;
const KEY_BACKSPACE: u32 = 14;
const KEY_TAB: u32 = 15;
const KEY_ENTER: u32 = 28;
const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_RIGHTSHIFT: u32 = 54;
const KEY_LEFTALT: u32 = 56;
const KEY_SPACE: u32 = 57;
const KEY_CAPSLOCK: u32 = 58;
const KEY_F11: u32 = 87;
const KEY_F12: u32 = 88;
const KEY_HOME: u32 = 102;
const KEY_UP: u32 = 103;
const KEY_PAGEUP: u32 = 104;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_END: u32 = 107;
const KEY_DOWN: u32 = 108;
const KEY_PAGEDOWN: u32 = 109;
const KEY_DELETE: u32 = 111;
const KEY_LEFTMETA: u32 = 125;
const FUNCTION_KEYS: [u32; 12] = [59, 60, 61, 62, 63, 64, 65, 66, 67, 68, KEY_F11, KEY_F12];
const NAMED_KEYS: &[(u32, &str)] = &[
    (KEY_ESCAPE, "Escape"),
    (KEY_BACKSPACE, "BackSpace"),
    (KEY_TAB, "Tab"),
    (KEY_ENTER, "Return"),
    (KEY_DELETE, "Delete"),
    (KEY_HOME, "Home"),
    (KEY_END, "End"),
    (KEY_PAGEUP, "Prior"),
    (KEY_PAGEDOWN, "Next"),
    (KEY_UP, "Up"),
    (KEY_DOWN, "Down"),
    (KEY_LEFT, "Left"),
    (KEY_RIGHT, "Right"),
    (KEY_SPACE, "space"),
    (KEY_CAPSLOCK, "Caps_Lock"),
];
const MODIFIER_KEYS: &[(u32, &str)] = &[
    (KEY_LEFTCTRL, "Control_L"),
    (KEY_LEFTSHIFT, "Shift_L"),
    (KEY_RIGHTSHIFT, "Shift_R"),
    (KEY_LEFTALT, "Alt_L"),
    (KEY_LEFTMETA, "Super_L"),
];
const MODIFIER_MAPS: &[(&str, &[u32])] = &[
    ("Shift", &[KEY_LEFTSHIFT, KEY_RIGHTSHIFT]),
    ("Lock", &[KEY_CAPSLOCK]),
    ("Control", &[KEY_LEFTCTRL]),
    ("Mod1", &[KEY_LEFTALT]),
    ("Mod4", &[KEY_LEFTMETA]),
];

pub(super) fn active() -> bool {
    env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty())
        || env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland"))
}

#[derive(Clone)]
pub(super) struct Screen(pub u32, pub u32);

impl Screen {
    pub(super) fn current(lua: &Lua) -> Option<Self> {
        lua.app_data_ref::<Self>().map(|screen| screen.clone())
    }
}

pub(super) enum Input {
    Mouse(Vec<MouseStep>),
    Drag(Vec<(i32, i32)>, Button),
    Combo(Vec<Key>),
    Text(String),
}

struct Request {
    input: Input,
    screen: Option<Screen>,
    reply: oneshot::Sender<Result<(), String>>,
}

pub(super) async fn send(lua: &Lua, input: Input) -> Result<bool, String> {
    let sender = lua
        .app_data_ref::<mpsc::Sender<Request>>()
        .map(|s| s.clone());
    let sender = sender.filter(|s| !s.is_closed()).unwrap_or_else(|| {
        let (sender, receiver) = mpsc::channel(1);
        lua.set_app_data(sender.clone());
        tokio::spawn(serve(receiver));
        sender
    });
    let (reply, result) = oneshot::channel();
    let request = Request {
        input,
        screen: Screen::current(lua),
        reply,
    };
    sender.send(request).await.map_err(|_| SESSION_ENDED)?;
    result.await.map_err(|_| SESSION_ENDED)??;
    Ok(true)
}

async fn serve(mut receiver: mpsc::Receiver<Request>) {
    let Some(mut request) = receiver.recv().await else {
        return;
    };
    let mut desktop = match Desktop::open().await {
        Ok(desktop) => desktop,
        Err(error) => {
            let _ = request.reply.send(Err(error));
            return;
        }
    };
    loop {
        if request.reply.is_closed() {
            break;
        }
        let result = tokio::select! {
            result = desktop.execute(request.input, request.screen) => result,
            () = request.reply.closed() => break,
        };
        let failed = result.is_err();
        if request.reply.send(result).is_err() || failed {
            break;
        }
        let Ok(Some(next)) = timeout(IDLE_TIMEOUT, receiver.recv()).await else {
            break;
        };
        request = next;
    }
    receiver.close();
    desktop.close().await;
}

struct Monitor {
    id: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

fn target(
    monitors: &[Monitor],
    screen: Option<&Screen>,
    x: i32,
    y: i32,
) -> Result<(u32, f64, f64), String> {
    let left = monitors.iter().map(|m| m.x).min().ok_or(SELECT_ALL)?;
    let top = monitors.iter().map(|m| m.y).min().ok_or(SELECT_ALL)?;
    let right = monitors
        .iter()
        .map(|m| m.x.saturating_add(m.width))
        .max()
        .ok_or(SELECT_ALL)?;
    let bottom = monitors
        .iter()
        .map(|m| m.y.saturating_add(m.height))
        .max()
        .ok_or(SELECT_ALL)?;
    let width = f64::from(right) - f64::from(left);
    let height = f64::from(bottom) - f64::from(top);
    let scale = if let Some(Screen(w, h)) = screen {
        let sx = width / f64::from(*w);
        let sy = height / f64::from(*h);
        if (sx - sy).abs() > sx.max(sy) * SCALE_TOLERANCE {
            return Err(SELECT_ALL.into());
        }
        (sx, sy)
    } else {
        (1.0, 1.0)
    };
    let x = f64::from(left) + f64::from(x) * scale.0;
    let y = f64::from(top) + f64::from(y) * scale.1;
    for m in monitors {
        let dx = x - f64::from(m.x);
        let dy = y - f64::from(m.y);
        if (0.0..f64::from(m.width)).contains(&dx) && (0.0..f64::from(m.height)).contains(&dy) {
            return Ok((m.id, dx, dy));
        }
    }
    Err("pointer outside shared Wayland monitors".into())
}

enum Desktop {
    Portal(PortalDesktop),
    Virtual(Box<VirtualDesktop>),
}

impl Desktop {
    async fn open() -> Result<Self, String> {
        match PortalDesktop::open().await {
            Ok(desktop) => Ok(Self::Portal(desktop)),
            Err(portal) => match VirtualDesktop::open() {
                Ok(desktop) => {
                    tracing::debug!(
                        %portal,
                        "Wayland RemoteDesktop portal unavailable; using virtual input protocols"
                    );
                    Ok(Self::Virtual(Box::new(desktop)))
                }
                Err(virtual_input) => Err(format!("{portal}; {virtual_input}")),
            },
        }
    }

    async fn execute(&mut self, input: Input, screen: Option<Screen>) -> Result<(), String> {
        match self {
            Self::Portal(desktop) => desktop.execute(input, screen).await,
            Self::Virtual(desktop) => desktop.execute(input, screen).await,
        }
    }

    async fn close(&mut self) {
        if let Self::Portal(desktop) = self {
            let _ = desktop.session.close().await;
        }
    }
}

struct PortalDesktop {
    portal: RemoteDesktop<'static>,
    session: Session<'static, RemoteDesktop<'static>>,
    monitors: Vec<Monitor>,
}

fn portal_error(e: ashpd::Error) -> String {
    format!(
        "Wayland RemoteDesktop portal failed: {e}; check desktop sharing permissions and portal backend support"
    )
}

impl PortalDesktop {
    async fn open() -> Result<Self, String> {
        let portal = RemoteDesktop::new().await.map_err(portal_error)?;
        let session = portal.create_session().await.map_err(portal_error)?;
        let mut desktop = Self {
            portal,
            session,
            monitors: Vec::new(),
        };
        let result = timeout(CONSENT_TIMEOUT, desktop.select())
            .await
            .map_err(|_| "Wayland desktop sharing request timed out".to_owned())
            .and_then(|result| result.map_err(portal_error))
            .and_then(|selection| desktop.configure(selection));
        if let Err(error) = result {
            let _ = desktop.session.close().await;
            return Err(error);
        }
        Ok(desktop)
    }

    async fn select(&self) -> ashpd::Result<SelectedDevices> {
        self.portal
            .select_devices(
                &self.session,
                DeviceType::Keyboard | DeviceType::Pointer,
                None,
                PersistMode::DoNot,
            )
            .await?
            .response()?;
        Screencast::new()
            .await?
            .select_sources(
                &self.session,
                CursorMode::Hidden,
                SourceType::Monitor.into(),
                true,
                None,
                PersistMode::DoNot,
            )
            .await?
            .response()?;
        self.portal.start(&self.session, None).await?.response()
    }

    fn configure(&mut self, selection: SelectedDevices) -> Result<(), String> {
        if !selection
            .devices()
            .contains(DeviceType::Keyboard | DeviceType::Pointer)
        {
            return Err("Wayland desktop sharing requires keyboard and pointer access".into());
        }
        let streams = selection
            .streams()
            .filter(|s| !s.is_empty())
            .ok_or(SELECT_ALL)?;
        for stream in streams {
            let (x, y) = match stream.position() {
                Some(pos) => pos,
                None if streams.len() == 1 => (0, 0),
                None => return Err(SELECT_ALL.into()),
            };
            let (width, height) = stream
                .size()
                .filter(|&(w, h)| w > 0 && h > 0)
                .ok_or(SELECT_ALL)?;
            self.monitors.push(Monitor {
                id: stream.pipe_wire_node_id(),
                x,
                y,
                width,
                height,
            });
        }
        Ok(())
    }

    async fn mouse(&self, step: MouseStep, screen: Option<&Screen>) -> Result<(), String> {
        match step {
            MouseStep::Move(x, y) => {
                let (id, x, y) = target(&self.monitors, screen, x, y)?;
                self.portal
                    .notify_pointer_motion_absolute(&self.session, id, x, y)
                    .await
                    .map_err(portal_error)
            }
            MouseStep::Button(button, direction) => {
                let code = match button {
                    Button::Left => BTN_LEFT,
                    Button::Right => BTN_RIGHT,
                    Button::Middle => BTN_MIDDLE,
                    _ => return Err(super::MOUSE_BUTTON_UNKNOWN.into()),
                };
                if direction != Direction::Release {
                    self.portal
                        .notify_pointer_button(&self.session, code, KeyState::Pressed)
                        .await
                        .map_err(portal_error)?;
                }
                if direction != Direction::Press {
                    self.portal
                        .notify_pointer_button(&self.session, code, KeyState::Released)
                        .await
                        .map_err(portal_error)?;
                }
                Ok(())
            }
            MouseStep::Scroll(amount, axis) => {
                let axis = match axis {
                    Axis::Vertical => PortalAxis::Vertical,
                    Axis::Horizontal => PortalAxis::Horizontal,
                };
                self.portal
                    .notify_pointer_axis_discrete(&self.session, axis, amount)
                    .await
                    .map_err(portal_error)
            }
        }
    }

    async fn key(&self, key: Key, state: KeyState) -> Result<(), String> {
        self.portal
            .notify_keyboard_keysym(&self.session, Keysym::from(key).raw() as i32, state)
            .await
            .map_err(portal_error)
    }

    async fn execute(&self, input: Input, screen: Option<Screen>) -> Result<(), String> {
        let screen = screen.as_ref();
        match input {
            Input::Mouse(steps) => {
                for step in steps {
                    self.mouse(step, screen).await?;
                }
            }
            Input::Drag(points, button) => {
                for &(x, y) in &points {
                    target(&self.monitors, screen, x, y)?;
                }
                let mut points = points.into_iter();
                let (x, y) = points.next().ok_or(super::DRAG_COUNT)?;
                self.mouse(MouseStep::Move(x, y), screen).await?;
                self.mouse(MouseStep::Button(button, Direction::Press), screen)
                    .await?;
                let mut result = Ok(());
                for (x, y) in points {
                    sleep(DRAG_INTERVAL).await;
                    result = self.mouse(MouseStep::Move(x, y), screen).await;
                    if result.is_err() {
                        break;
                    }
                }
                result.and(
                    self.mouse(MouseStep::Button(button, Direction::Release), screen)
                        .await,
                )?;
            }
            Input::Combo(keys) => {
                let mut result = Ok(());
                let mut held = 0;
                for &key in &keys {
                    result = self.key(key, KeyState::Pressed).await;
                    if result.is_err() {
                        break;
                    }
                    held += 1;
                }
                for &key in keys[..held].iter().rev() {
                    result = result.and(self.key(key, KeyState::Released).await);
                }
                result?;
            }
            Input::Text(text) => {
                for c in text.chars() {
                    let key = match c {
                        '\n' | '\r' => Key::Return,
                        '\t' => Key::Tab,
                        _ => Key::Unicode(c),
                    };
                    self.key(key, KeyState::Pressed).await?;
                    self.key(key, KeyState::Released).await?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct VirtualState {
    seat: Option<wl_seat::WlSeat>,
    pointer_manager: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    keyboard_manager: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    virtual_pointer: Option<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
    virtual_keyboard: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    xdg_output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<CaptureOutput>,
    mods: u32,
}

struct VirtualDesktop {
    conn: Connection,
    state: VirtualState,
    monitors: Vec<Monitor>,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    start: Instant,
}

impl Dispatch<wl_registry::WlRegistry, ()> for VirtualState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_seat" => state.seat = Some(registry.bind(name, version.min(1), qh, ())),
            "wl_output" => {
                let index = state.outputs.len();
                let proxy = registry.bind(name, version.min(4), qh, index);
                state.outputs.push(CaptureOutput {
                    proxy,
                    geometry: None,
                    mode: None,
                    scale: 1,
                    logical_position: None,
                    logical_size: None,
                });
            }
            "zxdg_output_manager_v1" => {
                state.xdg_output_manager = Some(registry.bind(name, version.min(3), qh, ()));
            }
            "zwlr_virtual_pointer_manager_v1" => {
                state.pointer_manager = Some(registry.bind(name, version.min(2), qh, ()));
            }
            "zwp_virtual_keyboard_manager_v1" => {
                state.keyboard_manager = Some(registry.bind(name, version.min(1), qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for VirtualState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(output) = state.outputs.get_mut(*index) {
            apply_output_event(output, event);
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for VirtualState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(output) = state.outputs.get_mut(*index) {
            apply_xdg_output_event(output, event);
        }
    }
}

delegate_noop!(VirtualState: ignore wl_seat::WlSeat);
delegate_noop!(VirtualState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(VirtualState: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(VirtualState: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(VirtualState: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(VirtualState: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);

impl VirtualDesktop {
    fn open() -> Result<Self, String> {
        let conn = Connection::connect_to_env()
            .map_err(|error| format!("Wayland connection failed: {error}"))?;
        let mut queue = conn.new_event_queue::<VirtualState>();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = VirtualState::default();
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        if state.pointer_manager.is_none() && state.keyboard_manager.is_none() {
            return Err(VIRTUAL_INPUT_UNAVAILABLE.to_owned());
        }
        if let Some(manager) = state.pointer_manager.clone() {
            let pointer = manager.create_virtual_pointer(state.seat.as_ref(), &qh, ());
            state.virtual_pointer = Some(pointer);
        }
        if let Some(manager) = state.keyboard_manager.clone() {
            let seat = state
                .seat
                .clone()
                .ok_or_else(|| VIRTUAL_KEYBOARD_NEEDS_SEAT.to_owned())?;
            let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
            state.virtual_keyboard = Some(keyboard);
        }
        if let Some(manager) = state.xdg_output_manager.clone() {
            let outputs: Vec<_> = state
                .outputs
                .iter()
                .map(|output| output.proxy.clone())
                .collect();
            for (index, output) in outputs.iter().enumerate() {
                manager.get_xdg_output(output, &qh, index);
            }
        }
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        let active = active_outputs(&state.outputs);
        let left = active
            .iter()
            .map(|(_, rect)| rect.0)
            .min()
            .ok_or_else(|| NO_OUTPUTS.to_owned())?;
        let top = active
            .iter()
            .map(|(_, rect)| rect.1)
            .min()
            .ok_or_else(|| NO_OUTPUTS.to_owned())?;
        let right = active
            .iter()
            .map(|(_, rect)| rect.0.saturating_add(rect.2))
            .max()
            .unwrap_or(left);
        let bottom = active
            .iter()
            .map(|(_, rect)| rect.1.saturating_add(rect.3))
            .max()
            .unwrap_or(top);
        let width = u32::try_from(right - left).map_err(|_| NO_OUTPUTS.to_owned())?;
        let height = u32::try_from(bottom - top).map_err(|_| NO_OUTPUTS.to_owned())?;
        let monitors = active
            .iter()
            .map(|(index, rect)| {
                Ok(Monitor {
                    id: u32::try_from(*index).map_err(|_| NO_OUTPUTS.to_owned())?,
                    x: rect.0,
                    y: rect.1,
                    width: rect.2,
                    height: rect.3,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let desktop = Self {
            conn,
            state,
            monitors,
            left,
            top,
            width,
            height,
            start: Instant::now(),
        };
        if desktop.state.virtual_keyboard.is_some() {
            desktop.send_keymap(&[])?;
        }
        Ok(desktop)
    }

    fn flush(&self) -> Result<(), String> {
        self.conn
            .flush()
            .map_err(|error| format!("Wayland input flush failed: {error}"))
    }

    fn timestamp(&self) -> u32 {
        u32::try_from(self.start.elapsed().as_millis()).unwrap_or(u32::MAX)
    }

    fn send_keymap(&self, extras: &[char]) -> Result<(), String> {
        if extras.len() > SPARE_KEY_COUNT {
            return Err(format!(
                "Wayland keymap supports at most {SPARE_KEY_COUNT} dynamic characters"
            ));
        }
        let keyboard = self
            .state
            .virtual_keyboard
            .as_ref()
            .ok_or_else(|| VIRTUAL_KEYBOARD_UNAVAILABLE.to_owned())?;
        let source = keymap_source(extras);
        let fd = memfd_create("maki-keymap", MemfdFlags::CLOEXEC)
            .map_err(|error| format!("Wayland keymap buffer failed: {error}"))?;
        ftruncate(&fd, source.len() as u64)
            .map_err(|error| format!("Wayland keymap buffer failed: {error}"))?;
        let mut file = File::from(fd);
        file.write_all(source.as_bytes())
            .map_err(|error| format!("Wayland keymap write failed: {error}"))?;
        let size =
            u32::try_from(source.len()).map_err(|_| "Wayland keymap too large".to_owned())?;
        keyboard.keymap(KEYMAP_FORMAT_XKB_V1, file.as_fd(), size);
        self.flush()
    }

    fn send_key(&self, code: u32, pressed: bool) -> Result<(), String> {
        let keyboard = self
            .state
            .virtual_keyboard
            .as_ref()
            .ok_or_else(|| VIRTUAL_KEYBOARD_UNAVAILABLE.to_owned())?;
        keyboard.key(self.timestamp(), code, if pressed { 1 } else { 0 });
        self.flush()
    }

    fn send_modifiers(&self) -> Result<(), String> {
        let keyboard = self
            .state
            .virtual_keyboard
            .as_ref()
            .ok_or_else(|| VIRTUAL_KEYBOARD_UNAVAILABLE.to_owned())?;
        keyboard.modifiers(self.state.mods, 0, 0, 0);
        self.flush()
    }

    fn key_press(&mut self, key: Key, pressed: bool) -> Result<(), String> {
        if let Some(mask) = modifier_mask(key) {
            if pressed {
                self.state.mods |= mask;
            } else {
                self.state.mods &= !mask;
            }
            return self.send_modifiers();
        }
        let code = key_code(key).ok_or_else(|| format!("{KEY_UNSUPPORTED}: {key:?}"))?;
        self.send_key(code, pressed)
    }

    fn combo(&mut self, keys: &[Key]) -> Result<(), String> {
        if self.state.virtual_keyboard.is_none() {
            return Err(VIRTUAL_KEYBOARD_UNAVAILABLE.to_owned());
        }
        let mut result = Ok(());
        let mut held = 0;
        for &key in keys {
            result = self.key_press(key, true);
            if result.is_err() {
                break;
            }
            held += 1;
        }
        for &key in keys[..held].iter().rev() {
            result = result.and(self.key_press(key, false));
        }
        result
    }

    fn type_text(&mut self, text: &str) -> Result<(), String> {
        if self.state.virtual_keyboard.is_none() {
            return Err(VIRTUAL_KEYBOARD_UNAVAILABLE.to_owned());
        }
        let chars: Vec<char> = text.chars().collect();
        for &c in &chars {
            if text_key(c).is_none() && c.is_control() {
                return Err(format!(
                    "cannot type control character U+{:04X} on Wayland",
                    u32::from(c)
                ));
            }
        }
        let mut index = 0;
        while index < chars.len() {
            let mut extras: Vec<char> = Vec::new();
            let mut scan = index;
            while scan < chars.len() {
                let c = chars[scan];
                if text_key(c).is_none() && !c.is_control() && !extras.contains(&c) {
                    if extras.len() == SPARE_KEY_COUNT {
                        break;
                    }
                    extras.push(c);
                }
                scan += 1;
            }
            if !extras.is_empty() {
                self.send_keymap(&extras)?;
            }
            let mut end = index;
            while end < chars.len() {
                let c = chars[end];
                if text_key(c).is_some() || extras.contains(&c) {
                    end += 1;
                } else {
                    break;
                }
            }
            while index < end {
                let c = chars[index];
                let code = if let Some(code) = text_key(c) {
                    code
                } else {
                    let slot = extras
                        .iter()
                        .position(|&extra| extra == c)
                        .ok_or_else(|| format!("cannot type U+{:04X} on Wayland", u32::from(c)))?;
                    let offset = u32::try_from(slot)
                        .map_err(|_| "Wayland keymap slot overflow".to_owned())?;
                    SPARE_KEY_BASE + offset
                };
                self.send_key(code, true)?;
                self.send_key(code, false)?;
                index += 1;
            }
        }
        Ok(())
    }

    fn mouse(&mut self, step: MouseStep, screen: Option<&Screen>) -> Result<(), String> {
        let pointer = self
            .state
            .virtual_pointer
            .clone()
            .ok_or_else(|| VIRTUAL_POINTER_UNAVAILABLE.to_owned())?;
        match step {
            MouseStep::Move(x, y) => {
                let (id, local_x, local_y) = target(&self.monitors, screen, x, y)?;
                let monitor = self
                    .monitors
                    .iter()
                    .find(|monitor| monitor.id == id)
                    .ok_or_else(|| "Wayland monitor vanished".to_owned())?;
                let global_x = f64::from(monitor.x) + local_x;
                let global_y = f64::from(monitor.y) + local_y;
                let max_x = f64::from(self.width.saturating_sub(1));
                let max_y = f64::from(self.height.saturating_sub(1));
                let x = (global_x - f64::from(self.left)).round().clamp(0.0, max_x) as u32;
                let y = (global_y - f64::from(self.top)).round().clamp(0.0, max_y) as u32;
                pointer.motion_absolute(self.timestamp(), x, y, self.width, self.height);
                pointer.frame();
                self.flush()
            }
            MouseStep::Button(button, direction) => {
                let code = match button {
                    Button::Left => BTN_LEFT,
                    Button::Right => BTN_RIGHT,
                    Button::Middle => BTN_MIDDLE,
                    _ => return Err(super::MOUSE_BUTTON_UNKNOWN.into()),
                };
                let code =
                    u32::try_from(code).map_err(|_| super::MOUSE_BUTTON_UNKNOWN.to_owned())?;
                if direction != Direction::Release {
                    pointer.button(self.timestamp(), code, wl_pointer::ButtonState::Pressed);
                    pointer.frame();
                    self.flush()?;
                }
                if direction != Direction::Press {
                    pointer.button(self.timestamp(), code, wl_pointer::ButtonState::Released);
                    pointer.frame();
                    self.flush()?;
                }
                Ok(())
            }
            MouseStep::Scroll(amount, axis) => {
                let axis = match axis {
                    Axis::Vertical => wl_pointer::Axis::VerticalScroll,
                    Axis::Horizontal => wl_pointer::Axis::HorizontalScroll,
                };
                pointer.axis_source(wl_pointer::AxisSource::Wheel);
                pointer.axis_discrete(
                    self.timestamp(),
                    axis,
                    f64::from(amount) * SCROLL_STEP,
                    amount,
                );
                pointer.frame();
                self.flush()
            }
        }
    }

    async fn execute(&mut self, input: Input, screen: Option<Screen>) -> Result<(), String> {
        let screen = screen.as_ref();
        match input {
            Input::Mouse(steps) => {
                for step in steps {
                    self.mouse(step, screen)?;
                }
            }
            Input::Drag(points, button) => {
                for &(x, y) in &points {
                    target(&self.monitors, screen, x, y)?;
                }
                let mut points = points.into_iter();
                let (x, y) = points.next().ok_or(super::DRAG_COUNT)?;
                self.mouse(MouseStep::Move(x, y), screen)?;
                self.mouse(MouseStep::Button(button, Direction::Press), screen)?;
                let mut result = Ok(());
                for (x, y) in points {
                    sleep(DRAG_INTERVAL).await;
                    result = self.mouse(MouseStep::Move(x, y), screen);
                    if result.is_err() {
                        break;
                    }
                }
                result.and(self.mouse(MouseStep::Button(button, Direction::Release), screen))?;
            }
            Input::Combo(keys) => self.combo(&keys)?,
            Input::Text(text) => self.type_text(&text)?,
        }
        Ok(())
    }
}

impl Drop for VirtualDesktop {
    fn drop(&mut self) {
        if let Some(pointer) = self.state.virtual_pointer.take() {
            pointer.destroy();
        }
        if let Some(keyboard) = self.state.virtual_keyboard.take() {
            keyboard.destroy();
        }
        let _ = self.flush();
    }
}

fn keymap_source(extras: &[char]) -> String {
    let mut source =
        String::from("xkb_keymap {\n  xkb_keycodes {\n    minimum = 8;\n    maximum = 255;\n");
    let declare = |source: &mut String, evdev: u32| {
        let xkb = evdev + XKB_KEYCODE_OFFSET;
        source.push_str(&format!("    <K{xkb}> = {xkb};\n"));
    };
    for &(code, _) in NAMED_KEYS {
        declare(&mut source, code);
    }
    for &(code, _) in MODIFIER_KEYS {
        declare(&mut source, code);
    }
    for &code in &FUNCTION_KEYS {
        declare(&mut source, code);
    }
    for cp in ASCII_KEY_FIRST..=ASCII_KEY_LAST {
        declare(&mut source, ASCII_KEY_BASE + (cp - ASCII_KEY_FIRST));
    }
    for evdev in (SPARE_KEY_BASE..).take(extras.len()) {
        declare(&mut source, evdev);
    }
    source.push_str(
        "  };\n  xkb_types {\n    type \"ONE_LEVEL\" { modifiers = none; level_name[Level1] = \"Any\"; };\n    type \"TWO_LEVEL\" { modifiers = Shift; map[Shift] = Level2; level_name[Level1] = \"Base\"; level_name[Level2] = \"Shift\"; };\n  };\n  xkb_compatibility {\n  };\n  xkb_symbols {\n",
    );
    for &(code, keysym) in NAMED_KEYS {
        let xkb = code + XKB_KEYCODE_OFFSET;
        source.push_str(&format!(
            "    key <K{xkb}> {{ type = \"ONE_LEVEL\", [ {keysym} ] }};\n"
        ));
    }
    for &(code, keysym) in MODIFIER_KEYS {
        let xkb = code + XKB_KEYCODE_OFFSET;
        source.push_str(&format!(
            "    key <K{xkb}> {{ type = \"ONE_LEVEL\", [ {keysym} ] }};\n"
        ));
    }
    for (index, &code) in FUNCTION_KEYS.iter().enumerate() {
        let xkb = code + XKB_KEYCODE_OFFSET;
        let keysym = index + 1;
        source.push_str(&format!(
            "    key <K{xkb}> {{ type = \"ONE_LEVEL\", [ F{keysym} ] }};\n"
        ));
    }
    for cp in ASCII_KEY_FIRST..=ASCII_KEY_LAST {
        let evdev = ASCII_KEY_BASE + (cp - ASCII_KEY_FIRST);
        let xkb = evdev + XKB_KEYCODE_OFFSET;
        if (u32::from(b'a')..=u32::from(b'z')).contains(&cp) {
            let upper = cp - ASCII_CASE_OFFSET;
            source.push_str(&format!(
                "    key <K{xkb}> {{ type = \"TWO_LEVEL\", [ U{cp:04X}, U{upper:04X} ] }};\n"
            ));
        } else {
            source.push_str(&format!(
                "    key <K{xkb}> {{ type = \"ONE_LEVEL\", [ U{cp:04X} ] }};\n"
            ));
        }
    }
    for (evdev, &c) in (SPARE_KEY_BASE..).zip(extras) {
        let xkb = evdev + XKB_KEYCODE_OFFSET;
        let cp = u32::from(c);
        source.push_str(&format!(
            "    key <K{xkb}> {{ type = \"ONE_LEVEL\", [ U{cp:04X} ] }};\n"
        ));
    }
    for &(name, codes) in MODIFIER_MAPS {
        let keys: Vec<_> = codes
            .iter()
            .map(|code| format!("<K{}>", code + XKB_KEYCODE_OFFSET))
            .collect();
        source.push_str(&format!(
            "    modifier_map {name} {{ {} }};\n",
            keys.join(", ")
        ));
    }
    source.push_str("  };\n};\n");
    source
}

fn text_key(c: char) -> Option<u32> {
    match c {
        '\n' | '\r' => Some(KEY_ENTER),
        '\t' => Some(KEY_TAB),
        ' ' => Some(KEY_SPACE),
        '!'..='~' => Some(ASCII_KEY_BASE + (u32::from(c) - ASCII_KEY_FIRST)),
        _ => None,
    }
}

fn key_code(key: Key) -> Option<u32> {
    match key {
        Key::Return => Some(KEY_ENTER),
        Key::Escape => Some(KEY_ESCAPE),
        Key::Tab => Some(KEY_TAB),
        Key::Backspace => Some(KEY_BACKSPACE),
        Key::Space => Some(KEY_SPACE),
        Key::Delete => Some(KEY_DELETE),
        Key::UpArrow => Some(KEY_UP),
        Key::DownArrow => Some(KEY_DOWN),
        Key::LeftArrow => Some(KEY_LEFT),
        Key::RightArrow => Some(KEY_RIGHT),
        Key::Home => Some(KEY_HOME),
        Key::End => Some(KEY_END),
        Key::PageUp => Some(KEY_PAGEUP),
        Key::PageDown => Some(KEY_PAGEDOWN),
        Key::CapsLock => Some(KEY_CAPSLOCK),
        Key::F1 => Some(FUNCTION_KEYS[0]),
        Key::F2 => Some(FUNCTION_KEYS[1]),
        Key::F3 => Some(FUNCTION_KEYS[2]),
        Key::F4 => Some(FUNCTION_KEYS[3]),
        Key::F5 => Some(FUNCTION_KEYS[4]),
        Key::F6 => Some(FUNCTION_KEYS[5]),
        Key::F7 => Some(FUNCTION_KEYS[6]),
        Key::F8 => Some(FUNCTION_KEYS[7]),
        Key::F9 => Some(FUNCTION_KEYS[8]),
        Key::F10 => Some(FUNCTION_KEYS[9]),
        Key::F11 => Some(FUNCTION_KEYS[10]),
        Key::F12 => Some(FUNCTION_KEYS[11]),
        Key::Unicode(c) => text_key(c),
        _ => None,
    }
}

fn modifier_mask(key: Key) -> Option<u32> {
    match key {
        Key::Control => Some(MOD_CONTROL),
        Key::Shift => Some(MOD_SHIFT),
        Key::Alt => Some(MOD_ALT),
        Key::Meta => Some(MOD_META),
        _ => None,
    }
}

pub(super) async fn screenshot() -> Result<RgbaImage, String> {
    let native = match timeout(SCREENSHOT_TIMEOUT, spawn_blocking(screencopy)).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err(FRAME_TIMEOUT.to_owned()),
    };
    match native {
        Ok(image) => Ok(image),
        Err(error) if error == NO_WLR_SCREENCOPY => super::portal_screenshot().await,
        Err(error) => match super::portal_screenshot().await {
            Ok(image) => Ok(image),
            Err(portal) => Err(format!("{error}; {portal}")),
        },
    }
}

#[derive(Default)]
struct CaptureState {
    manager: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    xdg_output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    shm: Option<wl_shm::WlShm>,
    outputs: Vec<CaptureOutput>,
    frame: Option<FrameBuffer>,
    frame_done: Option<bool>,
}

struct CaptureOutput {
    proxy: wl_output::WlOutput,
    geometry: Option<(i32, i32)>,
    mode: Option<(i32, i32)>,
    scale: i32,
    logical_position: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
}

impl CaptureOutput {
    fn logical_rect(&self) -> Option<(i32, i32, i32, i32)> {
        let (width, height) = self.logical_size.or_else(|| {
            let (width, height) = self.mode?;
            let scale = self.scale.max(1);
            Some(((width + scale - 1) / scale, (height + scale - 1) / scale))
        })?;
        let (x, y) = self.logical_position.or(self.geometry)?;
        (width > 0 && height > 0).then_some((x, y, width, height))
    }
}

#[derive(Clone, Copy)]
struct FrameBuffer {
    format: WEnum<wl_shm::Format>,
    width: i32,
    height: i32,
    stride: i32,
}

impl Dispatch<wl_registry::WlRegistry, ()> for CaptureState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
            "wl_output" => {
                let index = state.outputs.len();
                let proxy = registry.bind(name, version.min(4), qh, index);
                state.outputs.push(CaptureOutput {
                    proxy,
                    geometry: None,
                    mode: None,
                    scale: 1,
                    logical_position: None,
                    logical_size: None,
                });
            }
            "zwlr_screencopy_manager_v1" => {
                state.manager = Some(registry.bind(name, version.min(3), qh, ()));
            }
            "zxdg_output_manager_v1" => {
                state.xdg_output_manager = Some(registry.bind(name, version.min(3), qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for CaptureState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(output) = state.outputs.get_mut(*index) {
            apply_output_event(output, event);
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for CaptureState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(output) = state.outputs.get_mut(*index) {
            apply_xdg_output_event(output, event);
        }
    }
}

fn apply_output_event(output: &mut CaptureOutput, event: wl_output::Event) {
    match event {
        wl_output::Event::Geometry { x, y, .. } => output.geometry = Some((x, y)),
        wl_output::Event::Mode {
            flags,
            width,
            height,
            ..
        } => {
            if let WEnum::Value(flags) = flags
                && flags.contains(wl_output::Mode::Current)
            {
                output.mode = Some((width, height));
            }
        }
        wl_output::Event::Scale { factor } => output.scale = factor,
        _ => {}
    }
}

fn apply_xdg_output_event(output: &mut CaptureOutput, event: zxdg_output_v1::Event) {
    match event {
        zxdg_output_v1::Event::LogicalPosition { x, y } => {
            output.logical_position = Some((x, y));
        }
        zxdg_output_v1::Event::LogicalSize { width, height } => {
            output.logical_size = Some((width, height));
        }
        _ => {}
    }
}

fn active_outputs(outputs: &[CaptureOutput]) -> Vec<(usize, (i32, i32, i32, i32))> {
    outputs
        .iter()
        .enumerate()
        .filter_map(|(index, output)| output.logical_rect().map(|rect| (index, rect)))
        .collect()
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                state.frame = Some(FrameBuffer {
                    format,
                    width: width as i32,
                    height: height as i32,
                    stride: stride as i32,
                });
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => state.frame_done = Some(true),
            zwlr_screencopy_frame_v1::Event::Failed => state.frame_done = Some(false),
            _ => {}
        }
    }
}

delegate_noop!(CaptureState: ignore wl_buffer::WlBuffer);
delegate_noop!(CaptureState: ignore wl_shm::WlShm);
delegate_noop!(CaptureState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(CaptureState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(CaptureState: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);

fn screencopy() -> Result<RgbaImage, String> {
    let conn = Connection::connect_to_env()
        .map_err(|error| format!("Wayland connection failed: {error}"))?;
    let mut queue = conn.new_event_queue::<CaptureState>();
    let qh = queue.handle();
    let display = conn.display();
    display.get_registry(&qh, ());
    let mut state = CaptureState::default();
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    let manager = state
        .manager
        .clone()
        .ok_or_else(|| NO_WLR_SCREENCOPY.to_owned())?;
    let shm = state
        .shm
        .clone()
        .ok_or_else(|| "Wayland wl_shm is unavailable".to_owned())?;
    let xdg_manager = state.xdg_output_manager.clone();
    let outputs: Vec<_> = state.outputs.iter().map(|o| o.proxy.clone()).collect();
    if let Some(xdg_manager) = &xdg_manager {
        for (index, output) in outputs.iter().enumerate() {
            xdg_manager.get_xdg_output(output, &qh, index);
        }
    }
    queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
    let active = active_outputs(&state.outputs);
    if active.is_empty() {
        return Err(NO_OUTPUTS.to_owned());
    }
    let left = active.iter().map(|(_, rect)| rect.0).min().unwrap_or(0);
    let top = active.iter().map(|(_, rect)| rect.1).min().unwrap_or(0);
    let right = active
        .iter()
        .map(|(_, rect)| rect.0.saturating_add(rect.2))
        .max()
        .unwrap_or(left);
    let bottom = active
        .iter()
        .map(|(_, rect)| rect.1.saturating_add(rect.3))
        .max()
        .unwrap_or(top);
    let width = u32::try_from(right - left).map_err(|_| NO_OUTPUTS.to_owned())?;
    let height = u32::try_from(bottom - top).map_err(|_| NO_OUTPUTS.to_owned())?;
    let mut canvas = RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 255]));
    for (index, rect) in active {
        let (logical_width, logical_height) = (
            u32::try_from(rect.2).unwrap_or(0),
            u32::try_from(rect.3).unwrap_or(0),
        );
        let image = capture_output(&manager, &shm, &outputs[index], &mut queue, &mut state)?;
        let image = if image.dimensions() == (logical_width, logical_height) {
            image
        } else {
            imageops::resize(&image, logical_width, logical_height, FilterType::Triangle)
        };
        imageops::overlay(
            &mut canvas,
            &image,
            i64::from(rect.0 - left),
            i64::from(rect.1 - top),
        );
    }
    Ok(canvas)
}

fn capture_output(
    manager: &zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    shm: &wl_shm::WlShm,
    output: &wl_output::WlOutput,
    queue: &mut wayland_client::EventQueue<CaptureState>,
    state: &mut CaptureState,
) -> Result<RgbaImage, String> {
    state.frame = None;
    state.frame_done = None;
    let qh = queue.handle();
    let frame = manager.capture_output(0, output, &qh, ());
    queue.roundtrip(state).map_err(|e| e.to_string())?;
    if state.frame_done == Some(false) {
        return Err(FRAME_FAILED.to_owned());
    }
    let info = state
        .frame
        .take()
        .ok_or_else(|| "Wayland screencopy provided no shm buffer".to_owned())?;
    let format = match info.format {
        WEnum::Value(format) => format,
        WEnum::Unknown(value) => {
            return Err(format!("unsupported Wayland shm format {value}"));
        }
    };
    let width = u32::try_from(info.width).map_err(|_| FRAME_FAILED.to_owned())?;
    let height = u32::try_from(info.height).map_err(|_| FRAME_FAILED.to_owned())?;
    let stride = usize::try_from(info.stride).map_err(|_| FRAME_FAILED.to_owned())?;
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| FRAME_FAILED.to_owned())?;
    if stride < row_bytes {
        return Err(FRAME_FAILED.to_owned());
    }
    let len = stride
        .checked_mul(height as usize)
        .ok_or_else(|| FRAME_FAILED.to_owned())?;
    let fd = memfd_create("maki-screenshot", MemfdFlags::CLOEXEC)
        .map_err(|error| format!("Wayland screenshot buffer failed: {error}"))?;
    ftruncate(&fd, len as u64)
        .map_err(|error| format!("Wayland screenshot buffer failed: {error}"))?;
    let pool_len = i32::try_from(len).map_err(|_| FRAME_FAILED.to_owned())?;
    let pool = shm.create_pool(fd.as_fd(), pool_len, &qh, ());
    let buffer = pool.create_buffer(0, info.width, info.height, info.stride, format, &qh, ());
    frame.copy(&buffer);
    queue.roundtrip(state).map_err(|e| e.to_string())?;
    let ready = state.frame_done.take();
    frame.destroy();
    buffer.destroy();
    pool.destroy();
    match ready {
        Some(true) => {}
        Some(false) => return Err(FRAME_FAILED.to_owned()),
        None => return Err("Wayland screencopy did not finish".to_owned()),
    }
    let bytes = read_buffer(fd, len)?;
    rgba_from_buffer(&bytes, width, height, stride, format)
}

fn read_buffer(fd: OwnedFd, len: usize) -> Result<Vec<u8>, String> {
    let mut file = File::from(fd);
    file.seek(SeekFrom::Start(0))
        .map_err(|error| error.to_string())?;
    let mut bytes = vec![0u8; len];
    file.read_exact(&mut bytes)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}

fn rgba_from_buffer(
    bytes: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    format: wl_shm::Format,
) -> Result<RgbaImage, String> {
    let row_bytes = width as usize * 4;
    let mut data = Vec::with_capacity(row_bytes * height as usize);
    for y in 0..height as usize {
        let start = y * stride;
        let row = bytes
            .get(start..start + row_bytes)
            .ok_or_else(|| FRAME_FAILED.to_owned())?;
        for pixel in row.as_chunks::<4>().0 {
            match format {
                wl_shm::Format::Argb8888 => {
                    data.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]])
                }
                wl_shm::Format::Xrgb8888 => {
                    data.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255])
                }
                wl_shm::Format::Abgr8888 => data.extend_from_slice(pixel),
                wl_shm::Format::Xbgr8888 => {
                    data.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255])
                }
                other => return Err(format!("unsupported Wayland screenshot format {other:?}")),
            }
        }
    }
    RgbaImage::from_raw(width, height, data)
        .ok_or_else(|| "Wayland screenshot buffer size mismatch".to_owned())
}

#[cfg(test)]
mod tests {
    use super::{
        ASCII_KEY_BASE, ASCII_KEY_LAST, KEY_ENTER, KEY_SPACE, KEY_TAB, MOD_CONTROL, MOD_META,
        Monitor, Screen, key_code, keymap_source, modifier_mask, rgba_from_buffer, target,
        text_key,
    };
    use enigo::Key;
    use test_case::test_case;
    use wayland_client::protocol::wl_shm;

    #[test]
    fn text_keys_map_ascii_and_whitespace() {
        assert_eq!(text_key('\n'), Some(KEY_ENTER));
        assert_eq!(text_key('\r'), Some(KEY_ENTER));
        assert_eq!(text_key('\t'), Some(KEY_TAB));
        assert_eq!(text_key(' '), Some(KEY_SPACE));
        assert_eq!(text_key('!'), Some(ASCII_KEY_BASE));
        assert_eq!(
            text_key('~'),
            Some(ASCII_KEY_BASE + (ASCII_KEY_LAST - u32::from('!')))
        );
        assert_eq!(text_key('é'), None);
        assert_eq!(text_key('\u{0}'), None);
    }

    #[test]
    fn keymap_contains_ascii_modifiers_and_dynamic_chars() {
        let source = keymap_source(&['é', '😀']);
        assert!(source.contains("modifier_map Control { <K37> };"));
        assert!(source.contains("modifier_map Shift { <K50>, <K62> };"));
        assert!(source.contains("key <K136> { type = \"ONE_LEVEL\", [ U0021 ] };"));
        assert!(source.contains("key <K200> { type = \"TWO_LEVEL\", [ U0061, U0041 ] };"));
        assert!(source.contains("key <K231> { type = \"ONE_LEVEL\", [ U00E9 ] };"));
        assert!(source.contains("key <K232> { type = \"ONE_LEVEL\", [ U1F600 ] };"));
    }

    #[test]
    fn key_and_modifier_lookup() {
        assert_eq!(key_code(Key::Return), Some(KEY_ENTER));
        assert_eq!(key_code(Key::F12), Some(super::FUNCTION_KEYS[11]));
        assert_eq!(key_code(Key::Unicode('a')), text_key('a'));
        assert_eq!(key_code(Key::Unicode('é')), None);
        assert_eq!(modifier_mask(Key::Control), Some(MOD_CONTROL));
        assert_eq!(modifier_mask(Key::Meta), Some(MOD_META));
        assert_eq!(modifier_mask(Key::Return), None);
    }

    #[test_case(0, 0 => Some((1, 0.0, 0.0)); "negative_origin")]
    #[test_case(199, 100 => Some((1, 99.5, 50.0)); "fractional_position")]
    #[test_case(200, 100 => Some((2, 0.0, 25.0)); "second_monitor")]
    #[test_case(200, 10 => None; "gap")]
    #[test_case(400, 100 => None; "outside")]
    fn scaled_desktop(x: i32, y: i32) -> Option<(u32, f64, f64)> {
        let monitors = [
            Monitor {
                id: 1,
                x: -100,
                y: 0,
                width: 100,
                height: 100,
            },
            Monitor {
                id: 2,
                x: 0,
                y: 25,
                width: 100,
                height: 75,
            },
        ];
        target(&monitors, Some(&Screen(400, 200)), x, y).ok()
    }

    #[test]
    fn rejects_partial_monitor_selection() {
        let monitors = [Monitor {
            id: 1,
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        }];
        assert!(target(&monitors, Some(&Screen(400, 200)), 10, 10).is_err());
    }

    #[test]
    fn decodes_wayland_shm_pixels() {
        let padded = [10, 20, 30, 0, 9, 9, 9, 9, 40, 50, 60, 0, 9, 9, 9, 9];
        let image = rgba_from_buffer(&padded, 1, 2, 8, wl_shm::Format::Xrgb8888).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [30, 20, 10, 255]);
        assert_eq!(image.get_pixel(0, 1).0, [60, 50, 40, 255]);
    }

    #[test]
    #[ignore = "needs a live Wayland compositor with wlr-screencopy"]
    fn captures_wayland_desktop() {
        let image = super::screencopy().expect("screencopy");
        println!("{}x{}", image.width(), image.height());
        assert!(image.width() > 0 && image.height() > 0);
    }
}
