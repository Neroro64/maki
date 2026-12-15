use std::env;
use std::time::Duration;

use ashpd::desktop::remote_desktop::{
    Axis as PortalAxis, DeviceType, KeyState, RemoteDesktop, SelectedDevices,
};
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use ashpd::desktop::{PersistMode, Session};
use enigo::{Axis, Button, Direction, Key};
use mlua::Lua;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};
use xkeysym::Keysym;

use super::{DRAG_INTERVAL, MouseStep};

const CONSENT_TIMEOUT: Duration = Duration::from_secs(90);
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const SCALE_TOLERANCE: f64 = 0.01;
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const BTN_MIDDLE: i32 = 0x112;
const SESSION_ENDED: &str = "Wayland remote desktop session ended; retry to request access";
const SELECT_ALL: &str = "Wayland needs all desktop monitors shared through the ScreenCast portal";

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
    let desktop = match Desktop::open().await {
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
    let _ = desktop.session.close().await;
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

struct Desktop {
    portal: RemoteDesktop<'static>,
    session: Session<'static, RemoteDesktop<'static>>,
    monitors: Vec<Monitor>,
}

fn portal_error(e: ashpd::Error) -> String {
    format!(
        "Wayland RemoteDesktop portal failed: {e}; check desktop sharing permissions and portal backend support"
    )
}

impl Desktop {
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

#[cfg(test)]
mod tests {
    use super::{Monitor, Screen, target};
    use test_case::test_case;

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
}
