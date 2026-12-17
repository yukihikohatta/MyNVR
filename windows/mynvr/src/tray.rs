//! An icon next to the clock for MyNVR running in the background.
//!
//! MyNVR.exe has no console. It starts the launcher in a console without a
//! window, like console_main does, and the services share that console, so
//! none of them opens a window. Clicking the icon opens the web UI in a
//! window of its own, and its menu also opens the log and stops MyNVR, by
//! closing the stdin of the launcher. The icon stays until the launcher has
//! stopped, then this process exits.

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
};
use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows_sys::Win32::System::Threading::SetProcessShutdownParameters;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_REALTIME, NIF_SHOWTIP, NIF_TIP, NIIF_RESPECT_QUIET_TIME,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
    Shell_NotifyIconW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::launcher::{launcher_command, launcher_running, start_hidden};
use crate::paths::{native, paths};
use crate::settings::{GatewaySettings, read_gateway_settings};
use crate::win::{self, wide};

/// Held while an icon runs, so that starting MyNVR.exe again opens the web
/// UI instead of a second MyNVR
const TRAY_MUTEX: &str = "Local\\MyNVRWindowsTray";

/// How long signing out or shutting down waits for MyNVR to stop
const END_SESSION_STOP_SECONDS: u64 = 30;

/// Above the default of 0x280, so that Windows asks this process to end
/// before the services when it signs out or shuts down
const SHUTDOWN_LEVEL: u32 = 0x300;

/// Browsers that open a page as an app, in a window without tabs or an
/// address bar. Chrome comes first because it plays H.265 recordings with the
/// decoder of the graphics card, which Edge on Windows 10 does only with the
/// HEVC Video Extensions from the Microsoft Store.
const APP_BROWSERS: [&str; 2] = ["chrome.exe", "msedge.exe"];
const APP_PATHS_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths";

/// How often to ask whether MyNVR has started, and for how long, before the
/// window opens anyway
const WEB_UI_CHECK_SECONDS: u64 = 1;
const WEB_UI_WAIT_SECONDS: u64 = 180;
/// Set while a window waits for MyNVR to start
static WAITING_TO_OPEN: AtomicBool = AtomicBool::new(false);

const RUNNING_COLOR: (u8, u8, u8) = (59, 130, 246);
const STOPPING_COLOR: (u8, u8, u8) = (156, 163, 175);

// the items of the menu
const ID_OPEN: usize = 1;
const ID_LOG: usize = 2;
const ID_STOP: usize = 3;

// from the icon, and from the thread that waits for the launcher
const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_LAUNCHER_EXITED: u32 = WM_APP + 2;
const NIN_SELECT: u32 = WM_USER;
const NIN_KEYSELECT: u32 = WM_USER + 1;
const NIN_BALLOONUSERCLICK: u32 = WM_USER + 5;
const ICON_RESOURCE_VERSION: u32 = 0x0003_0000;

/// Whether a point of the unit square, y downward, is in the camera glyph.
fn in_camera(u: f64, v: f64) -> bool {
    // the body, a rectangle with rounded corners
    let (left, top, right, bottom, radius) = (0.04, 0.22, 0.66, 0.78, 0.12);

    if (left..=right).contains(&u) && (top..=bottom).contains(&v) {
        let dx = (left + radius - u).max(0.0).max(u - right + radius);
        let dy = (top + radius - v).max(0.0).max(v - bottom + radius);

        if dx * dx + dy * dy <= radius * radius {
            return true;
        }
    }

    // the lens, a trapezoid that widens to the right, its corners clockwise
    let corners = [(0.6, 0.4), (0.96, 0.2), (0.96, 0.8), (0.6, 0.6)];
    (0..4).all(|i| {
        let (x1, y1) = corners[i];
        let (x2, y2) = corners[(i + 1) % 4];
        (x2 - x1) * (v - y1) - (y2 - y1) * (u - x1) >= 0.0
    })
}

/// The camera glyph as an icon image, as CreateIconFromResourceEx takes it.
///
/// That is a BITMAPINFOHEADER of twice the height, the 32 bit pixels with
/// their alpha from the bottom row up, and the 1 bit AND mask, which is set
/// where the image is transparent.
pub fn camera_icon_bits(size: usize, (red, green, blue): (u8, u8, u8)) -> Vec<u8> {
    // per pixel in each direction, for smooth edges
    let samples = 4;
    let mask_stride = size.div_ceil(32) * 4;
    let mut pixels = Vec::with_capacity(size * size * 4);
    let mut mask = Vec::with_capacity(mask_stride * size);

    for y in (0..size).rev() {
        let mut mask_row = vec![0u8; mask_stride];

        for x in 0..size {
            let mut covered = 0;

            for i in 0..samples {
                for j in 0..samples {
                    let u = (x as f64 + (i as f64 + 0.5) / samples as f64) / size as f64;
                    let v = (y as f64 + (j as f64 + 0.5) / samples as f64) / size as f64;

                    if in_camera(u, v) {
                        covered += 1;
                    }
                }
            }

            let alpha = (255.0 * covered as f64 / (samples * samples) as f64).round() as u8;
            pixels.extend_from_slice(&[blue, green, red, alpha]);

            if alpha == 0 {
                mask_row[x / 8] |= 0x80 >> (x % 8);
            }
        }

        mask.extend(mask_row);
    }

    let mut header = Vec::with_capacity(40);

    for value in [40i32, size as i32, 2 * size as i32] {
        header.extend_from_slice(&value.to_le_bytes());
    }

    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&32u16.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&((pixels.len() + mask.len()) as u32).to_le_bytes());

    for _ in 0..4 {
        header.extend_from_slice(&0u32.to_le_bytes());
    }

    [header, pixels, mask].concat()
}

/// An icon of the camera glyph, for DestroyIcon to free.
fn create_icon(size: usize, color: (u8, u8, u8)) -> HICON {
    let bits = camera_icon_bits(size, color);
    unsafe {
        CreateIconFromResourceEx(
            bits.as_ptr(),
            bits.len() as u32,
            1,
            ICON_RESOURCE_VERSION,
            size as i32,
            size as i32,
            0,
        )
    }
}

/// A string value of the registry.
fn registry_string(root: HKEY, key: &str) -> Option<String> {
    let key = wide(key);
    let mut buffer = vec![0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            null(),
            RRF_RT_REG_SZ,
            null_mut(),
            buffer.as_mut_ptr() as *mut c_void,
            &mut size,
        )
    };

    if status != 0 {
        return None;
    }

    let length = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..length]))
}

/// The path of a browser that can show a page as an app, Chrome first.
pub fn find_app_browser() -> Option<String> {
    for exe in APP_BROWSERS {
        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            if let Some(path) = registry_string(root, &format!("{APP_PATHS_KEY}\\{exe}")) {
                let path = path.trim_matches('"').to_string();

                if Path::new(&path).is_file() {
                    return Some(path);
                }
            }
        }
    }

    None
}

/// The profile of the app window in this browser, as each keeps its own.
pub fn app_window_profile_dir(browser: &str) -> String {
    let name = Path::new(browser)
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    native(&format!("{}/app-windows/{name}", paths().data_dir))
}

/// The address the app window opens: the internal port, if it is local.
///
/// That port has no TLS, so the window needs no exception for the self
/// signed certificate of the external port, which Chrome and Edge would only
/// take as a command line flag that shows a warning bar. It also has no
/// login, so it is used only while it is bound to loopback or every address,
/// which this computer reaches on loopback too.
pub fn app_window_url(settings: &GatewaySettings) -> String {
    let internal = settings.internal();
    let host = &internal.hosts[0];

    if host == "0.0.0.0" || host == "localhost" || host.starts_with("127.") {
        return format!("http://127.0.0.1:{}{}", internal.port, settings.base_path);
    }

    settings.web_ui_url()
}

/// The command that opens the web UI in a window of its own.
///
/// The window has a profile of its own in each browser, so it neither mixes
/// with the browser the user has open nor shares its tabs.
pub fn app_window_command(browser: &str, settings: &GatewaySettings) -> Vec<String> {
    vec![
        browser.to_string(),
        format!("--app={}", app_window_url(settings)),
        format!("--user-data-dir={}", app_window_profile_dir(browser)),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
    ]
}

/// Whether MyNVR answers on the internal port, as it does once started.
///
/// The gateway starts first and answers with an error until then, which a
/// page opened in the meantime does not recover from.
pub fn web_ui_ready(settings: &GatewaySettings) -> bool {
    let url = app_window_url(settings);
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        // only the internal port can be asked without a login
        return true;
    };
    let (port, base) = rest.split_once('/').map_or((rest, ""), |(p, b)| (p, b));
    let Ok(port) = port.parse() else {
        return true;
    };
    let path = if base.is_empty() {
        "/api/version".to_string()
    } else {
        format!("/{base}/api/version")
    };
    crate::launcher::http_ok(
        ("127.0.0.1", port, &path),
        Duration::from_secs(WEB_UI_CHECK_SECONDS),
    )
}

/// Open the web UI, at once if MyNVR is up or else as soon as it is.
///
/// Opening it again while it waits does nothing, so clicks while MyNVR
/// starts open one window. Returns the thread that waits, if there is one.
pub fn open_web_ui() -> Option<thread::JoinHandle<()>> {
    let settings = read_gateway_settings();

    if web_ui_ready(&settings) {
        open_window(&settings);
        return None;
    }

    if WAITING_TO_OPEN.swap(true, Ordering::SeqCst) {
        return None;
    }

    Some(thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(WEB_UI_WAIT_SECONDS);

        while !web_ui_ready(&settings) && Instant::now() < deadline {
            thread::sleep(Duration::from_secs(WEB_UI_CHECK_SECONDS));
        }

        open_window(&settings);
        WAITING_TO_OPEN.store(false, Ordering::SeqCst);
    }))
}

fn shell_open(file: &str, parameters: Option<&str>) -> bool {
    let verb = wide("open");
    let file = wide(file);
    let parameters = parameters.map(wide);
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            parameters.as_ref().map_or(null(), |p| p.as_ptr()),
            null(),
            SW_SHOWNORMAL,
        )
    };
    result as isize > 32
}

/// Open the web UI in a window of its own, or the default browser.
fn open_window(settings: &GatewaySettings) {
    if let Some(browser) = find_app_browser() {
        let command = app_window_command(&browser, settings);

        if Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }

    // the default browser
    let url = settings.web_ui_url();

    if !shell_open(&url, None) {
        win::show_error(&format!("Unable to open {url}"), 0);
    }
}

/// Open the log of MyNVR in Notepad, which shows it as it is now.
fn open_log() {
    let path = native(&format!("{}/frigate/current", paths().log_dir));
    let notepad = format!(
        "{}\\System32\\notepad.exe",
        std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into())
    );

    if !shell_open(&notepad, Some(&format!("\"{path}\""))) {
        win::show_error(&format!("Unable to open {path}"), 0);
    }
}

/// The icon of a launcher, with a hidden window that gets its messages.
struct TrayIcon {
    process: Mutex<Child>,
    stopping: bool,
    hwnd: HWND,
    taskbar_created: u32,
    last_open: Option<Instant>,
    /// while running and while stopping
    icons: [HICON; 2],
}

thread_local! {
    static TRAY: RefCell<Option<TrayIcon>> = const { RefCell::new(None) };
}

fn with_tray<R>(f: impl FnOnce(&mut TrayIcon) -> R) -> Option<R> {
    TRAY.with(|tray| tray.borrow_mut().as_mut().map(f))
}

fn copy_wide(target: &mut [u16], text: &str) {
    let source: Vec<u16> = text.encode_utf16().take(target.len() - 1).collect();
    target[..source.len()].copy_from_slice(&source);
    target[source.len()] = 0;
}

impl TrayIcon {
    fn icon_data(&self, flags: u32) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd;
        data.uID = 1;
        data.uFlags = flags;
        data.uCallbackMessage = WM_TRAY_ICON;
        data.hIcon = self.icons[self.stopping as usize];
        copy_wide(
            &mut data.szTip,
            if self.stopping {
                "MyNVR is stopping..."
            } else {
                "MyNVR is running"
            },
        );
        data
    }

    fn add_icon(&self) {
        let mut data = self.icon_data(NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP);

        // fails while Explorer does not run, which sends TaskbarCreated when
        // it starts
        if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } != 0 {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) };
        }
    }

    fn notify(&self, title: &str, text: &str) {
        let mut data = self.icon_data(NIF_INFO | NIF_REALTIME);
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, text);
        data.dwInfoFlags = NIIF_RESPECT_QUIET_TIME;
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    /// Ask the launcher to stop MyNVR, the icon stays until it has.
    fn stop(&mut self) {
        if self.stopping {
            return;
        }

        self.stopping = true;
        self.close_stdin();
        let data = self.icon_data(NIF_ICON | NIF_TIP | NIF_SHOWTIP);
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    fn close_stdin(&self) {
        if let Ok(mut process) = self.process.lock() {
            process.stdin.take();
        }
    }

    fn open_on_click(&mut self) {
        // the second click of a double click selects the icon again
        let double_click = Duration::from_millis(unsafe { GetDoubleClickTime() } as u64);

        if self.last_open.is_none_or(|t| t.elapsed() >= double_click) {
            self.last_open = Some(Instant::now());
            open_web_ui();
        }
    }

    fn show_menu(&self, x: i32, y: i32) {
        unsafe {
            let menu = CreatePopupMenu();

            if menu.is_null() {
                return;
            }

            if self.stopping {
                let text = wide("MyNVR is stopping...");
                AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, text.as_ptr());
            } else {
                let open = wide("Open MyNVR");
                let log = wide("Open the log");
                let stop = wide("Stop MyNVR");
                AppendMenuW(menu, MF_STRING, ID_OPEN, open.as_ptr());
                AppendMenuW(menu, MF_STRING, ID_LOG, log.as_ptr());
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
                AppendMenuW(menu, MF_STRING, ID_STOP, stop.as_ptr());
                // in bold, what clicking the icon does
                SetMenuDefaultItem(menu, ID_OPEN as u32, 0);
            }

            // the menu only closes on a click elsewhere when its window is in
            // the foreground
            SetForegroundWindow(self.hwnd);
            let align = if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 {
                TPM_RIGHTALIGN
            } else {
                TPM_LEFTALIGN
            };
            // the chosen item comes as WM_COMMAND
            TrackPopupMenuEx(
                menu,
                align | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
                x,
                y,
                self.hwnd,
                null(),
            );
            PostMessageW(self.hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
        }
    }

    fn launcher_exited(&mut self) {
        let code = self
            .process
            .lock()
            .ok()
            .and_then(|mut p| p.wait().ok())
            .and_then(|s| s.code())
            .unwrap_or(1);

        // it exits by itself after "stop" with 0, otherwise it failed
        if code != 0 && !self.stopping {
            let data = self.icon_data(0);
            unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
            win::show_error(
                &format!(
                    "MyNVR stopped with exit code {code}. Its log is in {}.",
                    native(&paths().log_dir)
                ),
                self.hwnd as usize,
            );
        }

        // the icon is borrowed here, so WM_DESTROY, which DestroyWindow sends
        // at once, gets the default handling: remove the icon and end the
        // message loop now
        let data = self.icon_data(0);
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &data);
            PostQuitMessage(0);
            DestroyWindow(self.hwnd);
        }
    }

    /// Handle a message of the window, None for the default handling.
    fn handle(&mut self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match message {
            WM_TRAY_ICON => {
                // NOTIFYICON_VERSION_4: the event is in the low word of
                // lparam, and where it happened on the screen in wparam
                let event = (lparam & 0xFFFF) as u32;

                if event == NIN_SELECT || event == NIN_KEYSELECT {
                    self.open_on_click();
                } else if event == WM_CONTEXTMENU {
                    let x = (wparam & 0xFFFF) as u16 as i16 as i32;
                    let y = ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                    self.show_menu(x, y);
                } else if event == NIN_BALLOONUSERCLICK {
                    open_web_ui();
                }

                Some(0)
            }
            WM_COMMAND => {
                match wparam & 0xFFFF {
                    ID_OPEN => {
                        open_web_ui();
                    }
                    ID_LOG => open_log(),
                    ID_STOP => self.stop(),
                    _ => {}
                }

                Some(0)
            }
            WM_LAUNCHER_EXITED => {
                self.launcher_exited();
                Some(0)
            }
            m if self.taskbar_created != 0 && m == self.taskbar_created => {
                // Explorer started again, without the icons it had
                self.add_icon();
                Some(0)
            }
            WM_CLOSE => {
                // as from taskkill without /f: stop MyNVR, then exit
                self.stop();
                Some(0)
            }
            WM_QUERYENDSESSION => {
                // what Windows shows if it waits for this process to stop MyNVR
                let reason = wide("Stopping MyNVR");
                unsafe { ShutdownBlockReasonCreate(self.hwnd, reason.as_ptr()) };
                Some(1)
            }
            WM_ENDSESSION => {
                if wparam != 0 {
                    // Windows may end this process once this returns
                    self.stop();
                    let deadline = Instant::now() + Duration::from_secs(END_SESSION_STOP_SECONDS);

                    while Instant::now() < deadline
                        && self
                            .process
                            .lock()
                            .is_ok_and(|mut p| matches!(p.try_wait(), Ok(None)))
                    {
                        thread::sleep(Duration::from_millis(200));
                    }
                }

                unsafe { ShutdownBlockReasonDestroy(self.hwnd) };
                Some(0)
            }
            WM_DESTROY => {
                let data = self.icon_data(0);
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &data);
                    PostQuitMessage(0);
                }
                Some(0)
            }
            _ => None,
        }
    }
}

unsafe extern "system" fn window_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // a message box or a menu runs a message loop of its own, which calls
    // this again while the icon is borrowed; those messages get the default
    // handling
    let handled = TRAY.with(|tray| {
        tray.try_borrow_mut().ok().and_then(|mut tray| {
            tray.as_mut()
                .and_then(|t| t.handle(message, wparam, lparam))
        })
    });

    match handled {
        Some(result) => result,
        None => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Show the icon until the launcher has exited, return its exit code.
fn run_icon(process: Child) -> i32 {
    unsafe {
        let instance = GetModuleHandleW(null());
        let class_name = wide("MyNVRTrayIcon");
        let window_class = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(window_procedure),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
        };
        let size = match GetSystemMetrics(SM_CXSMICON) {
            0 => 16,
            s => s as usize,
        };
        let icons = [
            create_icon(size, RUNNING_COLOR),
            create_icon(size, STOPPING_COLOR),
        ];

        if RegisterClassW(&window_class) == 0 {
            win::show_error("Unable to show the icon of MyNVR", 0);
            return 1;
        }

        let title = wide("MyNVR");
        // never shown, it gets the messages of the icon and of Windows
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );

        if hwnd.is_null() {
            win::show_error("Unable to show the icon of MyNVR", 0);
            return 1;
        }

        let taskbar_created_name = wide("TaskbarCreated");
        let taskbar_created = RegisterWindowMessageW(taskbar_created_name.as_ptr());
        // from Explorer, also when this process runs as administrator
        ChangeWindowMessageFilterEx(hwnd, taskbar_created, MSGFLT_ALLOW, null_mut());
        let pid = process.id();
        TRAY.with(|tray| {
            *tray.borrow_mut() = Some(TrayIcon {
                process: Mutex::new(process),
                stopping: false,
                hwnd,
                taskbar_created,
                last_open: None,
                icons,
            })
        });
        with_tray(|tray| {
            tray.add_icon();
            tray.notify(
                "MyNVR is running",
                "Click here, or the camera icon next to the clock, to open MyNVR. \
                 Right-click the icon to stop it.",
            );
        });

        // wait for the launcher from another thread, with a handle of its own
        let hwnd_value = hwnd as usize;
        thread::spawn(move || {
            use windows_sys::Win32::System::Threading::{
                INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
            };
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);

            if !handle.is_null() {
                WaitForSingleObject(handle, INFINITE);
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }

            PostMessageW(hwnd_value as HWND, WM_LAUNCHER_EXITED, 0, 0);
        });

        let mut message: MSG = std::mem::zeroed();

        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }

        UnregisterClassW(class_name.as_ptr(), instance);

        for icon in icons {
            DestroyIcon(icon);
        }
    }

    // the launcher has exited, unless the loop ended some other way
    let tray = TRAY.with(|tray| tray.borrow_mut().take());

    match tray {
        Some(tray) => {
            tray.close_stdin();
            let mut process = tray.process.into_inner().unwrap();
            process.wait().ok().and_then(|s| s.code()).unwrap_or(1)
        }
        None => 1,
    }
}

/// Start MyNVR in the background with its icon, or open the running one.
pub fn main() -> i32 {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let mutex = win::create_mutex(None, TRAY_MUTEX);

    if !matches!(mutex, Ok(Some(_))) || launcher_running() {
        // what starting MyNVR.exe again does; the window may still be
        // waiting for MyNVR to start
        if let Some(waiting) = open_web_ui() {
            let _ = waiting.join();
        }

        return 0;
    }

    unsafe { SetProcessShutdownParameters(SHUTDOWN_LEVEL, 0) };

    let process = match start_hidden(&launcher_command(), false) {
        Ok((process, _)) => process,
        Err(e) => {
            win::show_error(&format!("Unable to start MyNVR: {e}"), 0);
            return 1;
        }
    };

    let code = run_icon(process);
    drop(mutex);
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::gateway_settings;

    #[test]
    fn icon_bits_have_the_bitmap_layout() {
        let bits = camera_icon_bits(16, RUNNING_COLOR);
        // header, 16x16 pixels of 4 bytes, and a mask of 4 bytes per row
        assert_eq!(bits.len(), 40 + 16 * 16 * 4 + 16 * 4);
        assert_eq!(i32::from_le_bytes(bits[8..12].try_into().unwrap()), 32);
        // the middle of the body is opaque, the top left corner transparent
        assert!(in_camera(0.3, 0.5));
        assert!(!in_camera(0.01, 0.01));
    }

    #[test]
    fn app_window_uses_the_local_internal_port() {
        let settings = gateway_settings(&serde_yaml::from_str("{}").unwrap());
        assert_eq!(app_window_url(&settings), "http://127.0.0.1:5000");
        let command = app_window_command("C:\\Chrome\\chrome.exe", &settings);
        assert_eq!(command[1], "--app=http://127.0.0.1:5000");
        assert!(command[2].ends_with("app-windows\\chrome"));
        assert!(!command.iter().any(|c| c.contains("certificate")));
    }

    #[test]
    fn app_window_elsewhere_uses_the_external_port() {
        let settings = gateway_settings(
            &serde_yaml::from_str("networking: {listen: {internal: '192.168.1.10:5000'}}").unwrap(),
        );
        assert_eq!(app_window_url(&settings), "https://localhost:8971");
        assert!(web_ui_ready(&settings));
    }
}
