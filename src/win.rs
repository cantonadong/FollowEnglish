//! Thin Win32 helpers (no extra crates).

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use windows_sys::Win32::Globalization::MultiByteToWideChar;
use windows_sys::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// UTF-16 BOM -> UTF-8 -> GB18030 fallback.
pub fn decode_text(b: &[u8]) -> String {
    if b.len() >= 2 && b[0] == 0xff && b[1] == 0xfe {
        let u: Vec<u16> = b[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&u);
    }
    if b.len() >= 2 && b[0] == 0xfe && b[1] == 0xff {
        let u: Vec<u16> = b[2..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&u);
    }
    if let Ok(s) = std::str::from_utf8(b) {
        return s.to_string();
    }
    unsafe {
        let n = MultiByteToWideChar(54936, 0, b.as_ptr(), b.len() as i32, std::ptr::null_mut(), 0);
        if n > 0 {
            let mut buf = vec![0u16; n as usize];
            MultiByteToWideChar(54936, 0, b.as_ptr(), b.len() as i32, buf.as_mut_ptr(), n);
            return String::from_utf16_lossy(&buf);
        }
    }
    String::from_utf8_lossy(b).into_owned()
}

/// Explorer can keep an old PATH after tools are installed; append the
/// persisted machine/user PATH so ffmpeg can be found.
pub fn refresh_search_path() {
    let mut paths = vec![std::env::var_os("PATH").unwrap_or_default()];
    for (root, key) in [
        (HKEY_LOCAL_MACHINE, "SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment"),
        (HKEY_CURRENT_USER, "Environment"),
    ] {
        if let Some(v) = read_reg_path(root, key) {
            paths.push(v);
        }
    }
    let joined = std::env::join_paths(paths.iter().flat_map(std::env::split_paths)).unwrap_or_default();
    std::env::set_var("PATH", joined);
}

fn read_reg_path(root: HKEY, key: &str) -> Option<OsString> {
    unsafe {
        let k = wide(key);
        let v = wide("Path");
        let mut size: u32 = 0;
        // RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ, expansion is done by RegGetValueW.
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
        if RegGetValueW(root, k.as_ptr(), v.as_ptr(), flags, std::ptr::null_mut(), std::ptr::null_mut(), &mut size) != 0 {
            return None;
        }
        let mut buf = vec![0u16; size as usize / 2 + 1];
        if RegGetValueW(root, k.as_ptr(), v.as_ptr(), flags, std::ptr::null_mut(), buf.as_mut_ptr() as _, &mut size) != 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(OsString::from_wide(&buf[..len]))
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hash = [0u8; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, std::ptr::null(), 0, data.as_ptr(), data.len() as u32, hash.as_mut_ptr(), 32) };
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// Ends the child when this process goes away, however that happens.
pub fn kill_with_us(child: &Child) {
    static JOB: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let job = *JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as _, std::mem::size_of_val(&info) as u32);
        job as usize
    });
    unsafe { AssignProcessToJobObject(job as _, child.as_raw_handle() as _) };
}

pub fn open_browser(url: &str) {
    let _ = Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).creation_flags(CREATE_NO_WINDOW).spawn();
}

const PICKED: &str = "VIDEO_PATH=";

/// Shows the file dialog in a short-lived child: it can be dismissed when the
/// page goes away, and shell extensions never stay loaded in this process.
pub fn pick_video_in_child(gone: impl Fn() -> bool) -> Result<Option<String>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let owner = unsafe { GetForegroundWindow() }; // the browser that asked
    let mut child = Command::new(exe)
        .args(["--pick-video", &(owner as usize).to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("无法打开视频选择窗口：{e}"))?;
    kill_with_us(&child);
    let mut stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut output = String::new();
        stdout.as_mut().map(|out| std::io::Read::read_to_string(out, &mut output));
        output
    });
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if gone() {
            let _ = child.kill();
            let _ = child.wait();
            // The killed dialog had disabled its owner.
            unsafe { EnableWindow(owner, 1) };
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    if !status.success() {
        return Err("无法打开视频选择窗口。".into());
    }
    let output = reader.join().unwrap_or_default();

    Ok(output.lines().find_map(|line| line.strip_prefix(PICKED)).map(str::to_string))
}

/// Child side of `pick_video_in_child`; returns the exit code.
pub fn pick_video(owner: usize) -> i32 {
    let filter = wide("Video files\0*.mp4;*.m4v;*.mov;*.avi;*.mkv;*.flv;*.webm;*.wmv\0");
    let title = wide("FollowEnglish - Open video");
    let mut file = vec![0u16; 32768];
    unsafe {
        let mut dialog: OPENFILENAMEW = std::mem::zeroed();
        dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        dialog.hwndOwner = owner as _;
        dialog.lpstrFilter = filter.as_ptr();
        dialog.lpstrFile = file.as_mut_ptr();
        dialog.nMaxFile = file.len() as u32;
        dialog.lpstrTitle = title.as_ptr();
        dialog.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
        if GetOpenFileNameW(&mut dialog) == 0 {
            return (CommDlgExtendedError() != 0) as i32;
        }
    }
    let end = file.iter().position(|&c| c == 0).unwrap_or(file.len());
    println!("{PICKED}{}", String::from_utf16_lossy(&file[..end]));
    0
}
