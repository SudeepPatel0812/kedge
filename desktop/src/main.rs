//! kedge-desktop: the native kedge app, built with GPUI (Zed's
//! GPU-accelerated Rust UI framework). It's a client of kedge's local API,
//! like Docker Desktop is a client of the Docker engine.

// No console window behind the app on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod api;
mod app;
mod model;
mod theme;

use gpui::*;
use gpui_component::Root;

fn main() {
    env_logger::init();
    Application::new().run(|cx: &mut App| {
        gpui_component::init(cx);
        theme::apply(cx);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        // The size of a default Windows Terminal window (120x30).
        let bounds = Bounds::centered(None, size(px(1113.), px(627.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("Kedge".into()), ..Default::default() }),
            app_id: Some("kedge".into()),
            window_min_size: Some(size(px(760.), px(500.))),
            ..Default::default()
        };
        cx.open_window(options, |window, cx| {
            let view = cx.new(|cx| app::KedgeApp::new(window, cx));
            cx.new(|cx| Root::new(view, window, cx))
        })
        .expect("couldn't open the Kedge window");
        cx.activate(true);
    });
}
