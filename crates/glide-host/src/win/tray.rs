//! Tray icon and the small settings window (WebView2).

use anyhow::Result;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon as WindowIcon, WindowBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE};
use windows::core::w;
use wry::{WebContext, WebViewBuilder};

const HTML: &str = include_str!("tray.html");

enum UserEvent {
    Status(Value),
    Error(String),
    Show,
    Menu(MenuEvent),
    Tray(TrayIconEvent),
}

pub fn run(show: bool) -> Result<()> {
    // Single instance: a second launch just brings the window forward.
    unsafe {
        // Held (never closed) for the life of the process.
        let _instance = CreateMutexW(None, true, w!("Local\\GlideTray"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\GlideTrayShow")) {
                let _ = SetEvent(ev);
            }
            return Ok(());
        }
    }
    let show_event = unsafe { CreateEventW(None, false, false, w!("Local\\GlideTrayShow"))? };

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    {
        let p = std::sync::Mutex::new(proxy.clone());
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            let _ = p.lock().unwrap().send_event(UserEvent::Menu(e));
        })));
        let p = std::sync::Mutex::new(proxy.clone());
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            let _ = p.lock().unwrap().send_event(UserEvent::Tray(e));
        }));
    }
    {
        let proxy = proxy.clone();
        let h = show_event.0 as isize;
        std::thread::spawn(move || loop {
            unsafe { WaitForSingleObject(windows::Win32::Foundation::HANDLE(h as _), INFINITE) };
            let _ = proxy.send_event(UserEvent::Show);
        });
    }

    let (rgba, size) = super::icon::render(32, false);
    let window = WindowBuilder::new()
        .with_title("Glide")
        .with_inner_size(LogicalSize::new(420.0, 600.0))
        .with_min_inner_size(LogicalSize::new(380.0, 520.0))
        .with_maximizable(false)
        .with_visible(show)
        .with_window_icon(WindowIcon::from_rgba(rgba.clone(), size, size).ok())
        .build(&event_loop)?;

    let data_dir = std::env::var("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir()).join("Glide").join("WebView");
    let mut context = WebContext::new(Some(data_dir));
    let ipc_proxy = proxy.clone();
    let dark = super::dark_mode();
    let webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_html(HTML)
        .with_background_color(if dark { (32, 32, 32, 255) } else { (243, 243, 243, 255) })
        .with_devtools(false)
        .with_ipc_handler(move |req| {
            let body = req.body().clone();
            let proxy = ipc_proxy.clone();
            std::thread::spawn(move || {
                let v: Value = serde_json::from_str(&body).unwrap_or(json!({}));
                match super::pipe::request(&v) {
                    Ok(resp) => {
                        if let Some(e) = resp.get("error").and_then(|e| e.as_str()) {
                            let _ = proxy.send_event(UserEvent::Error(e.to_string()));
                        } else {
                            let _ = proxy.send_event(UserEvent::Status(resp));
                        }
                    }
                    Err(_) => {
                        let _ = proxy.send_event(UserEvent::Error("Glide service isn't running.".into()));
                    }
                }
            });
        })
        .build(&window)?;

    let menu = Menu::new();
    let open_item = MenuItem::new("Open Glide", true, None);
    let disconnect_item = MenuItem::new("Disconnect", false, None);
    menu.append_items(&[&open_item, &disconnect_item, &PredefinedMenuItem::separator(), &MenuItem::with_id("quit", "Hide icon", true, None)])?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("Glide")
        .with_icon(Icon::from_rgba(rgba, size, size)?)
        .build()?;

    // Status poller.
    let visible = Arc::new(AtomicBool::new(show));
    {
        let proxy = proxy.clone();
        let visible = visible.clone();
        std::thread::spawn(move || loop {
            match super::pipe::request(&json!({"cmd": "status"})) {
                Ok(v) => {
                    let _ = proxy.send_event(UserEvent::Status(v));
                }
                Err(_) => {
                    let _ = proxy.send_event(UserEvent::Error("Glide service isn't running.".into()));
                }
            }
            std::thread::sleep(if visible.load(Ordering::Relaxed) { Duration::from_millis(1500) } else { Duration::from_secs(5) });
        });
    }

    let mut in_session = false;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        let show_window = |window: &tao::window::Window| {
            window.set_visible(true);
            window.set_minimized(false);
            window.set_focus();
            visible.store(true, Ordering::Relaxed);
        };
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                window.set_visible(false);
                visible.store(false, Ordering::Relaxed);
            }
            Event::UserEvent(UserEvent::Show) => show_window(&window),
            Event::UserEvent(UserEvent::Status(v)) => {
                if v.get("version").and_then(|x| x.as_str()).is_some_and(|ver| ver != glide_core::VERSION) {
                    // The service updated itself: restart the tray from the new executable.
                    super::relaunch_tray_after_exit();
                    *control_flow = ControlFlow::Exit;
                    return;
                }
                let session = v.get("session").filter(|s| !s.is_null());
                let now_in = session.is_some();
                let tip = match session.and_then(|s| s.get("name")).and_then(|n| n.as_str()) {
                    Some(name) => format!("Glide · Connected to {name}"),
                    None => format!("Glide · ID {}", v.get("id").and_then(|x| x.as_str()).unwrap_or("")),
                };
                let _ = tray.set_tooltip(Some(tip));
                if now_in != in_session {
                    in_session = now_in;
                    disconnect_item.set_enabled(now_in);
                    let (rgba, size) = super::icon::render(32, now_in);
                    if let Ok(icon) = Icon::from_rgba(rgba, size, size) {
                        let _ = tray.set_icon(Some(icon));
                    }
                }
                let _ = webview.evaluate_script(&format!("render({v})"));
            }
            Event::UserEvent(UserEvent::Error(e)) => {
                let _ = webview.evaluate_script(&format!("showError({})", json!(e)));
            }
            Event::UserEvent(UserEvent::Menu(ev)) => {
            if ev.id == open_item.id() {
                if !open_app() {
                    show_window(&window);
                }
            } else if ev.id == disconnect_item.id() {
                std::thread::spawn(|| {
                    let _ = super::pipe::request(&json!({"cmd": "disconnect"}));
                });
            } else if ev.id.0 == "quit" {
                *control_flow = ControlFlow::Exit;
            }
            }
            Event::UserEvent(UserEvent::Tray(ev)) => match ev {
                TrayIconEvent::Click { button: MouseButton::Left, button_state: tray_icon::MouseButtonState::Up, .. }
                | TrayIconEvent::DoubleClick { .. } => {
                    if !open_app() {
                        show_window(&window);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    });
}

/// The Glide app, where sharing is turned on: Settings › Sharing, when it's
/// installed for this person. False leaves it to this window.
fn open_app() -> bool {
    let Ok(base) = std::env::var("LOCALAPPDATA") else { return false };
    let exe = std::path::Path::new(&base).join(r"Programs\Glide Connect\GlideConnect.exe");
    exe.is_file() && std::process::Command::new(&exe).arg("--sharing").spawn().is_ok()
}
