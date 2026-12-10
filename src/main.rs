#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod fetch;
mod meters;

use fetch::Hub;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{LogicalSize, PhysicalPosition, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use tiny_http::{Header, Method, Response, Server};

const ADDR: &str = "127.0.0.1:17380";
const PANEL: &str = include_str!("../dist/index.html");

const WIDTH: f64 = 340.0;

static HIDDEN_AT_MS: AtomicU64 = AtomicU64::new(0);
static PANEL_WINDOW: OnceLock<WebviewWindow> = OnceLock::new();

/// The text goes in as an argument, never into the script: meter labels come
/// from the provider's response.
fn notify(text: &str) {
    // shortcut: banners are attributed to Script Editor; a native notification API when that matters.
    let script = ["-e", "on run argv", "-e", "display notification (item 1 of argv) with title \"Headroom\"", "-e", "end run"];
    let _ = std::process::Command::new("osascript").args(script).arg(text).status();
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

fn serve(server: Server, hub: &Hub) {
    for req in server.incoming_requests() {
        let (path, query) = req.url().split_once('?').unwrap_or((req.url(), ""));
        // shortcut: no percent-decoding, ids and meter keys are slugs; decode when one is not.
        let param = |name: &str| query.split('&').find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='));
        // A web page in the user's browser can reach this port: one posting
        // from another origin, or reading through a rebound hostname, is refused.
        let header = |name: &'static str| req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str());
        let ours = header("Host") == Some(ADDR) && header("Origin").map_or(true, |o| o.strip_prefix("http://") == Some(ADDR));
        let (status, kind, body) = match (req.method(), path) {
            _ if !ours => (403, "text/plain", "forbidden".to_string()),
            (Method::Get, "/") => (200, "text/html; charset=utf-8", PANEL.to_string()),
            (Method::Get, "/usage") => (200, "application/json", hub.snapshot().to_string()),
            (Method::Post, "/refresh") => {
                let id = param("account");
                match hub.accounts.iter().find(|a| Some(a.id.as_str()) == id) {
                    Some(acct) => {
                        (200, "application/json", serde_json::to_string(&hub.refresh(acct)).unwrap())
                    }
                    None => (404, "text/plain", "unknown account".to_string()),
                }
            }
            (Method::Post, "/pin") => match (param("account"), param("meter")) {
                (Some(account), Some(meter)) => {
                    hub.toggle_pin(account, meter);
                    (200, "application/json", hub.snapshot().to_string())
                }
                _ => (400, "text/plain", "account and meter".to_string()),
            },
            // The panel reports its content height; the window follows it.
            (Method::Post, "/height") => match (param("px").and_then(|px| px.parse::<f64>().ok()).filter(|px| px.is_finite()), PANEL_WINDOW.get()) {
                (Some(px), Some(panel)) => {
                    let _ = panel.set_size(LogicalSize::new(WIDTH, px.clamp(80.0, 900.0)));
                    (200, "text/plain", String::new())
                }
                _ => (400, "text/plain", "px".to_string()),
            },
            _ => (404, "text/plain", "not found".to_string()),
        };
        let header = Header::from_bytes("Content-Type", kind).unwrap();
        let _ = req.respond(Response::from_string(body).with_status_code(status).with_header(header));
    }
}

fn main() {
    let hub = Arc::new(Hub::open());
    // Bound before the window exists so its first load cannot miss; a taken
    // port is a second instance.
    let server = Server::http(ADDR).expect("headroom: 127.0.0.1:17380 is taken (already running?)");
    let for_server = hub.clone();
    std::thread::spawn(move || serve(server, &for_server));

    tauri::Builder::default()
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let url = WebviewUrl::External(format!("http://{ADDR}/").parse().unwrap());
            let panel = WebviewWindowBuilder::new(app, "panel", url)
                .inner_size(WIDTH, 300.0)
                .decorations(false)
                .resizable(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .visible(false)
                .build()?;
            let _ = PANEL_WINDOW.set(panel.clone());
            let blurred = panel.clone();
            panel.on_window_event(move |event| {
                if let WindowEvent::Focused(false) = event {
                    let _ = blurred.hide();
                    HIDDEN_AT_MS.store(now_ms(), Ordering::Relaxed);
                }
            });

            let for_tray = hub.clone();
            let quit = MenuItem::with_id(app, "quit", "Quit Headroom", true, None::<&str>)?;
            let tray = TrayIconBuilder::with_id("headroom")
                .title("…")
                .menu(&Menu::with_items(app, &[&quit])?)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    if event.id() == "quit" {
                        app.exit(0);
                    }
                })
                .on_tray_icon_event(move |_tray, event| {
                    let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, rect, .. } =
                        event
                    else {
                        return;
                    };
                    // The click that should close the panel blurs it first:
                    // without this it would hide and reopen.
                    if now_ms() - HIDDEN_AT_MS.load(Ordering::Relaxed) < 300 {
                        return;
                    }
                    let scale = panel.scale_factor().unwrap_or(1.0);
                    let at = rect.position.to_physical::<f64>(scale);
                    let size = rect.size.to_physical::<f64>(scale);
                    let width = panel.outer_size().map(|s| s.width as f64).unwrap_or(0.0);
                    let _ = panel
                        .set_position(PhysicalPosition::new(at.x + size.width / 2.0 - width / 2.0, at.y + size.height));
                    for_tray.nudge();
                    let _ = panel.show();
                    let _ = panel.set_focus();
                })
                .build(app)?;

            let hub = hub.clone();
            std::thread::spawn(move || {
                let mut shown = String::new();
                loop {
                    hub.tick();
                    hub.take_notices().iter().for_each(|text| notify(text));
                    let title = hub.title();
                    if title != shown {
                        let _ = tray.set_title(Some(&title));
                        shown = title;
                    }
                    // Short, so a pin clicked in the panel shows at once.
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("headroom failed to start");
}
