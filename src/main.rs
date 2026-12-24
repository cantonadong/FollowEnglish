//! FollowEnglish: tray icon plus a loopback web server for the player page.
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod jobs;
mod media;
mod server;
mod store;
mod subs;
mod tray;
mod win;

use std::net::TcpListener;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR};

fn main() {
    let argument = std::env::args().nth(1);
    if argument.as_deref() == Some("--pick-video") {
        let owner = std::env::args().nth(2).and_then(|h| h.parse().ok()).unwrap_or(0);
        std::process::exit(win::pick_video(owner));
    }
    // Start quietly, e.g. from a startup shortcut.
    let quiet = argument.as_deref() == Some("--no-browser");
    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(4000);
    let url = format!("http://localhost:{port}");

    // The handle is kept open for the life of the process.
    unsafe { CreateMutexW(std::ptr::null(), 0, win::wide("Global\\FollowEnglish_SingleInstance_Mutex").as_ptr()) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        win::open_browser(&url);
        return;
    }
    win::refresh_search_path();

    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => listener,
        Err(error) => {
            let text = win::wide(&format!("无法启动本地服务，端口 {port} 可能被其他程序占用。\n\n{error}"));
            unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), win::wide("FollowEnglish").as_ptr(), MB_ICONERROR) };
            return;
        }
    };
    std::thread::spawn(move || server::serve(listener));
    // Browsers try ::1 first for localhost; a refused attempt delays every new connection.
    if let Ok(listener) = TcpListener::bind(("::1", port)) {
        std::thread::spawn(move || server::serve(listener));
    }
    if !quiet {
        win::open_browser(&url);
    }
    tray::run(url);
}