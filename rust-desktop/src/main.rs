// SPDX-License-Identifier: GPL-3.0-only
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use anyhow::{Context, Result};
use hongguo_desktop::{library, server};

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        #[cfg(target_os = "windows")]
        if std::env::args_os().nth(1).is_none() {
            show_start_error(&error.to_string());
        }
        std::process::exit(1);
    }
}

#[cfg(target_os = "windows")]
fn show_start_error(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

    let title: Vec<u16> = "红果短剧".encode_utf16().chain([0]).collect();
    let message: Vec<u16> = message.encode_utf16().chain([0]).collect();
    // Both strings are terminated and stay alive until the dialog closes.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_ICONERROR | MB_OK,
        );
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("hongguo-desktop {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!(
            "hongguo-desktop [--serve] [--listen <ADDR>] [--disable-gpu] [--version]\n             --serve          仅启动 Web 服务，不打开桌面窗口\n             --listen <ADDR>  指定监听地址并以根路径提供 Web 服务（如 0.0.0.0:7701）\n             --disable-gpu    在 Windows 上禁用 WebView2 硬件加速（用于排查窗口黑屏）"
        );
        return Ok(());
    }
    let mut serve = false;
    let mut listen_arg: Option<String> = None;
    let mut disable_gpu = std::env::var("HONGGUO_DISABLE_GPU")
        .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "TRUE"));
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--serve" => serve = true,
            "--disable-gpu" => disable_gpu = true,
            "--listen" => {
                let value = iter
                    .next()
                    .context("--listen 需要指定监听地址，例如 0.0.0.0:7701")?;
                listen_arg = Some(value.clone());
                serve = true;
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--listen=") {
                    if value.trim().is_empty() {
                        anyhow::bail!("--listen 需要指定监听地址，例如 0.0.0.0:7701");
                    }
                    listen_arg = Some(value.to_owned());
                    serve = true;
                } else {
                    anyhow::bail!("未知参数，请使用 --help");
                }
            }
        }
    }
    if listen_arg.is_none() && serve {
        listen_arg = std::env::var("HONGGUO_LISTEN")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
    }
    let listen = listen_arg
        .map(|value| {
            value
                .parse::<std::net::SocketAddr>()
                .with_context(|| format!("监听地址无效：{value}（请使用如 0.0.0.0:7701 的格式）"))
        })
        .transpose()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("无法启动异步运行时")?;
    let data_dir = library::data_directory()?;
    let server = match listen {
        Some(addr) => runtime.block_on(server::start_with_listen(&data_dir, addr))?,
        None => runtime.block_on(server::start(&data_dir))?,
    };
    if serve {
        println!("{}", server.url);
        runtime.block_on(wait_for_shutdown())?;
    } else {
        desktop(runtime, server, data_dir, disable_gpu)?;
    }
    Ok(())
}

async fn wait_for_shutdown() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).context("注册 SIGTERM 信号失败")?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => res.context("等待退出信号失败")?,
            _ = terminate.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.context("等待退出信号失败")
    }
}

#[cfg(all(feature = "desktop", any(target_os = "windows", target_os = "macos")))]
fn desktop(
    runtime: tokio::runtime::Runtime,
    server: server::RunningServer,
    data_dir: std::path::PathBuf,
    disable_gpu: bool,
) -> Result<()> {
    use tao::{
        dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
        event::{Event, WindowEvent},
        event_loop::{ControlFlow, EventLoopBuilder},
        window::{Fullscreen, Theme, WindowBuilder},
    };
    use wry::{NewWindowResponse, WebViewBuilder};

    enum DesktopEvent {
        Fullscreen(bool),
        Mini { enabled: bool, portrait: bool },
        SyncState,
    }

    // 网页里的全屏与小窗按钮通过 IPC 通知原生窗口，由 tao 接管真正的窗口状态。
    let event_loop = EventLoopBuilder::<DesktopEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("hongguoTV")
        .with_theme(Some(Theme::Dark))
        .with_background_color((17, 19, 23, 255))
        .with_inner_size(LogicalSize::new(1180.0, 800.0))
        .with_min_inner_size(LogicalSize::new(700.0, 525.0))
        .build(&event_loop)
        .context("无法创建红果窗口")?;
    let scope = server
        .url
        .strip_suffix("index.html")
        .unwrap_or(&server.url)
        .to_owned();
    let downloads = scope.clone();
    #[cfg(target_os = "windows")]
    let mut web_context = {
        let webview_dir = data_dir.join("WebView2");
        std::fs::create_dir_all(&webview_dir).context("无法创建 WebView2 数据目录")?;
        wry::WebContext::new(Some(webview_dir))
    };
    #[cfg(target_os = "windows")]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        let builder = WebViewBuilder::new_with_web_context(&mut web_context);
        if disable_gpu {
            builder.with_additional_browser_args(
                "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --autoplay-policy=no-user-gesture-required --disable-gpu",
            )
        } else {
            builder
        }
    };
    #[cfg(not(target_os = "windows"))]
    let builder = {
        let _ = (&data_dir, disable_gpu);
        WebViewBuilder::new()
    };
    #[cfg(target_os = "windows")]
    let webview_error = "无法启动系统 WebView2，请确认已安装 Microsoft Edge WebView2 运行时";
    #[cfg(not(target_os = "windows"))]
    let webview_error = "无法启动系统 WebView";
    #[cfg(target_os = "macos")]
    install_macos_menu();
    let webview = builder
        .with_background_color((17, 19, 23, 255))
        .with_clipboard(true)
        .with_url(&server.url)
        .with_navigation_handler(move |url| url.starts_with(&scope))
        .with_ipc_handler(move |request| {
            let Ok(message) = serde_json::from_str::<serde_json::Value>(request.body()) else {
                return;
            };
            let event = match message.get("type").and_then(serde_json::Value::as_str) {
                Some("fullscreen") => {
                    let Some(value) = message.get("value").and_then(serde_json::Value::as_bool)
                    else {
                        return;
                    };
                    DesktopEvent::Fullscreen(value)
                }
                Some("mini") => {
                    let Some(enabled) = message.get("value").and_then(serde_json::Value::as_bool)
                    else {
                        return;
                    };
                    let portrait = message
                        .get("portrait")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(true);
                    DesktopEvent::Mini { enabled, portrait }
                }
                Some("fullscreen-state" | "mini-state") => DesktopEvent::SyncState,
                _ => return,
            };
            let _ = proxy.send_event(event);
        })
        .with_new_window_req_handler(move |url, _| {
            if hongguo_desktop::catalog::is_official_player_url(&url)
                || hongguo_desktop::updates::is_project_url(&url)
                || hongguo_desktop::updates::is_local_download(&url, &downloads)
            {
                std::thread::spawn(move || open_external(&url));
            }
            NewWindowResponse::Deny
        })
        .build(&window)
        .context(webview_error)?;
    let mut reported_fullscreen = false;
    let mut reported_mini = false;
    let mut mini_mode = false;
    let mut saved_bounds: Option<(Option<PhysicalPosition<i32>>, PhysicalSize<u32>)> = None;
    let restore_normal_window =
        |window: &tao::window::Window,
         saved: &mut Option<(Option<PhysicalPosition<i32>>, PhysicalSize<u32>)>| {
            window.set_always_on_top(false);
            window.set_min_inner_size(Some(LogicalSize::new(700.0, 525.0)));
            if let Some((pos, size)) = saved.take() {
                window.set_inner_size(size);
                if let Some(pos) = pos {
                    window.set_outer_position(pos);
                }
            } else {
                window.set_inner_size(LogicalSize::new(1180.0, 800.0));
            }
        };
    event_loop.run(move |event, _, flow| {
        #[cfg(target_os = "windows")]
        let _keep_alive = (&runtime, &server, &window, &webview, &web_context);
        #[cfg(not(target_os = "windows"))]
        let _keep_alive = (&runtime, &server, &window, &webview);
        *flow = ControlFlow::Wait;
        let sync_requested = matches!(&event, Event::UserEvent(DesktopEvent::SyncState));
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *flow = ControlFlow::Exit,
            Event::UserEvent(DesktopEvent::Fullscreen(full)) => {
                if full {
                    if mini_mode {
                        mini_mode = false;
                        restore_normal_window(&window, &mut saved_bounds);
                    } else if window.fullscreen().is_none() {
                        saved_bounds = Some((window.outer_position().ok(), window.inner_size()));
                    }
                    window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                } else {
                    window.set_fullscreen(None);
                }
            }
            Event::UserEvent(DesktopEvent::Mini { enabled, portrait }) => {
                if enabled && !mini_mode {
                    if window.fullscreen().is_some() {
                        window.set_fullscreen(None);
                    } else {
                        saved_bounds = Some((window.outer_position().ok(), window.inner_size()));
                    }
                    let mini_logical = if portrait {
                        LogicalSize::new(320.0, 560.0)
                    } else {
                        LogicalSize::new(480.0, 270.0)
                    };
                    window.set_min_inner_size(Some(LogicalSize::new(220.0, 220.0)));
                    window.set_inner_size(mini_logical);
                    let scale = window.scale_factor();
                    let mini_phys = mini_logical.to_physical::<u32>(scale);
                    if let Some(monitor) = window.current_monitor() {
                        let mon_pos = monitor.position();
                        let mon_size = monitor.size();
                        let margin_x = (28.0 * scale).round() as i32;
                        let margin_y = (64.0 * scale).round() as i32;
                        let x = mon_pos.x
                            + (mon_size.width as i32 - mini_phys.width as i32 - margin_x).max(0);
                        let y = mon_pos.y
                            + (mon_size.height as i32 - mini_phys.height as i32 - margin_y).max(0);
                        window.set_outer_position(PhysicalPosition::new(x, y));
                    }
                    window.set_always_on_top(true);
                    mini_mode = true;
                } else if !enabled && mini_mode {
                    mini_mode = false;
                    restore_normal_window(&window, &mut saved_bounds);
                }
            }
            _ => {}
        }
        // 系统按钮也能切换全屏，页面必须跟随窗口的实际状态。
        let full = window.fullscreen().is_some();
        if full && mini_mode {
            mini_mode = false;
            window.set_always_on_top(false);
            window.set_min_inner_size(Some(LogicalSize::new(700.0, 525.0)));
        }
        if sync_requested || full != reported_fullscreen {
            let script = format!(
                "window.dispatchEvent(new CustomEvent('hongguo:fullscreenchange', {{ detail: {full} }}));"
            );
            match webview.evaluate_script(&script) {
                Ok(()) => reported_fullscreen = full,
                Err(error) => eprintln!("同步全屏状态失败：{error}"),
            }
        }
        if sync_requested || mini_mode != reported_mini {
            let script = format!(
                "window.dispatchEvent(new CustomEvent('hongguo:minichange', {{ detail: {mini_mode} }}));"
            );
            match webview.evaluate_script(&script) {
                Ok(()) => reported_mini = mini_mode,
                Err(error) => eprintln!("同步小窗状态失败：{error}"),
            }
        }
    })
}

#[cfg(all(feature = "desktop", target_os = "macos"))]
fn install_macos_menu() {
    use objc2::{MainThreadMarker, runtime::Sel, sel};
    use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let menubar = NSMenu::new(mtm);

    // Application menu (Hide Cmd+H, Quit Cmd+Q).
    let app_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("hongguoTV"));
    // Standard AppKit responder selectors for hide: and terminate:.
    let hide_item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc(),
            &NSString::from_str("隐藏 hongguoTV"),
            Some(sel!(hide:)),
            &NSString::from_str("h"),
        )
    };
    app_menu.addItem(&hide_item);
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    let quit_item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc(),
            &NSString::from_str("退出 hongguoTV"),
            Some(sel!(terminate:)),
            &NSString::from_str("q"),
        )
    };
    app_menu.addItem(&quit_item);
    app_item.setSubmenu(Some(&app_menu));
    menubar.addItem(&app_item);

    // Edit menu so WKWebView receives Cmd+C/V/X/A/Z clipboard and editing shortcuts.
    let edit_item = NSMenuItem::new(mtm);
    let edit_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("编辑"));
    let add_edit = |title: &str, action: Sel, key: &str, shift: bool| {
        // Standard NSResponder editing selectors handled by the active WKWebView.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            )
        };
        if shift {
            item.setKeyEquivalentModifierMask(
                NSEventModifierFlags::Command | NSEventModifierFlags::Shift,
            );
        }
        edit_menu.addItem(&item);
    };
    add_edit("撤销", sel!(undo:), "z", false);
    add_edit("重做", sel!(redo:), "z", true);
    edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_edit("剪切", sel!(cut:), "x", false);
    add_edit("拷贝", sel!(copy:), "c", false);
    add_edit("粘贴", sel!(paste:), "v", false);
    add_edit("全选", sel!(selectAll:), "a", false);
    edit_item.setSubmenu(Some(&edit_menu));
    menubar.addItem(&edit_item);

    app.setMainMenu(Some(&menubar));
}

#[cfg(all(feature = "desktop", any(target_os = "macos", target_os = "windows")))]
fn open_external(url: &str) {
    #[cfg(target_os = "macos")]
    let command = "/usr/bin/open";
    #[cfg(target_os = "windows")]
    let command = "explorer.exe";
    if std::process::Command::new(command)
        .arg(url)
        .status()
        .is_err()
    {
        eprintln!("无法打开外部页面");
    }
}

#[cfg(not(all(feature = "desktop", any(target_os = "windows", target_os = "macos"))))]
fn desktop(
    _runtime: tokio::runtime::Runtime,
    _server: server::RunningServer,
    _data_dir: std::path::PathBuf,
    _disable_gpu: bool,
) -> Result<()> {
    anyhow::bail!("当前构建仅支持 --serve，桌面窗口需要 macOS 或 Windows")
}
