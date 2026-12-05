//! FerryMic 桌面 App：Tauri 外壳 + 进程内的 FerryMic 服务。
//! FerryMic desktop app: Tauri shell + the FerryMic service in-process.
//!
//! 启动流程：
//! Start-up:
//! 1. 单实例检查：已在运行则把旧窗口提到前台后退出（避免两份音频输出）。
//!    Single-instance check: if already running, focus that window and exit (avoids
//!    two audio outputs).
//! 2. 先亮出启动画面（`loading/splash.html`）：跟随系统深浅色，字母 i 的点跳一下。
//!    Show the splash first (`loading/splash.html`): it follows the system light/dark theme
//!    and the dot of the "i" hops once.
//! 3. 在专用线程上跑 tokio 运行时 + `soundbridge_server::run`（音频、热键、HTTP API）。
//!    Run a tokio runtime + `soundbridge_server::run` (audio, hotkeys, HTTP API) on a
//!    dedicated thread.
//! 4. 服务就绪后，用原生窗口打开 `http://127.0.0.1:<端口>`（先隐藏），界面与浏览器版完全
//!    相同；启动画面的动画播完后把它亮出来、关掉启动画面，同时创建托盘图标。
//!    Once ready, open `http://127.0.0.1:<port>` in a native window (hidden at first), same
//!    UI as the browser version; when the splash animation is over the window is revealed,
//!    the splash closes and the tray icon is created.
//!
//! 关闭窗口：按设置最小化到托盘 / 退出 / 询问。「询问」由界面里的对话框完成：外壳请服务
//! 端打开询问标记，界面轮询到后弹框，选好后经 HTTP 回调 [`WindowAction`]。
//! Closing the window: minimize to tray / quit / ask, per settings. "Ask" uses a
//! dialog in the UI: the shell raises a flag in the service, the UI picks it up while
//! polling and shows the dialog, and the answer comes back as a [`WindowAction`].
//!
//! 界面通过 HTTP 访问本机服务，不使用 Tauri IPC，因此无需开放任何 Tauri 权限。
//! The UI talks to the local service over HTTP, not Tauri IPC, so no Tauri
//! permissions need to be granted.

// 发布版不弹控制台窗口。No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use soundbridge_server::{
    CloseAction, Control, Hooks, ServerConfig, ServerInfo, Settings, WindowAction,
};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::{Color, DownloadEvent};
use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager, Url, WebviewUrl, WebviewWindowBuilder,
    WindowEvent,
};

/// 主窗口标签。Main window label.
const MAIN: &str = "main";
/// 启动画面动画播完后跳转的保留地址（`.invalid` 永不解析，导航会被外壳拦下）。
/// Reserved host the splash navigates to once its animation is over (`.invalid` never
/// resolves, and the shell intercepts the navigation).
const SPLASH_DONE_HOST: &str = "ferrymic-splash-done.invalid";
/// 托盘图标 id。Tray icon id.
const TRAY: &str = "tray";
/// 音效资源预览窗口标签。Sound-site preview window label.
const BROWSE: &str = "browse";
/// 预览窗口里的标题栏与网站两块网页。The title-bar and site webviews in the preview window.
const BROWSE_BAR: &str = "browse-bar";
const BROWSE_SITE: &str = "browse-site";
/// 自绘标题栏高度（逻辑像素）。Custom title bar height (logical px).
const BAR_HEIGHT: f64 = 38.0;
/// 默认主题色的色相（图标原图的主色）。Hue of the default accent (the icon's base hue).
const BASE_HUE: f32 = 246.1;

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    tauri::Builder::default()
        // 第二次启动：显示已有窗口。Second launch: show the existing window.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main(app);
        }))
        // 启动画面与主窗口的交接状态。Handover state between the splash and the main window.
        .manage(Startup::default())
        .setup(|app| {
            let handle = app.handle().clone();
            let hooks = Hooks {
                on_settings: Some(Arc::new({
                    let h = handle.clone();
                    move |s: &Settings| {
                        let (h2, accent, tint) = (h.clone(), s.accent.clone(), s.tint_app_icon);
                        let _ = h.run_on_main_thread(move || {
                            apply_icon(&h2, &accent, tint);
                            // 语言可能变了：重建托盘菜单。The language may have changed.
                            apply_tray_menu(&h2);
                        });
                    }
                })),
                on_window_action: Some(Arc::new({
                    let h = handle.clone();
                    move |a: WindowAction| {
                        let h2 = h.clone();
                        let _ = h.run_on_main_thread(move || match a {
                            WindowAction::Tray => hide_main(&h2),
                            WindowAction::Quit => h2.exit(0),
                        });
                    }
                })),
                on_open_url: Some(Arc::new({
                    let h = handle.clone();
                    move |url: String, title: String| {
                        // 建窗口会等主线程，放到单独线程里，不占用服务的线程。
                        // Building a window waits on the main thread; do it off the service threads.
                        let h = h.clone();
                        std::thread::spawn(move || {
                            if let Err(e) = open_browse_window(&h, &url, &title) {
                                log::warn!("无法打开预览窗口 can't open the preview window: {e}");
                            }
                        });
                    }
                })),
            };

            // 1. 主窗口直接打开在启动画面上，托盘一起建好。The main window opens on the
            //    splash page; the tray icon is created alongside it.
            build_window(&handle)?;
            build_tray(&handle)?;

            // 2. 服务在后台起，就绪后记下界面地址；启动画面的动画播完才换页。
            //    Start the service on a thread and remember the UI address once it is up; the
            //    page is swapped when the splash animation is over.
            let service = handle.clone();
            std::thread::spawn(move || {
                let info = start_server(hooks);
                let h = service;
                let main_thread = h.clone();
                let _ = h.run_on_main_thread(move || {
                    let target = match info {
                        Ok(info) => {
                            main_thread.manage(info.control.clone());
                            let s = info.control.settings();
                            apply_icon(&main_thread, &s.accent, s.tint_app_icon);
                            apply_tray_menu(&main_thread);
                            match info.local_url.parse() {
                                Ok(url) => Target::Ui(url),
                                Err(e) => {
                                    log::error!("服务地址无效 bad service url: {e}");
                                    Target::Error(e.to_string())
                                }
                            }
                        }
                        Err(e) => {
                            log::error!("服务启动失败 service failed to start: {e}");
                            Target::Error(e)
                        }
                    };
                    advance(&main_thread, Stage::Server(target));
                });
            });

            // 3. 保险：动画没播完也最多等 6 秒，别把启动画面卡在那儿。
            //    Safety net: wait at most 6 s for the animation, so the splash can't get stuck.
            let guard = handle.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(6));
                let h = guard;
                let main_thread = h.clone();
                let _ = h.run_on_main_thread(move || advance(&main_thread, Stage::Anim));
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            let WindowEvent::CloseRequested { api, .. } = event else {
                return;
            };
            // 只管主窗口；音效资源预览窗口直接关闭。Only the main window; the sound-site
            // preview window just closes.
            if window.label() != MAIN {
                return;
            }
            let app = window.app_handle();
            let Some(control) = app.try_state::<Control>() else {
                return; // 服务没起来：直接关闭。Service never started: just close.
            };
            match control.settings().close_action {
                CloseAction::Quit => app.exit(0),
                CloseAction::Tray => {
                    api.prevent_close();
                    hide_main(app);
                }
                CloseAction::Ask => {
                    // 第一次点：请界面弹框；询问还没回答时再点一次：直接退出。
                    // First click: ask the UI to prompt; clicking again while it's
                    // unanswered quits.
                    if control.request_close() {
                        app.exit(0);
                    } else {
                        api.prevent_close();
                    }
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("启动 Tauri 失败 failed to run Tauri");
}

/// 显示并聚焦主窗口。Show and focus the main window.
fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(MAIN) {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// 隐藏主窗口（音效与快捷键继续工作，托盘里可再打开）。
/// Hide the main window (sounds and hotkeys keep working; reopen from the tray).
fn hide_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(MAIN) {
        let _ = w.hide();
    }
}

/// 启动阶段的两件事。The two start-up events.
enum Stage {
    /// 服务就绪，主界面可以换上了。The service is ready; the UI can be swapped in.
    Server(Target),
    /// 启动画面的动画播完了。The splash animation is over.
    Anim,
}

/// 启动画面的动画播完后要换成什么。What replaces the splash once its animation is over.
enum Target {
    /// 主界面地址。The UI address.
    Ui(Url),
    /// 启动失败：换成内置错误页，带上原因。Start-up failed: swap in the bundled error page
    /// carrying the reason.
    Error(String),
}

/// 「服务就绪」与「动画播完」的交接状态。Handover state for "service ready" + "animation done".
#[derive(Default)]
struct Startup(Mutex<StartupInner>);

#[derive(Default)]
struct StartupInner {
    /// 服务的结果；还没起来时为空。The service result; empty until it is up.
    target: Option<Target>,
    /// 动画是否播完。Whether the animation has played.
    anim_done: bool,
}

/// 两件事都到齐了才把启动画面换成界面。必须在主线程调用（换页要主线程）。
/// Swap the splash for the UI only once both events have arrived. Must run on the main thread.
fn advance(app: &AppHandle, stage: Stage) {
    let Some(startup) = app.try_state::<Startup>() else {
        return;
    };
    let target = {
        let Ok(mut state) = startup.0.lock() else {
            return; // 锁中毒：换不了页，至少别崩。Poisoned: skip the swap instead of panicking.
        };
        match stage {
            Stage::Server(target) => state.target = Some(target),
            Stage::Anim => state.anim_done = true,
        }
        if !state.anim_done {
            return; // 动画还没播完。The animation hasn't finished yet.
        }
        // 两件事都到齐了才取出来。Only take it once both events are in.
        state.target.take()
    };
    let Some(target) = target else {
        return; // 服务还没起来。The service is not up yet.
    };
    let Some(main) = app.get_webview_window(MAIN) else {
        return;
    };
    match target {
        Target::Ui(url) => {
            if let Err(e) = main.navigate(url) {
                log::error!("无法切换到主界面 can't switch to the UI: {e}");
            }
        }
        // 用相对地址跳：资源协议自己会解析，不用拼 tauri:// 这种平台相关的地址。
        // Navigate by a relative address: the asset protocol resolves it, so no platform
        // specific tauri:// URL has to be built here.
        Target::Error(msg) => {
            let _ = main.eval(format!(
                "location.replace(\"index.html?error={}\")",
                error_query(&msg)
            ));
        }
    }
}

/// 建主窗口：直接打开在启动画面上，服务就绪且动画播完后换成界面。
/// Build the main window: it opens on the splash page and is swapped to the UI once the
/// service is ready and the animation is over.
fn build_window(app: &AppHandle) -> tauri::Result<()> {
    // 和界面同色（apps/web/src/style.css 的 --bg），第一帧就不会闪别的颜色。
    // Same colour the UI uses (--bg in apps/web/src/style.css) so the first frame is already
    // the right one.
    let dark = Color(13, 14, 18, 255);
    let light = Color(244, 245, 248, 255);
    let handle = app.clone();
    let window = WebviewWindowBuilder::new(app, MAIN, WebviewUrl::App("splash.html".into()))
        .title("FerryMic")
        .inner_size(1080.0, 700.0)
        .min_inner_size(760.0, 520.0)
        .center()
        .background_color(dark)
        // 关闭 Tauri 的文件拖放拦截，让网页自己处理拖入导入。
        // Disable Tauri's file-drop interception so the page handles drag-in import.
        .disable_drag_drop_handler()
        .on_navigation(move |url| {
            // 动画播完时页面跳到保留地址：拦下它，记下「动画结束」。
            // The page navigates to a reserved host when its animation is over: intercept it
            // and record "animation done". Everything else (the UI, the error page) passes.
            if url.host_str() != Some(SPLASH_DONE_HOST) {
                return true;
            }
            // 换页不在网页事件里做。The swap is kept out of the webview event.
            let h = handle.clone();
            std::thread::spawn(move || {
                let main_thread = h.clone();
                let _ = h.run_on_main_thread(move || advance(&main_thread, Stage::Anim));
            });
            false
        })
        .build()?;

    // 窗口底色换成系统对应的那个色，深色 / 浅色系统上都不会闪一帧。
    // Switch the base colour to the system's, so neither a dark nor a light system flashes.
    let dark_theme = matches!(window.theme(), Ok(tauri::Theme::Dark));
    let _ = window.set_background_color(Some(if dark_theme { dark } else { light }));
    Ok(())
}

/// 把错误信息转成查询参数里安全的字符。Turn the message into characters safe for a query
/// string.
fn error_query(msg: &str) -> String {
    msg.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// 创建托盘图标：单击打开窗口，菜单里有「打开」「退出」。
/// Create the tray icon: click to open the window; the menu has Open and Quit.
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    TrayIconBuilder::with_id(TRAY)
        .icon(base_icon())
        .tooltip("FerryMic")
        .menu(&tray_menu(app)?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_main(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

/// 音效资源网站的预览窗口：在 App 里浏览网站、试听，下载的音频文件直接存进音效库。
/// Preview window for sound sites: browse and listen inside the app; downloaded audio
/// files are saved straight into the sound library.
///
/// 窗口没有系统标题栏，由两块网页组成：上面是本地的标题栏（网站名、地址、在浏览器中打开、
/// 最小化 / 最大化 / 关闭），下面是网站本身。系统标题栏放不进自定义按钮，所以自己画。
/// The window has no system title bar and holds two webviews: a local title bar on top
/// (site name, address, open in browser, minimize / maximize / close) and the site
/// below. The system title bar can't host custom buttons, hence the custom one.
fn open_browse_window(app: &AppHandle, url: &str, name: &str) -> Result<(), String> {
    let parsed: tauri::Url = url.parse().map_err(|e| format!("{e}"))?;
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim_start_matches("www.")
        .to_string();
    let name = if name.is_empty() {
        host.clone()
    } else {
        name.to_string()
    };
    let window_title = format!("{name} - FerryMic");

    // 已打开：换网址并提到前台。Already open: navigate and bring to front.
    if let (Some(w), Some(site)) = (app.get_window(BROWSE), app.get_webview(BROWSE_SITE)) {
        site.navigate(parsed).map_err(|e| e.to_string())?;
        let _ = w.set_title(&window_title);
        if let Some(bar) = app.get_webview(BROWSE_BAR) {
            let _ = bar.eval(format!(
                "window.__ferrySetTitle({}, {})",
                js_str(&name),
                js_str(&host)
            ));
        }
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return Ok(());
    }

    let window = tauri::window::WindowBuilder::new(app, BROWSE)
        .title(&window_title)
        .inner_size(1100.0, 760.0)
        .min_inner_size(480.0, 360.0)
        .center()
        .decorations(false)
        .build()
        .map_err(|e| e.to_string())?;
    let (width, height) = logical_size(&window);

    // 标题栏：本地页面，只开放拖动和窗口按钮的权限（capabilities/preview-titlebar.json）。
    // Title bar: a local page with only drag and window-button permissions
    // (capabilities/preview-titlebar.json).
    let handle = app.clone();
    let bar =
        tauri::webview::WebviewBuilder::new(BROWSE_BAR, WebviewUrl::App("titlebar.html".into()))
            .initialization_script(format!(
                "window.__FERRY_INIT__ = {{ title: {}, host: {}, openTitle: {} }};",
                js_str(&name),
                js_str(&host),
                js_str(tr_open_in_browser())
            ))
            .on_navigation(move |url| {
                // 「在浏览器中打开」：跳到保留地址，拦下来，用系统浏览器打开网站当前的网址。
                // 取网址要等主线程，放到单独线程里。
                // "Open in browser": navigates to a reserved address; intercept it and open
                // the site's current URL in the system browser. Reading the URL waits on the
                // main thread, so do it on a separate thread.
                if url.host_str() != Some(OPEN_EXTERNAL_HOST) {
                    return true;
                }
                let handle = handle.clone();
                std::thread::spawn(move || {
                    let current = handle.get_webview(BROWSE_SITE).and_then(|w| w.url().ok());
                    if let Some(current) =
                        current.filter(|u| soundbridge_server::is_web_url(u.as_str()))
                    {
                        if let Err(e) = soundbridge_server::open_in_browser(current.as_str()) {
                            log::warn!("无法打开浏览器 can't open the browser: {e}");
                        }
                    }
                });
                false
            });
    window
        .add_child(
            bar,
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(width, BAR_HEIGHT),
        )
        .map_err(|e| e.to_string())?;

    // 网站：下载提示脚本（普通脚本，网页没有任何 Tauri 权限）；下载的音频存进音效库。
    // The site: the download-notice script (plain script; the page has no Tauri
    // permissions); downloaded audio goes into the library.
    let site = tauri::webview::WebviewBuilder::new(BROWSE_SITE, WebviewUrl::External(parsed))
        .initialization_script(PREVIEW_SCRIPT)
        .on_page_load(|webview, payload| {
            // 网站内跳转后更新标题栏里的地址。Update the address in the title bar.
            let host = payload
                .url()
                .host_str()
                .unwrap_or_default()
                .trim_start_matches("www.")
                .to_string();
            if let Some(bar) = webview.app_handle().get_webview(BROWSE_BAR) {
                let _ = bar.eval(format!("window.__ferrySetHost({})", js_str(&host)));
            }
        })
        .on_download(handle_download);
    window
        .add_child(
            site,
            LogicalPosition::new(0.0, BAR_HEIGHT),
            LogicalSize::new(width, (height - BAR_HEIGHT).max(1.0)),
        )
        .map_err(|e| e.to_string())?;

    // 窗口大小变化时，标题栏宽度跟着变、网站填满其余部分。
    // On resize the title bar follows the width and the site fills the rest.
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } = event {
            layout_browse_window(&handle);
        }
    });

    // 新窗口也跟随主题色图标。The new window follows the tinted icon too.
    if let Some(control) = app.try_state::<Control>() {
        let s = control.settings();
        let (h, accent, tint) = (app.clone(), s.accent, s.tint_app_icon);
        let _ = app.run_on_main_thread(move || apply_icon(&h, &accent, tint));
    }
    Ok(())
}

/// 窗口内容区的逻辑尺寸。The window's inner size in logical pixels.
fn logical_size(window: &tauri::Window) -> (f64, f64) {
    let scale = window.scale_factor().unwrap_or(1.0);
    window
        .inner_size()
        .map(|s| {
            let s = s.to_logical::<f64>(scale);
            (s.width, s.height)
        })
        .unwrap_or((1100.0, 760.0))
}

/// 按窗口大小摆放标题栏与网站。Lay out the title bar and the site for the window size.
fn layout_browse_window(app: &AppHandle) {
    let Some(window) = app.get_window(BROWSE) else {
        return;
    };
    let (width, height) = logical_size(&window);
    if let Some(bar) = app.get_webview(BROWSE_BAR) {
        let _ = bar.set_position(LogicalPosition::new(0.0, 0.0));
        let _ = bar.set_size(LogicalSize::new(width, BAR_HEIGHT));
    }
    if let Some(site) = app.get_webview(BROWSE_SITE) {
        let _ = site.set_position(LogicalPosition::new(0.0, BAR_HEIGHT));
        let _ = site.set_size(LogicalSize::new(width, (height - BAR_HEIGHT).max(1.0)));
    }
}

/// 预览窗口的下载：音频文件改存到音效库的「下载」文件夹，已有同名文件就不再重复下载；
/// 其它文件照常进系统下载目录。开始 / 完成 / 跳过 / 失败都在窗口里提示。
/// Downloads in the preview window: audio files go to the library's "Downloads" folder,
/// skipped when a file of the same name is already there; anything else goes to the
/// system downloads folder as usual. Start / finish / skip / failure show a notice.
fn handle_download(webview: tauri::Webview, event: DownloadEvent<'_>) -> bool {
    let en = soundbridge_server::i18n::is_en();
    let toast = |text: String, kind: &str| {
        let _ = webview.eval(format!(
            "window.__ferryToast && window.__ferryToast({}, {})",
            js_str(&text),
            js_str(kind)
        ));
    };
    match event {
        DownloadEvent::Requested { url, destination } => {
            let name = destination
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !soundbridge_server::is_audio_file(&name) {
                return true;
            }
            let Some(control) = webview.app_handle().try_state::<Control>() else {
                return true;
            };
            let dir = control.settings().library_root().join(download_folder());
            if dir.join(&name).exists() {
                toast(
                    if en {
                        format!("Already in your library, not downloaded again: {name}")
                    } else {
                        format!("音效库里已经有了，没有重复下载：{name}")
                    },
                    "warn",
                );
                // 取消后还会收到一次「失败」：记下来，别提示。
                // Cancelling still reports a "failure": remember it so it stays quiet.
                skipped_downloads().lock().unwrap().insert(url.to_string());
                return false;
            }
            if std::fs::create_dir_all(&dir).is_ok() {
                *destination = dir.join(&name);
                log::info!(
                    "下载到音效库 downloading into the library: {}",
                    destination.display()
                );
                toast(
                    if en {
                        format!("Downloading into your library… {name}")
                    } else {
                        format!("正在下载到音效库… {name}")
                    },
                    "",
                );
            }
            true
        }
        DownloadEvent::Finished { url, path, success } => {
            if skipped_downloads().lock().unwrap().remove(url.as_str()) {
                return true;
            }
            let name = path
                .as_deref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let in_library = path.as_deref().is_some_and(|p| {
                webview
                    .app_handle()
                    .try_state::<Control>()
                    .is_some_and(|c| p.starts_with(c.settings().library_root()))
            });
            let (text, kind) = match (success, in_library) {
                (true, true) => (
                    if en {
                        format!(
                            "Saved to the \"{}\" folder of your library: {name}",
                            download_folder()
                        )
                    } else {
                        format!("已存入音效库「{}」文件夹：{name}", download_folder())
                    },
                    "ok",
                ),
                (true, false) => (
                    if en {
                        format!("Downloaded (not audio, so not added to the library): {name}")
                    } else {
                        format!("已下载（不是音频，没有放进音效库）：{name}")
                    },
                    "",
                ),
                (false, _) => (
                    if en {
                        format!("Download failed: {name}")
                    } else {
                        format!("下载失败：{name}")
                    },
                    "warn",
                ),
            };
            toast(text, kind);
            // 主窗口马上重新扫描，新音效直接出现。The main window rescans right away.
            if success && in_library {
                if let Some(main) = webview.app_handle().get_webview_window(MAIN) {
                    let _ = main.eval("window.dispatchEvent(new Event('ferrymic:rescan'))");
                }
            }
            true
        }
        _ => true,
    }
}

/// 音效库里存放下载的文件夹名（按界面语言）。Library folder for downloads (UI language).
fn download_folder() -> &'static str {
    if soundbridge_server::i18n::is_en() {
        "Downloads"
    } else {
        "下载"
    }
}

/// 因已存在而跳过的下载（网址）。Downloads skipped because the file exists (by URL).
fn skipped_downloads() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static SKIPPED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    SKIPPED.get_or_init(Default::default)
}

/// 预览窗口注入的脚本。The script injected into the preview window.
const PREVIEW_SCRIPT: &str = include_str!("../preview/preview.js");
/// 「在浏览器中打开」按钮跳转的保留地址（.invalid 永远不会解析）。
/// Reserved host the "open in browser" button navigates to (.invalid never resolves).
const OPEN_EXTERNAL_HOST: &str = "ferrymic-open.invalid";

fn tr_open_in_browser() -> &'static str {
    if soundbridge_server::i18n::is_en() {
        "Open in browser"
    } else {
        "在浏览器中打开"
    }
}

/// 转成 JS 字符串字面量。Encode as a JS string literal.
fn js_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '<' => out.push_str("\\u003c"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 托盘菜单（按当前界面语言）。The tray menu (in the current UI language).
fn tray_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let en = soundbridge_server::i18n::is_en();
    let open_text = if en {
        "Open FerryMic"
    } else {
        "打开 FerryMic"
    };
    let quit_text = if en { "Quit" } else { "退出" };
    let open = MenuItem::with_id(app, "open", open_text, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", quit_text, true, None::<&str>)?;
    Menu::with_items(app, &[&open, &quit])
}

/// 按当前语言重建托盘菜单。Rebuild the tray menu in the current language.
fn apply_tray_menu(app: &AppHandle) {
    if let (Some(tray), Ok(menu)) = (app.tray_by_id(TRAY), tray_menu(app)) {
        let _ = tray.set_menu(Some(menu));
    }
}

/// 原始图标（紫蓝渐变 + 白色声波）。The original icon (violet-blue gradient + white bars).
fn base_icon() -> Image<'static> {
    tauri::include_image!("icons/icon.png")
}

/// 按主题色给窗口与托盘图标着色（关闭此选项时用原图）。
/// Tint the window and tray icons with the accent (the original when disabled).
fn apply_icon(app: &AppHandle, accent: &str, tint: bool) {
    let icon = if tint {
        tinted_icon(accent).unwrap_or_else(base_icon)
    } else {
        base_icon()
    };
    // 主窗口与预览窗口都换。Both the main and the preview window.
    for w in app.windows().values() {
        let _ = w.set_icon(icon.clone());
    }
    if let Some(tray) = app.tray_by_id(TRAY) {
        let _ = tray.set_icon(Some(icon));
    }
}

/// 把图标的色相整体旋转到主题色（白色、透明像素不变），保留原图的渐变。
/// Rotate the icon's hue to the accent (white and transparent pixels unchanged),
/// keeping the original gradient.
fn tinted_icon(accent: &str) -> Option<Image<'static>> {
    let target = hex_hue(accent)?;
    let delta = target - BASE_HUE;
    let base = base_icon();
    let mut rgba = base.rgba().to_vec();
    for px in rgba.as_chunks_mut::<4>().0 {
        if px[3] == 0 {
            continue;
        }
        let (h, s, l) = rgb_to_hsl(px[0], px[1], px[2]);
        if s < 0.08 {
            continue; // 白色声波柱。The white bars.
        }
        let (r, g, b) = hsl_to_rgb((h + delta).rem_euclid(360.0), s, l);
        px[0] = r;
        px[1] = g;
        px[2] = b;
    }
    Some(Image::new_owned(rgba, base.width(), base.height()))
}

/// `#rrggbb` 的色相（度）。Hue of `#rrggbb` in degrees.
fn hex_hue(hex: &str) -> Option<f32> {
    let n = u32::from_str_radix(hex.strip_prefix('#')?, 16).ok()?;
    let (h, _, _) = rgb_to_hsl((n >> 16) as u8, (n >> 8) as u8, n as u8);
    Some(h)
}

fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let (r, g, b) = (r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    if max == min {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if max == r {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
    let f = |n: f32| {
        let k = (n + h / 30.0) % 12.0;
        let a = s * l.min(1.0 - l);
        let c = l - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0);
        (c * 255.0).round().clamp(0.0, 255.0) as u8
    };
    (f(0.0), f(8.0), f(4.0))
}

/// 在后台线程启动服务，等待其就绪并返回地址与控制句柄。
/// Start the service on a background thread, wait until ready, and return its address
/// and control handle.
fn start_server(hooks: Hooks) -> Result<ServerInfo, String> {
    let (tx, rx) = mpsc::channel::<Result<ServerInfo, String>>();
    std::thread::Builder::new()
        .name("soundbridge-service".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            };
            let mut config = ServerConfig::from_env();
            // 默认端口被占用（如浏览器版在运行）时改用随机端口。
            // Use a random port if the default is taken (e.g. the browser version runs).
            config.port_fallback = true;
            config.hooks = hooks;
            let ready_tx = tx.clone();
            let result = rt.block_on(soundbridge_server::run(config, move |info| {
                let _ = ready_tx.send(Ok(info));
            }));
            if let Err(e) = result {
                let _ = tx.send(Err(format!("{e:#}")));
            }
        })
        .map_err(|e| e.to_string())?;
    rx.recv_timeout(Duration::from_secs(20))
        .map_err(|_| "服务启动超时 service start timed out".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_str_escapes_quotes_and_markup() {
        assert_eq!(js_str("a\"b\\c\n</script>"), r#""a\"b\\c\n\u003c/script>""#);
    }

    #[test]
    fn hue_round_trip() {
        let (h, s, l) = rgb_to_hsl(0x7b, 0x6c, 0xff);
        assert!((h - BASE_HUE).abs() < 0.5, "h={h}");
        assert_eq!(hsl_to_rgb(h, s, l), (0x7b, 0x6c, 0xff));
        assert!((hex_hue("#22c55e").unwrap() - 142.1).abs() < 1.0);
    }
}
