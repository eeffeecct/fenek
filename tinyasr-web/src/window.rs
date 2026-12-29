//! The program window: the page draws the interface, here is only what Windows does.

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tao::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::platform::windows::{IconExtWindows, WindowExtWindows};
use tao::window::{Fullscreen, Icon, ProgressBarState, ProgressState, UserAttentionType, Window, WindowBuilder};
use wry::{DragDropEvent, NewWindowResponse, PermissionKind, PermissionResponse, WebContext, WebViewBuilder};

use crate::jobs::{JobManager, Notice};
use crate::json::{JsonValue, escape_json, parse_json};
use crate::platform;
use crate::server::Server;

/// If the page for some reason has not reported that it is ready, show the window anyway.
const SHOW_ANYWAY: Duration = Duration::from_secs(4);
/// How long to wait for the page when closing.
const CLOSE_WAIT: Duration = Duration::from_millis(600);
const DEFAULT_SIZE: (f64, f64) = (1180.0, 780.0);
const MIN_SIZE: (f64, f64) = (420.0, 480.0);

#[derive(Debug)]
enum UiEvent {
    /// A message from the page.
    Page(String),
    /// Files are being dragged: run in the page.
    Script(String),
    Notice(Notice),
    Show,
}

/// Shows the window and returns when it is closed.
pub fn run(server: &Arc<Server>, jobs: Arc<JobManager>, data_dir: &Path) -> Result<(), String> {
    let mut event_loop = EventLoopBuilder::<UiEvent>::with_user_event().build();
    let state_file = data_dir.join("window.json");
    let placement = Placement::load(&state_file);

    let mut builder = WindowBuilder::new()
        .with_title("TinyASR Tool")
        .with_visible(false)
        .with_min_inner_size(LogicalSize::new(MIN_SIZE.0, MIN_SIZE.1))
        .with_inner_size(LogicalSize::new(DEFAULT_SIZE.0, DEFAULT_SIZE.1));
    if let Ok(icon) = Icon::from_resource(1, None) {
        builder = builder.with_window_icon(Some(icon));
    }
    if let Some(p) = &placement {
        let on_screen = event_loop.available_monitors().any(|m| {
            let (pos, size) = (m.position(), m.size());
            // The title bar has to be where the mouse can reach it.
            let x = p.x + p.width as i32 / 2;
            x >= pos.x && x < pos.x + size.width as i32 && p.y >= pos.y - 8 && p.y < pos.y + size.height as i32 - 40
        });
        if on_screen {
            builder = builder
                .with_position(PhysicalPosition::new(p.x, p.y))
                .with_inner_size(PhysicalSize::new(p.width, p.height));
        }
        builder = builder.with_maximized(p.maximized);
    }
    let window = builder.build(&event_loop).map_err(|e| format!("Could not create the window: {e}"))?;
    platform::set_main_window(window.hwnd());

    let mut context = WebContext::new(Some(data_dir.join("webview")));
    let origin = server.url();
    let page = event_loop.create_proxy();
    let drop = event_loop.create_proxy();
    let webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_url(&origin)
        .with_background_color((255, 255, 255, 255))
        .with_autoplay(true)
        .with_devtools(cfg!(debug_assertions))
        .with_ipc_handler(move |req| {
            let _ = page.send_event(UiEvent::Page(req.into_body()));
        })
        .with_drag_drop_handler(move |event| forward_drag(&drop, event))
        .with_navigation_handler(move |url| url.starts_with(&origin))
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        // Only our own page can be open here, and it turns the microphone on only when the button is pressed.
        .with_permission_handler(|kind| match kind {
            PermissionKind::Microphone => PermissionResponse::Allow,
            _ => PermissionResponse::Default,
        })
        .build(&window)
        .map_err(|e| format!("Could not open WebView2: {e}"))?;

    let proxy = event_loop.create_proxy();
    server.on_show_window(move || {
        let _ = proxy.send_event(UiEvent::Show);
    });
    let proxy = event_loop.create_proxy();
    jobs.set_listener(move |notice| {
        let _ = proxy.send_event(UiEvent::Notice(notice));
    });

    let normal = Cell::new(placement.unwrap_or_else(|| Placement::of(&window)));
    let remember = |w: &Window| {
        if !w.is_maximized() && !w.is_minimized() && w.fullscreen().is_none() && w.is_visible() {
            normal.set(Placement::of(w));
        }
    };
    let mut shown_percent = None;
    let mut closing = false;

    event_loop.run_return(|event, _, flow| {
        if window.is_visible() {
            *flow = ControlFlow::Wait;
        }
        if closing {
            // The page has finished what it postponed, or there is nothing more to wait for.
            if matches!(&event, Event::UserEvent(UiEvent::Page(m)) if m.contains("\"closed\""))
                || matches!(event, Event::NewEvents(StartCause::ResumeTimeReached { .. }))
            {
                *flow = ControlFlow::Exit;
            }
            return;
        }
        match event {
            Event::NewEvents(StartCause::Init) => *flow = ControlFlow::WaitUntil(Instant::now() + SHOW_ANYWAY),
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => window.set_visible(true),
            Event::UserEvent(UiEvent::Page(msg)) => {
                if handle_page_message(&window, &msg) {
                    window.set_visible(true);
                    let _ = webview.focus();
                }
            }
            Event::UserEvent(UiEvent::Script(js)) => {
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(UiEvent::Show) => {
                window.set_visible(true);
                window.set_minimized(false);
                window.set_focus();
            }
            Event::UserEvent(UiEvent::Notice(notice)) => {
                let bar = match &notice {
                    Notice::Progress(part) => {
                        let percent = part.map(|p| (p * 100.0) as u64);
                        if shown_percent == Some(percent) {
                            return;
                        }
                        shown_percent = Some(percent);
                        let state = if percent.is_some() { ProgressState::Normal } else { ProgressState::Indeterminate };
                        Some((state, percent))
                    }
                    Notice::Idle => {
                        shown_percent = None;
                        Some((ProgressState::None, None))
                    }
                    Notice::Finished { .. } => {
                        if !window.is_focused() {
                            window.request_user_attention(Some(UserAttentionType::Informational));
                        }
                        None
                    }
                };
                if let Some((state, progress)) = bar {
                    window.set_progress_bar(ProgressBarState { state: Some(state), progress, desktop_filename: None });
                }
            }
            Event::WindowEvent { event: WindowEvent::Resized(_) | WindowEvent::Moved(_), .. } => remember(&window),
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                remember(&window);
                let mut placement = normal.get();
                placement.maximized = window.is_maximized();
                placement.save(&state_file);
                window.set_visible(false);
                // The page may have postponed deleting a recording: let it finish.
                let _ = webview.evaluate_script("window.tool && window.tool.closing()");
                jobs.shutdown();
                closing = true;
                *flow = ControlFlow::WaitUntil(Instant::now() + CLOSE_WAIT);
            }
            _ => {}
        }
    });
    Ok(())
}

/// Returns `true` when the page is ready to be shown.
fn handle_page_message(window: &Window, msg: &str) -> bool {
    let Ok(json) = parse_json(msg) else { return false };
    let text = |key: &str| json.get(key).and_then(JsonValue::as_str);
    let color = |key: &str| u32::from_str_radix(text(key)?.trim_start_matches('#'), 16).ok();
    match text("type") {
        Some("ready") => return true,
        Some("theme") => {
            if let (Some(caption), Some(ink)) = (color("caption"), color("text")) {
                let dark = json.get("dark").and_then(JsonValue::as_bool).unwrap_or(false);
                platform::paint_title_bar(window.hwnd(), dark, caption, ink);
            }
        }
        Some("title") => window.set_title(text("text").unwrap_or("TinyASR Tool")),
        Some("fullscreen") => {
            let on = json.get("on").and_then(JsonValue::as_bool).unwrap_or(false);
            window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
        }
        _ => {}
    }
    false
}

fn forward_drag(proxy: &EventLoopProxy<UiEvent>, event: DragDropEvent) -> bool {
    let call = match event {
        DragDropEvent::Enter { paths, .. } => format!("dragEnter({})", paths.len()),
        DragDropEvent::Leave => "dragLeave()".to_string(),
        DragDropEvent::Drop { paths, .. } => format!("dropPaths([{}])", path_list(&paths)),
        _ => return true,
    };
    let _ = proxy.send_event(UiEvent::Script(format!("window.tool && window.tool.{call}")));
    true
}

fn path_list(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| escape_json(&p.to_string_lossy())).collect::<Vec<_>>().join(",")
}

/// Where the window was last time.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Placement {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    maximized: bool,
}

impl Placement {
    fn of(window: &Window) -> Self {
        let pos = window.outer_position().unwrap_or_default();
        let size = window.inner_size();
        Self { x: pos.x, y: pos.y, width: size.width, height: size.height, maximized: false }
    }

    fn load(file: &Path) -> Option<Self> {
        Self::parse(&fs::read_to_string(file).ok()?)
    }

    fn parse(text: &str) -> Option<Self> {
        let json = parse_json(text).ok()?;
        let num = |key: &str| json.get(key).and_then(JsonValue::as_i64).and_then(|n| i32::try_from(n).ok());
        Some(Self {
            x: num("x")?,
            y: num("y")?,
            width: num("width").filter(|w| *w >= 200)? as u32,
            height: num("height").filter(|h| *h >= 200)? as u32,
            maximized: json.get("maximized").and_then(JsonValue::as_bool).unwrap_or(false),
        })
    }

    fn to_json(self) -> String {
        format!(
            "{{\"x\":{},\"y\":{},\"width\":{},\"height\":{},\"maximized\":{}}}",
            self.x, self.y, self.width, self.height, self.maximized
        )
    }

    fn save(self, file: &Path) {
        let _ = fs::write(file, self.to_json());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_survives_a_round_trip_and_rejects_garbage() {
        let p = Placement { x: -1200, y: 40, width: 1180, height: 780, maximized: true };
        assert_eq!(Placement::parse(&p.to_json()), Some(p));
        assert_eq!(Placement::parse("{\"x\":0,\"y\":0,\"width\":5,\"height\":5}"), None);
        assert_eq!(Placement::parse("garbage"), None);
    }
}
