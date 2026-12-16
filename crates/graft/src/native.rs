//! Windows touches for Graft's own window frame (the icon in every size from
//! the exe's icon resource, rounded corners, a border matching the theme),
//! small Win32 helpers, and what macOS needs at start (the shell's PATH).

use egui::Color32;
use raw_window_handle::HasWindowHandle;

/// Apply to the main window once it exists, with a `border` color.
pub fn style_window(window: &impl HasWindowHandle, border: Color32) {
    let Ok(handle) = window.window_handle() else {
        return;
    };
    #[cfg(windows)]
    if let raw_window_handle::RawWindowHandle::Win32(h) = handle.as_raw() {
        win::style(h.hwnd.get() as _, border);
    }
    #[cfg(target_os = "macos")]
    if let raw_window_handle::RawWindowHandle::AppKit(h) = handle.as_raw() {
        mac_window::keep(h);
    }
    #[cfg(not(windows))]
    let _ = (handle, border);
}

/// Put macOS's window buttons on the line `y`, from the window's top. macOS
/// moves them back when it lays out its title bar: call every frame.
pub fn center_traffic_lights(y: f32) {
    #[cfg(target_os = "macos")]
    mac_window::center_lights(y.into());
    #[cfg(not(target_os = "macos"))]
    let _ = y;
}

/// Whether macOS moves the window when its title bar is dragged.
pub fn let_window_move(movable: bool) {
    #[cfg(target_os = "macos")]
    mac_window::let_move(movable);
    #[cfg(not(target_os = "macos"))]
    let _ = movable;
}

#[cfg(target_os = "macos")]
mod mac_window {
    use std::cell::RefCell;

    use objc2::rc::Retained;
    use objc2_app_kit::{NSView, NSWindow, NSWindowButton};
    use raw_window_handle::AppKitWindowHandle;

    thread_local! {
        /// The main window, on the main thread, where AppKit may be used.
        static WINDOW: RefCell<Option<Retained<NSWindow>>> = const { RefCell::new(None) };
    }

    /// The close button's distance from the window's left edge: a little
    /// more than macOS's own, as the buttons sit lower than it puts them.
    const LIGHTS_LEFT: f64 = 13.0;

    pub fn keep(handle: AppKitWindowHandle) {
        // SAFETY: the handle is the live view of the window eframe just
        // made, on the main thread.
        let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
        WINDOW.set(view.window());
    }

    pub fn let_move(movable: bool) {
        WINDOW.with_borrow(|window| {
            if let Some(window) = window
                && window.isMovable() != movable
            {
                window.setMovable(movable);
            }
        });
    }

    pub fn center_lights(y: f64) {
        WINDOW.with_borrow(|window| {
            let Some(window) = window else { return };
            let buttons = [
                NSWindowButton::CloseButton,
                NSWindowButton::MiniaturizeButton,
                NSWindowButton::ZoomButton,
            ]
            .map(|b| window.standardWindowButton(b));
            let Some(close) = &buttons[0] else { return };
            // The buttons are in the title bar, which is in a container at
            // the window's top. They only work inside it, so it becomes tall
            // enough to have them in its middle.
            // SAFETY: the views are alive; only their frames are read.
            let Some(bar) = (unsafe { close.superview().and_then(|v| v.superview()) }) else {
                return;
            };
            let mut frame = bar.frame();
            let height = 2.0 * y;
            if (frame.size.height - height).abs() > 0.1 {
                frame.origin.y += frame.size.height - height;
                frame.size.height = height;
                bar.setFrame(frame);
            }
            let right = LIGHTS_LEFT - close.frame().origin.x;
            for button in buttons.iter().flatten() {
                let frame = button.frame();
                let mut origin = frame.origin;
                origin.x += right;
                origin.y = (height - frame.size.height) / 2.0;
                if right.abs() > 0.1 || (origin.y - frame.origin.y).abs() > 0.1 {
                    button.setFrameOrigin(origin);
                }
            }
        });
    }
}

/// Color the window border, e.g. after a theme switch.
pub fn set_border(color: Color32) {
    #[cfg(windows)]
    win::set_border(color);
    #[cfg(not(windows))]
    let _ = color;
}

#[cfg(windows)]
mod win {
    use std::sync::atomic::{AtomicPtr, Ordering};

    use egui::Color32;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, SM_CXICON, SM_CXSMICON,
        SendMessageW, WM_SETICON,
    };

    /// `winresource` embeds `graft.ico` under this id (see build.rs).
    const ICON_ID: usize = 1;

    /// The main window, once styled.
    static WINDOW: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

    pub fn style(hwnd: HWND, border: Color32) {
        WINDOW.store(hwnd, Ordering::Relaxed);
        // SAFETY: plain Win32 calls on our own, live window. Failures (e.g.
        // no icon resource, or Windows 10 without these DWM attributes) only
        // leave the defaults in place.
        unsafe {
            let dpi = GetDpiForWindow(hwnd).max(96);
            let module = GetModuleHandleW(std::ptr::null());
            // Windows picks the best-matching image from the .ico for each
            // size, instead of shrinking one big bitmap (blurry title bar,
            // thin taskbar icon).
            for (kind, metric) in [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)] {
                let size = GetSystemMetricsForDpi(metric, dpi);
                let icon = LoadImageW(
                    module,
                    ICON_ID as *const u16,
                    IMAGE_ICON,
                    size,
                    size,
                    LR_DEFAULTCOLOR,
                );
                if !icon.is_null() {
                    SendMessageW(hwnd, WM_SETICON, kind as usize, icon as isize);
                }
            }
            let corners = DWMWCP_ROUND;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                (&raw const corners).cast(),
                size_of_val(&corners) as u32,
            );
        }
        set_border(border);
    }

    pub fn set_border(color: Color32) {
        let hwnd = WINDOW.load(Ordering::Relaxed);
        if hwnd.is_null() {
            return;
        }
        // A COLORREF is 0x00BBGGRR.
        let border = u32::from_le_bytes([color.r(), color.g(), color.b(), 0]);
        // SAFETY: as in `style`; the window lives as long as the app.
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR as u32,
                (&raw const border).cast(),
                size_of_val(&border) as u32,
            );
        }
    }
}

/// `text` as a NUL-terminated UTF-16 string, for Win32 calls.
#[cfg(windows)]
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// A message box for an error that happens before Graft has a window.
pub fn show_error(title: &str, text: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        let (title, text) = (wide(title), wide(text));
        // SAFETY: both strings are NUL-terminated and outlive the call.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    #[cfg(not(windows))]
    {
        tracing::error!("{title}: {text}");
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title(title)
            .set_description(text)
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
    }
}

/// Wait (up to 10 seconds) for the process `pid` to end.
pub fn wait_for_exit(pid: u32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        // SAFETY: plain Win32 calls; the handle is checked and closed.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if !handle.is_null() {
                WaitForSingleObject(handle, 10_000);
                CloseHandle(handle);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = pid;
}

/// Apps started from Finder or the Dock get a bare PATH (`/usr/bin:/bin:
/// /usr/sbin:/sbin`): git or git-lfs from Homebrew, what hooks run, the IDE
/// and AI commands would not be found. Take PATH from the user's login
/// shell, as Terminal has it. Started from a terminal, PATH is that already.
///
/// Call first thing in `main`, before any other thread exists.
#[cfg(target_os = "macos")]
pub fn take_login_shell_path() {
    if std::env::var_os("TERM").is_some() {
        return;
    }
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/zsh".into());
    let timeout = std::time::Duration::from_secs(3);
    match mac::login_shell_path(std::path::Path::new(&shell), timeout) {
        Some(path) => {
            // SAFETY: no other thread exists yet to read the environment.
            unsafe { std::env::set_var("PATH", path) };
        }
        None => tracing::warn!("Could not read PATH from {}", shell.display()),
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// Around PATH in the shell's output, which may hold greetings too.
    const MARK: &str = "_GRAFT_PATH_";

    /// PATH as `shell` has it, started as a login shell that reads the
    /// user's settings, or `None` if it fails or takes longer than `timeout`.
    pub fn login_shell_path(shell: &Path, timeout: Duration) -> Option<OsString> {
        // A file, not a pipe: something the shell starts in the background
        // could hold a pipe open long after the shell is done.
        let out = std::env::temp_dir().join(format!("graft-path-{}", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let file = std::fs::File::create_new(&out).ok()?;
        let script = format!("printf '%s%s%s' {MARK} \"$PATH\" {MARK}");
        let child = Command::new(shell)
            .args(["-l", "-i", "-c", &script])
            .stdin(Stdio::null())
            .stdout(file)
            .stderr(Stdio::null())
            .spawn();
        let finished = child.ok().is_some_and(|mut child| {
            let start = Instant::now();
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return true,
                    Ok(None) if start.elapsed() < timeout => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return false;
                    }
                }
            }
        });
        let bytes = std::fs::read(&out);
        let _ = std::fs::remove_file(&out);
        if !finished {
            return None;
        }
        between_marks(&bytes.ok()?)
    }

    fn between_marks(out: &[u8]) -> Option<OsString> {
        let mark = MARK.as_bytes();
        let find = |from: usize| {
            out.get(from..)?
                .windows(mark.len())
                .position(|w| w == mark)
                .map(|i| from + i)
        };
        let start = find(0)? + mark.len();
        let end = find(start)?;
        let path = &out[start..end];
        (!path.is_empty()).then(|| std::ffi::OsStr::from_bytes(path).to_owned())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A stand-in for the user's shell: a script that ignores how it is
        /// called and runs `body`.
        fn shell(dir: &Path, body: &str) -> std::path::PathBuf {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join("shell");
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        /// What a login shell prints around PATH (a greeting, say) is left
        /// out; one that hangs or fails gives nothing, in time.
        #[test]
        fn path_comes_from_the_login_shell() {
            let dir = tempfile::tempdir().unwrap();
            let print =
                format!("echo Welcome; printf '%s%s%s' {MARK} '/opt/x/bin:/usr/bin' {MARK}");
            let read = |body: &str| {
                let start = Instant::now();
                let path = login_shell_path(&shell(dir.path(), body), Duration::from_millis(500));
                assert!(start.elapsed() < Duration::from_secs(5), "{body}");
                path
            };
            assert_eq!(read(&print), Some("/opt/x/bin:/usr/bin".into()));
            // Something it left running in the background still has the output.
            assert_eq!(
                read(&format!("(sleep 5) & {print}")),
                Some("/opt/x/bin:/usr/bin".into())
            );
            assert_eq!(read("sleep 5"), None);
            assert_eq!(read("echo no marks"), None);
            assert_eq!(read("exit 1"), None);
        }
    }
}
