#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
use std::time::Duration;

use futures::StreamExt;
use gpui::{App, AppContext, Application, KeyBinding, Menu, MenuItem, actions};
use openpickle_desktop::{app::Shell, assets::Assets, backend, kakao_callback, ui};

mod apple_login;
mod kakao_login;

actions!(openpickle, [Quit]);

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first_arg = args.first().map(String::as_str);
    if first_arg == Some("--kakao-login") {
        std::process::exit(kakao_login::run());
    }
    if first_arg == Some("--apple-login") {
        if let Err(error) = apple_login::run_apple(&args[1..]) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    if first_arg == Some("--token-login") {
        if let Err(error) = apple_login::run_token(&args[1..]) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    // Windows starts a new process for each Kakao callback link. The pending sign-in lives in
    // the instance already running, so a link is useful only there.
    #[cfg(windows)]
    if let Some(link) = first_arg.and_then(kakao_callback::callback) {
        match kakao_callback::forward(&link) {
            Ok(()) => return,
            Err(kakao_callback::ForwardError::NoInstance) => {}
            Err(kakao_callback::ForwardError::Failed(error)) => {
                eprintln!("Could not pass the Kakao callback to OpenPickle: {error}");
                std::process::exit(1);
            }
        }
    }
    #[cfg(target_os = "linux")]
    if first_arg == Some("--reload-theme") {
        // Silent no-op when OpenPickle is not currently running (safe for Omarchy theme-set hooks).
        let _ = openpickle_desktop::kakao_linux::notify_theme_reload();
        return;
    }
    #[cfg(target_os = "linux")]
    if let Some(arg) = first_arg
        && openpickle_desktop::kakao_linux::is_kakao_callback(arg)
    {
        if let Err(error) = openpickle_desktop::kakao_linux::forward_callback(arg) {
            eprintln!("Could not forward Kakao callback to running OpenPickle: {error}");
            std::process::exit(1);
        }
        return;
    }

    // Load active Omarchy theme (or OPENPICKLE_OMARCHY_THEME override) before the first frame.
    let _ = openpickle_desktop::theme::reload_omarchy();

    // Started before GPUI so the cached conversation loads while the window is being created.
    let backend::Backend {
        commands,
        updates,
        stop,
    } = match backend::start() {
        Ok(backend) => backend,
        Err(backend::StartError::AlreadyRunning) => {
            eprintln!("OpenPickle is already running.");
            std::process::exit(1);
        }
        Err(backend::StartError::Store(error)) => {
            eprintln!("OpenPickle cannot use its data folder: {error}");
            std::process::exit(1);
        }
    };
    let callback_commands = commands.clone();
    let (callbacks, mut callback_urls) = futures::channel::mpsc::unbounded();
    #[cfg(windows)]
    if let Err(error) = kakao_callback::listen(callbacks.clone()) {
        eprintln!("OpenPickle cannot receive Kakao callbacks: {error}");
    }
    #[cfg(target_os = "linux")]
    let (linux_ipc_tx, mut linux_ipc_rx) = futures::channel::mpsc::unbounded();
    #[cfg(target_os = "linux")]
    let mut linux_kakao_listener =
        openpickle_desktop::kakao_linux::start_listener(linux_ipc_tx).ok();
    let app = Application::new().with_assets(Assets);
    app.on_open_urls(move |urls| {
        for url in urls {
            if let Some(url) = kakao_callback::callback(&url) {
                callbacks.unbounded_send(url).ok();
            }
        }
    });
    app.run(move |cx: &mut App| {
        ui::bind_keys(cx);
        cx.bind_keys([KeyBinding::new("secondary-q", Quit, None)]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        // Runs on every way out: the menu, the last window closing, the Dock, logging out.
        cx.on_app_quit(move |_| {
            #[cfg(target_os = "macos")]
            openpickle_desktop::asweb::cancel();
            #[cfg(target_os = "linux")]
            let _ = linux_kakao_listener.take();
            stop.stop();
            async {}
        })
        .detach();
        cx.set_menus(vec![Menu {
            name: "OpenPickle".into(),
            items: vec![MenuItem::action("Quit OpenPickle", Quit)],
        }]);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let main_window = cx
            .open_window(ui::window_options(cx), |window, cx| {
                cx.new(|cx| Shell::new(commands, updates, window, cx))
            })
            .expect("the main window");
        #[cfg(target_os = "linux")]
        {
            let ipc_commands = callback_commands.clone();
            cx.spawn(async move |cx| {
                while let Some(event) = linux_ipc_rx.next().await {
                    match event {
                        openpickle_desktop::kakao_linux::IpcEvent::KakaoCallback(url) => {
                            cx.update(|cx| {
                                cx.activate(true);
                                main_window
                                    .update(cx, |_, window, _| window.activate_window())
                                    .ok();
                            });
                            ipc_commands
                                .send(openpickle_desktop::protocol::Command::CompleteKakao {
                                    redirect_or_code: url,
                                })
                                .ok();
                        }
                        openpickle_desktop::kakao_linux::IpcEvent::ReloadTheme => {
                            if openpickle_desktop::theme::reload_omarchy() {
                                cx.update(|cx| cx.refresh_windows());
                            }
                        }
                    }
                }
            })
            .detach();
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let changed = cx
                        .background_executor()
                        .spawn(async { openpickle_desktop::theme::reload_omarchy() })
                        .await;
                    if changed {
                        cx.update(|cx| cx.refresh_windows());
                    }
                }
            })
            .detach();
        }
        cx.spawn(async move |cx| {
            while let Some(url) = callback_urls.next().await {
                // Return from the browser before exchanging the code, including on failure.
                cx.update(|cx| {
                    cx.activate(true);
                    main_window
                        .update(cx, |_, window, _| window.activate_window())
                        .ok();
                });
                callback_commands
                    .send(openpickle_desktop::protocol::Command::CompleteKakao {
                        redirect_or_code: url,
                    })
                    .ok();
            }
        })
        .detach();
        cx.activate(true);
    });
}
