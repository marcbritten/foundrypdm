//! The always-running agent's own window (M5 part 3): a tray icon with a menu, a status window,
//! notifications, and the Allow prompt.
//!
//! - **Its own thread** with a Windows message loop. It reads the agent's state the way any client
//!   does, through the pipe's `status` request, about once a second; so the window shows exactly
//!   what `pdm-agent agent-status` prints ([`crate::view`]).
//! - **Tray icon:** the tooltip sums the state up; a warning icon when the agent can't work or a
//!   file needs attention. Left click shows the status window; right click opens the menu:
//!   who is signed in, sign in (when there is no sign-in), check in all changed files, get
//!   latest for all files, pull released programs (floor PCs), open the portal, open the PDM
//!   folder, show status, open the log, start at Windows sign-in, stop the agent. Actions that
//!   can wait run on their own thread and show their answer in a box. The icon comes back when
//!   Explorer restarts.
//! - **Notifications:** each notice the agent keeps (a state change, a lost check-out, a file
//!   changed without a check-out, a replaced CAM model) is shown once, as a Windows toast from
//!   "PDM agent". The toast stays in the notification list. A tray balloon is shown only when the
//!   toast fails.
//! - **The Allow prompt** is a Yes/No box owned by the agent's window, raised on this thread, No by
//!   default and on top. It fails closed: no answer within the time limit, the window gone, or
//!   anything else that keeps an answer from coming back is No.
//! - Started by `pdm-agent serve` unless `--no-tray`; tests run without it.

use crate::mcp_server::Approver;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

/// How long an Allow prompt waits before it counts as No.
pub const PROMPT_TIMEOUT: Duration = Duration::from_secs(300);

/// One Allow question for the window, and where its answer goes. Only the Windows window reads it.
#[cfg_attr(not(windows), allow(dead_code))]
struct Ask {
    question: String,
    /// The user clicked an item (a tray or Explorer action), not an MCP client.
    from_user: bool,
    reply: Sender<bool>,
}

/// Asks through the agent's window. Cheap to clone; every failure is No.
#[derive(Clone)]
pub struct TrayApprover {
    /// The agent's (hidden) window, as a number: window handles may cross threads that way.
    hwnd: isize,
    asks: Sender<Ask>,
}

impl TrayApprover {
    fn ask(&self, question: &str, from_user: bool) -> bool {
        let (reply, answer) = mpsc::channel();
        if self.asks.send(Ask { question: question.to_string(), from_user, reply }).is_err() || !sys::post(self.hwnd, sys::WM_ASK) {
            return false;
        }
        answer.recv().unwrap_or(false)
    }
}

impl Approver for TrayApprover {
    fn approve(&self, question: &str) -> bool {
        self.ask(question, false)
    }

    fn confirm(&self, question: &str) -> bool {
        self.ask(question, true)
    }
}

/// What the tray needs besides the agent's pipe. Only the Windows tray reads it.
#[derive(Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct TraySetup {
    pub root: std::path::PathBuf,
    /// floor_dir is set: the menu offers Pull released programs.
    pub floor: bool,
    /// The PDM portal's address (the server address), for Open the portal.
    pub portal: Option<String>,
    /// The server to sign in to, for Sign in. None for a development server.
    pub sign_in: Option<SignIn>,
    /// The configuration file, for Start at Windows sign-in.
    pub config: Option<std::path::PathBuf>,
}

/// The server a sign-in is made to. Only the Windows tray reads it.
#[derive(Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct SignIn {
    pub url: String,
    pub timeout: Duration,
}

/// The running tray. Dropping it closes the window and removes the icon.
pub struct Tray {
    hwnd: isize,
    asks: Sender<Ask>,
    /// Only the Windows tests read it.
    #[cfg_attr(not(all(test, windows)), allow(dead_code))]
    thread_id: u32,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Tray {
    /// Start the window thread for the agent at `ep`, with what the menu needs (`setup`).
    pub fn start(ep: crate::pipe::Endpoint, setup: TraySetup, prompt_timeout: Duration) -> Result<Tray, String> {
        let (asks, asked) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("pdm-agent-tray".into())
            .spawn(move || sys::run(ep, setup, prompt_timeout, asked, &ready))
            .map_err(|e| e.to_string())?;
        match started.recv() {
            Ok(Ok((hwnd, thread_id))) => Ok(Tray { hwnd, asks, thread_id, handle: Some(handle) }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err("the tray thread ended before it started".into())
            }
        }
    }

    pub fn approver(&self) -> TrayApprover {
        TrayApprover { hwnd: self.hwnd, asks: self.asks.clone() }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        sys::post(self.hwnd, sys::WM_CLOSE_UI);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(not(windows))]
mod sys {
    pub const WM_ASK: u32 = 0;
    pub const WM_CLOSE_UI: u32 = 0;

    pub fn post(_hwnd: isize, _msg: u32) -> bool {
        false
    }

    pub fn run(
        _ep: crate::pipe::Endpoint,
        _setup: super::TraySetup,
        _timeout: std::time::Duration,
        _asked: std::sync::mpsc::Receiver<super::Ask>,
        ready: &std::sync::mpsc::Sender<Result<(isize, u32), String>>,
    ) {
        let _ = ready.send(Err("the tray icon is Windows only".into()));
    }
}

#[cfg(windows)]
mod sys {
    use super::{Ask, SignIn, TraySetup};
    use crate::daemon::ActionError;
    use crate::pipe::Endpoint;
    use crate::view::{Cmd, MenuFacts};
    use serde_json::Value;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_WINDOW, CreateFontW, DEFAULT_CHARSET, DeleteObject, FF_MODERN, FIXED_PITCH,
        FW_NORMAL, OUT_DEFAULT_PRECIS,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, ES_AUTOVSCROLL,
        ES_MULTILINE, ES_READONLY, EnumThreadWindows, GW_OWNER, GetClassNameW, GetClientRect, GetCursorPos, GetMessageW, GetWindow,
        IDC_ARROW, IDI_INFORMATION, IDI_WARNING, IDNO, IDYES, IsWindowVisible, KillTimer, LoadCursorW, LoadIconW, MB_DEFBUTTON2, MB_ICONINFORMATION,
        MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
        MessageBoxW, MoveWindow, PostMessageW, PostQuitMessage,
        RegisterClassW, RegisterWindowMessageW, SW_HIDE, SW_SHOWNORMAL, SendMessageW, SetForegroundWindow, SetMenuDefaultItem, SetTimer, SetWindowTextW,
        ShowWindow, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE,
        WM_COMMAND, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_SETFONT, WM_SIZE, WM_TIMER, WNDCLASSW,
        WS_CHILD, WS_HSCROLL, WS_OVERLAPPEDWINDOW, WS_VISIBLE, WS_VSCROLL,
    };

    /// The tray icon's mouse messages.
    const WM_TRAY: u32 = WM_APP + 1;
    /// A new status from the poller.
    const WM_STATUS: u32 = WM_APP + 2;
    /// An Allow question is waiting.
    pub const WM_ASK: u32 = WM_APP + 3;
    /// Close the window and remove the icon.
    pub const WM_CLOSE_UI: u32 = WM_APP + 4;
    const PROMPT_TIMER: usize = 1;
/// Trying again to add the icon, while the taskbar isn't taking it (just after sign-in).
const ICON_TIMER: usize = 2;
    const ICON_ID: u32 = 1;
    const CAPTION: &str = "PDM agent: an MCP client asks";
    /// Every menu command, in menu-id order (ids 1 to 11).
    const COMMANDS: [Cmd; 11] = [
        Cmd::Who,
        Cmd::SignIn,
        Cmd::CheckInAll,
        Cmd::GetAll,
        Cmd::PullPrograms,
        Cmd::Portal,
        Cmd::Folder,
        Cmd::Show,
        Cmd::Log,
        Cmd::LoginStart,
        Cmd::Stop,
    ];
    /// Set while a sign-in runs: a second click does nothing.
    static SIGNING_IN: AtomicBool = AtomicBool::new(false);

    /// The menu id of a command: its place in [`COMMANDS`], from 1.
    fn command_id(cmd: Cmd) -> usize {
        COMMANDS.iter().position(|c| *c == cmd).map_or(0, |i| i + 1)
    }

    /// The command of a menu id (`None` for no choice, which `TrackPopupMenu` gives as 0).
    fn command_of(id: usize) -> Option<Cmd> {
        COMMANDS.get(id.checked_sub(1)?).copied()
    }

    /// "TaskbarCreated": Explorer started again, so the icon must be added again.
    static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Copy `s` into a fixed buffer, cut to fit, NUL-terminated.
    fn fill(buf: &mut [u16], s: &str) {
        let units: Vec<u16> = s.encode_utf16().take(buf.len().saturating_sub(1)).collect();
        buf[..units.len()].copy_from_slice(&units);
        buf[units.len()] = 0;
    }

    pub fn post(hwnd: isize, msg: u32) -> bool {
        // SAFETY: posting to a window handle that may be stale only fails; nothing is passed.
        unsafe { PostMessageW(hwnd as HWND, msg, 0, 0) != 0 }
    }

    /// The latest answer to `status`: the state, or why the agent didn't answer.
    type Latest = Arc<Mutex<Option<Result<Value, String>>>>;

    /// What the window thread keeps. Never borrowed across a call that runs a message loop
    /// (a prompt, a menu), so a message that arrives meanwhile finds it free.
    struct Ui {
        hwnd: isize,
        status_window: isize,
        edit: isize,
        font: isize,
        ep: Endpoint,
        setup: TraySetup,
        latest: Latest,
        window_open: Arc<AtomicBool>,
        asked: Receiver<Ask>,
        prompt_timeout: Duration,
        prompting: bool,
        last_notice: u64,
        shown_text: String,
        tip: String,
        warning_icon: bool,
    }

    thread_local! {
        static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    }

    /// Run `f` on the window thread's state, unless it is already in use (a message that arrived
    /// while another was being handled); then nothing happens.
    fn with_ui<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> {
        UI.with(|cell| cell.try_borrow_mut().ok().and_then(|mut ui| ui.as_mut().map(f)))
    }

    fn icon_data(hwnd: isize) -> NOTIFYICONDATAW {
        // SAFETY: NOTIFYICONDATAW is plain data; all zeros is its documented empty value.
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd as HWND;
        nid.uID = ICON_ID;
        nid
    }

    fn set_icon(hwnd: isize, add: bool, warning: bool, tip: &str) -> bool {
        let mut nid = icon_data(hwnd);
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        // SAFETY: system icons, loaded with no module; shared and never destroyed.
        nid.hIcon = unsafe { LoadIconW(std::ptr::null_mut(), if warning { IDI_WARNING } else { IDI_INFORMATION }) };
        fill(&mut nid.szTip, tip);
        // SAFETY: `nid` is a complete, initialised structure that lives through the call.
        unsafe { Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid) != 0 }
    }

    /// A tray balloon. True when the shell took it.
    fn balloon(hwnd: isize, warning: bool, title: &str, text: &str) -> bool {
        let mut nid = icon_data(hwnd);
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = if warning { NIIF_WARNING } else { NIIF_INFO };
        fill(&mut nid.szInfoTitle, title);
        fill(&mut nid.szInfo, text);
        // SAFETY: as in `set_icon`.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) != 0 }
    }

    /// Shows one notice as a toast, or as a balloon when the toast fails, and logs the route.
    fn notify(hwnd: isize, warning: bool, title: &str, text: &str) {
        let shown = crate::toast::decide(crate::toast::show(title, text), || balloon(hwnd, warning, title, text));
        if let Some(ep) = with_ui(|ui| ui.ep.clone()) {
            crate::daemon::note_in_log(&ep, &crate::toast::log_line(title, &shown));
        }
    }

    /// Message boxes (class `#32770`) on `thread`, owned by `owner` when it isn't 0.
    pub fn prompt_windows(thread: u32, owner: isize) -> Vec<isize> {
        struct Found {
            owner: isize,
            windows: Vec<isize>,
        }
        unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> i32 {
            // SAFETY: `lparam` is the `Found` below, alive and not otherwise used during the call.
            let found = unsafe { &mut *(lparam as *mut Found) };
            let mut class = [0u16; 16];
            // SAFETY: the buffer and its length match.
            let n = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
            let is_box = String::from_utf16_lossy(&class[..n.max(0) as usize]) == "#32770";
            // SAFETY: a window handle from the enumeration.
            let owned = found.owner == 0 || unsafe { GetWindow(hwnd, GW_OWNER) } as isize == found.owner;
            if is_box && owned {
                found.windows.push(hwnd as isize);
            }
            1
        }
        let mut found = Found { owner, windows: Vec::new() };
        // SAFETY: the callback only reads windows and writes into `found`, which outlives the call.
        unsafe { EnumThreadWindows(thread, Some(each), &mut found as *mut Found as LPARAM) };
        found.windows
    }

    pub fn run(ep: Endpoint, setup: TraySetup, prompt_timeout: Duration, asked: Receiver<Ask>, ready: &Sender<Result<(isize, u32), String>>) {
        // SAFETY: this module's handle; no name.
        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let tray_class = wide("PdmAgentTray");
        let status_class = wide("PdmAgentStatus");
        // SAFETY: the class names and procedures outlive the windows; registering a class twice in
        // one process (a second tray in tests) fails harmlessly and the first registration serves.
        unsafe {
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(tray_proc);
            wc.hInstance = instance;
            wc.lpszClassName = tray_class.as_ptr();
            RegisterClassW(&wc);
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(status_proc);
            wc.hInstance = instance;
            wc.hIcon = LoadIconW(std::ptr::null_mut(), IDI_INFORMATION);
            wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
            wc.hbrBackground = (COLOR_WINDOW + 1) as isize as _;
            wc.lpszClassName = status_class.as_ptr();
            RegisterClassW(&wc);
            TASKBAR_CREATED.store(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()), Ordering::SeqCst);
        }
        let title = wide("PDM agent");
        // SAFETY: a hidden top-level window of the class registered above (top-level, so it hears
        // "TaskbarCreated").
        let hwnd = unsafe {
            CreateWindowExW(0, tray_class.as_ptr(), title.as_ptr(), WS_OVERLAPPEDWINDOW, 0, 0, 0, 0, std::ptr::null_mut(), std::ptr::null_mut(), instance, std::ptr::null())
        } as isize;
        if hwnd == 0 {
            let _ = ready.send(Err(format!("can't create the agent's window: {}", std::io::Error::last_os_error())));
            return;
        }
        let latest: Latest = Arc::new(Mutex::new(None));
        let window_open = Arc::new(AtomicBool::new(false));
        let quit = Arc::new(AtomicBool::new(false));
        UI.with(|cell| {
            *cell.borrow_mut() = Some(Ui {
                hwnd,
                status_window: 0,
                edit: 0,
                font: 0,
                ep: ep.clone(),
                setup,
                latest: Arc::clone(&latest),
                window_open: Arc::clone(&window_open),
                asked,
                prompt_timeout,
                prompting: false,
                last_notice: 0,
                shown_text: String::new(),
                tip: "PDM agent: starting".into(),
                warning_icon: true,
            })
        });
        // At sign-in the taskbar may not be there yet ("TaskbarCreated" adds the icon then), or may
        // not answer in time: then the icon is tried again every 5 s until it is added.
        if !set_icon(hwnd, true, true, "PDM agent: starting") {
            // SAFETY: a timer on this thread's own window.
            unsafe { SetTimer(hwnd as HWND, ICON_TIMER, 5000, None) };
        }
        let poller = {
            let (quit, window_open) = (Arc::clone(&quit), Arc::clone(&window_open));
            std::thread::spawn(move || poll(&ep, hwnd, &latest, &window_open, &quit))
        };
        // SAFETY: no arguments.
        let _ = ready.send(Ok((hwnd, unsafe { GetCurrentThreadId() })));

        // SAFETY: the standard message loop over a zeroed MSG.
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        quit.store(true, Ordering::SeqCst);
        let _ = poller.join();
        if let Some(ui) = UI.with(|cell| cell.borrow_mut().take())
            && ui.font != 0
        {
            // SAFETY: the font this thread made; its window is gone.
            unsafe { DeleteObject(ui.font as _) };
        }
    }

    /// Ask the agent for its state about once a second (every 3 s while the window is closed).
    fn poll(ep: &Endpoint, hwnd: isize, latest: &Latest, window_open: &AtomicBool, quit: &AtomicBool) {
        while !quit.load(Ordering::SeqCst) {
            let answer = crate::daemon::control(ep, "status");
            *latest.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
            if !post(hwnd, WM_STATUS) {
                return;
            }
            // Sooner when the window opens meanwhile.
            let was_open = window_open.load(Ordering::SeqCst);
            let until = Instant::now() + if was_open { Duration::from_secs(1) } else { Duration::from_secs(3) };
            while Instant::now() < until && !quit.load(Ordering::SeqCst) && window_open.load(Ordering::SeqCst) == was_open {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    /// Bring the icon, the notifications and the status window up to date.
    fn refresh() {
        let Some((hwnd, latest)) = with_ui(|ui| (ui.hwnd, ui.latest.lock().unwrap_or_else(PoisonError::into_inner).clone())) else { return };
        let value = latest.as_ref().and_then(|r| r.as_ref().ok());
        let tip = crate::view::tooltip(value);
        let warning = crate::view::needs_attention(value);
        let text = match &latest {
            Some(Ok(v)) => crate::view::status_text(v),
            Some(Err(e)) => format!("The PDM agent isn't answering: {e}\n"),
            None => "Waiting for the PDM agent...\n".into(),
        };
        let notices: Vec<(u64, bool, String, String)> = value
            .and_then(|v| v["notices"].as_array())
            .into_iter()
            .flatten()
            .map(|n| (n["seq"].as_u64().unwrap_or(0), n["warning"] == true, n["title"].as_str().unwrap_or_default().to_string(), n["text"].as_str().unwrap_or_default().to_string()))
            .collect();
        let Some((icon_changed, new_notices, edit)) = with_ui(|ui| {
            let icon_changed = tip != ui.tip || warning != ui.warning_icon;
            ui.tip.clone_from(&tip);
            ui.warning_icon = warning;
            let fresh: Vec<_> = notices.iter().filter(|n| n.0 > ui.last_notice).cloned().collect();
            if let Some(last) = fresh.last() {
                ui.last_notice = last.0;
            }
            let edit = (ui.edit != 0 && ui.window_open.load(Ordering::SeqCst) && text != ui.shown_text).then_some(ui.edit);
            if edit.is_some() {
                ui.shown_text.clone_from(&text);
            }
            (icon_changed, fresh, edit)
        }) else {
            return;
        };
        if icon_changed {
            set_icon(hwnd, false, warning, &tip);
        }
        // The newest notice, with a count when several came at once (warnings first).
        let shown = new_notices.iter().rev().find(|n| n.1).or(new_notices.last());
        if let Some((_, warning, title, text)) = shown {
            let title = if new_notices.len() > 1 { format!("{title} (+{} more in the status window)", new_notices.len() - 1) } else { title.clone() };
            notify(hwnd, *warning, &title, text);
        }
        if let Some(edit) = edit {
            let w = wide(&text.replace('\n', "\r\n"));
            // SAFETY: a NUL-terminated buffer that outlives the call, to this thread's own control.
            unsafe { SetWindowTextW(edit as HWND, w.as_ptr()) };
        }
    }

    fn show_status_window() {
        let Some(existing) = with_ui(|ui| ui.status_window) else { return };
        let window = if existing != 0 {
            existing
        } else {
            // SAFETY: windows of the classes registered in `run`, on this thread; the font is
            // kept in `Ui` and deleted when the thread ends.
            unsafe {
                let instance = GetModuleHandleW(std::ptr::null());
                let class = wide("PdmAgentStatus");
                let title = wide("PDM agent status");
                let window = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    title.as_ptr(),
                    WS_OVERLAPPEDWINDOW,
                    windows_sys::Win32::UI::WindowsAndMessaging::CW_USEDEFAULT,
                    windows_sys::Win32::UI::WindowsAndMessaging::CW_USEDEFAULT,
                    820,
                    560,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    instance,
                    std::ptr::null(),
                );
                if window.is_null() {
                    return;
                }
                let edit_class = wide("EDIT");
                let empty = wide("");
                let mut r: RECT = std::mem::zeroed();
                GetClientRect(window, &mut r);
                let style = WS_CHILD | WS_VISIBLE | WS_VSCROLL | WS_HSCROLL | (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32;
                let edit = CreateWindowExW(0, edit_class.as_ptr(), empty.as_ptr(), style, 0, 0, r.right, r.bottom, window, std::ptr::null_mut(), instance, std::ptr::null());
                let face = wide("Consolas");
                let font = CreateFontW(
                    -15,
                    0,
                    0,
                    0,
                    FW_NORMAL as i32,
                    0,
                    0,
                    0,
                    u32::from(DEFAULT_CHARSET),
                    u32::from(OUT_DEFAULT_PRECIS),
                    u32::from(CLIP_DEFAULT_PRECIS),
                    u32::from(CLEARTYPE_QUALITY),
                    u32::from(FIXED_PITCH | FF_MODERN),
                    face.as_ptr(),
                );
                if !font.is_null() {
                    SendMessageW(edit, WM_SETFONT, font as usize, 1);
                }
                with_ui(|ui| {
                    ui.status_window = window as isize;
                    ui.edit = edit as isize;
                    ui.font = font as isize;
                });
                window as isize
            }
        };
        with_ui(|ui| {
            ui.window_open.store(true, Ordering::SeqCst);
            ui.shown_text.clear();
        });
        refresh();
        // SAFETY: this thread's own window.
        unsafe {
            // Windows replaces a program's first "show" with how the program was started; an agent
            // started hidden (at login, part 4) would get a hidden window. The second call shows it.
            ShowWindow(window as HWND, SW_SHOWNORMAL);
            if IsWindowVisible(window as HWND) == 0 {
                ShowWindow(window as HWND, SW_SHOWNORMAL);
            }
            SetForegroundWindow(window as HWND);
        }
    }

    /// Explorer opens a folder or a file with its usual program; no shell parsing. The path gets
    /// `\` separators first, because Explorer does not accept `/`.
    fn open_in_explorer(target: &std::path::Path) {
        let _ = std::process::Command::new("explorer.exe").arg(pdm_agent_core::paths::for_explorer(target)).spawn();
    }

    /// A message box with no owner: an icon, a caption `PDM: {title}`, and the text. Shown on the
    /// calling thread, so callers run it off the window thread.
    fn show_box(warning: bool, title: &str, text: &str) {
        let caption = wide(&format!("PDM: {title}"));
        let body = wide(text);
        let icon = if warning { MB_ICONWARNING } else { MB_ICONINFORMATION };
        // SAFETY: buffers that outlive the call; no owner window.
        unsafe { MessageBoxW(std::ptr::null_mut(), body.as_ptr(), caption.as_ptr(), MB_OK | MB_TOPMOST | MB_SETFOREGROUND | icon) };
    }

    /// Run one user action on a new thread (the agent does the work), and show what it
    /// answers: nothing when it is done (the agent shows a balloon), else a box.
    fn run_action_in_thread(ep: Endpoint, name: &'static str) {
        std::thread::spawn(move || match crate::daemon::action(&ep, name, None, Duration::from_secs(600)) {
            Ok(v) if v["ok"] == true => {}
            Ok(v) => {
                let title = v["title"].as_str().unwrap_or_default();
                let text = v["text"].as_str().unwrap_or_default();
                // A busy answer is information; anything else that failed is a warning.
                show_box(v["busy"] != true, title, text);
            }
            Err(ActionError::NotRunning) => {
                show_box(true, "The PDM agent is not running", "The PDM agent stopped, so it cannot do this. Start it again, then try again.")
            }
            Err(ActionError::Failed(e)) => show_box(true, "The PDM agent did not answer", &e),
        });
    }

    /// Sign in to the server (one at a time): the code and the portal open in the browser, then
    /// the result comes as a box.
    fn start_sign_in(sign_in: Option<SignIn>) {
        let Some(sign_in) = sign_in else { return };
        if SIGNING_IN.swap(true, Ordering::SeqCst) {
            return;
        }
        std::thread::spawn(move || {
            let mut show = |code: &str, address: &str| {
                crate::signin::open_in_browser(address);
                let text = format!(
                    "Approve this sign-in in the PDM portal. The portal opens in your browser.\n\nCheck that the portal shows the code {code}.\n\nThe agent connects when you approve it."
                );
                std::thread::spawn(move || show_box(false, "Sign in", &text));
            };
            let result = crate::signin::sign_in_with(&sign_in.url, sign_in.timeout, &mut show);
            SIGNING_IN.store(false, Ordering::SeqCst);
            match result {
                Ok(signed) => {
                    if let Ok(ep) = crate::pipe::Endpoint::from_env() {
                        crate::daemon::note_in_log(&ep, &signed.capabilities);
                    }
                    let mut text = format!("You are signed in as {}. The agent connects now.", signed.user);
                    if let Some(warning) = &signed.warning {
                        text.push_str(&format!("\n\nNote: {warning}"));
                    }
                    show_box(false, "Signed in", &text);
                }
                Err(e) => show_box(true, "Sign-in failed", &e),
            }
        });
    }

    /// Turn Start at Windows sign-in on or off, on a new thread. The check mark shows the state
    /// the next time the menu opens.
    fn toggle_login_start(config: Option<PathBuf>) {
        std::thread::spawn(move || {
            let result = if crate::login::is_on() {
                crate::login::disable().map(|_| ())
            } else {
                crate::login::enable(config.as_deref()).map(|_| ())
            };
            if let Err(f) = result {
                show_box(true, "Start at Windows sign-in", &crate::failure_text(&f));
            }
        });
    }

    /// Build the menu from the latest status, show it, and run the chosen command.
    fn menu(hwnd: isize) {
        let Some(items) = with_ui(|ui| {
            let latest = ui.latest.lock().unwrap_or_else(PoisonError::into_inner).clone();
            let value = latest.as_ref().and_then(|r| r.as_ref().ok());
            let facts = MenuFacts {
                floor: ui.setup.floor,
                portal: ui.setup.portal.is_some(),
                can_sign_in: ui.setup.sign_in.is_some(),
                login_start: crate::login::is_on(),
            };
            crate::view::menu_items(value, &facts)
        }) else {
            return;
        };
        // SAFETY: a menu made, shown and destroyed here; the strings outlive their calls.
        let command = unsafe {
            let m = CreatePopupMenu();
            if m.is_null() {
                return;
            }
            for item in &items {
                if item.separator_before {
                    AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
                }
                let mut flags = MF_STRING;
                if !item.enabled {
                    flags |= MF_GRAYED;
                }
                if item.checked {
                    flags |= MF_CHECKED;
                }
                AppendMenuW(m, flags, command_id(item.cmd), wide(&item.label).as_ptr());
            }
            // The PDM folder is what users look for most: first, and in bold.
            SetMenuDefaultItem(m, command_id(Cmd::Folder) as u32, 0);
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            // So the menu closes when the user clicks elsewhere.
            SetForegroundWindow(hwnd as HWND);
            let command = TrackPopupMenu(m, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd as HWND, std::ptr::null());
            PostMessageW(hwnd as HWND, WM_NULL, 0, 0);
            DestroyMenu(m);
            command as usize
        };
        let Some(cmd) = command_of(command) else { return };
        let Some((ep, setup)) = with_ui(|ui| (ui.ep.clone(), ui.setup.clone())) else { return };
        match cmd {
            Cmd::Who => {}
            Cmd::Show => show_status_window(),
            Cmd::Folder => {
                // Made if it isn't there yet, so Explorer opens it rather than a default folder.
                let _ = std::fs::create_dir_all(&setup.root);
                open_in_explorer(&setup.root);
            }
            Cmd::Log => open_in_explorer(&ep.log_file()),
            Cmd::Stop => {
                // Off this thread: the agent answers at once, but the window must not wait on it.
                std::thread::spawn(move || {
                    let _ = crate::daemon::control(&ep, "stop");
                });
            }
            Cmd::CheckInAll => run_action_in_thread(ep, "checkin-all"),
            Cmd::GetAll => run_action_in_thread(ep, "get-all"),
            Cmd::PullPrograms => run_action_in_thread(ep, "pull-programs"),
            Cmd::Portal => {
                if let Some(address) = setup.portal {
                    crate::signin::open_in_browser(&address);
                }
            }
            Cmd::SignIn => start_sign_in(setup.sign_in),
            Cmd::LoginStart => toggle_login_start(setup.config),
        }
    }

    /// Answer the waiting Allow questions, one at a time.
    fn prompt(hwnd: isize) {
        loop {
            let next = with_ui(|ui| {
                if ui.prompting {
                    return None;
                }
                let ask = ui.asked.try_recv().ok()?;
                ui.prompting = true;
                Some((ask, ui.prompt_timeout))
            })
            .flatten();
            let Some((ask, timeout)) = next else { return };
            let limit = if timeout.as_secs() >= 120 { format!("{} minutes", timeout.as_secs() / 60) } else { format!("{} seconds", timeout.as_secs().max(1)) };
            let (first_line, notice_title, caption) = if ask.from_user {
                let first = ask.question.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().to_string();
                (first, "The PDM agent is waiting for your answer", "PDM agent")
            } else {
                let first = ask.question.lines().find(|l| !l.trim().is_empty() && !l.contains("asks the PDM agent")).unwrap_or_default().to_string();
                (first, "An MCP client is waiting for your answer", CAPTION)
            };
            notify(hwnd, false, notice_title, &first_line);
            let text = wide(&format!("{}\n\nNo answer within {limit} counts as No.", ask.question));
            let caption = wide(caption);
            // SAFETY: a timer on this thread's window; a Yes/No box owned by it, with buffers that
            // outlive the call. While it is open, its own loop still runs this window's messages.
            let answer = unsafe {
                SetTimer(hwnd as HWND, PROMPT_TIMER, u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX), None);
                let answer = MessageBoxW(hwnd as HWND, text.as_ptr(), caption.as_ptr(), MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND);
                KillTimer(hwnd as HWND, PROMPT_TIMER);
                answer
            };
            let _ = ask.reply.send(answer == IDYES);
            with_ui(|ui| ui.prompting = false);
        }
    }

    unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let me = hwnd as isize;
        match msg {
            WM_TRAY => {
                match lparam as u32 {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                        show_status_window();
                        // An open prompt comes to the front too: the user just clicked the agent.
                        // SAFETY: windows on this thread.
                        for w in prompt_windows(unsafe { GetCurrentThreadId() }, me) {
                            unsafe { SetForegroundWindow(w as HWND) };
                        }
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => menu(me),
                    _ => {}
                }
                0
            }
            WM_STATUS => {
                refresh();
                0
            }
            WM_ASK => {
                prompt(me);
                0
            }
            WM_TIMER if wparam == PROMPT_TIMER => {
                // The time is up: No, as if clicked.
                // SAFETY: this thread's timer and message boxes.
                unsafe { KillTimer(hwnd, PROMPT_TIMER) };
                for w in prompt_windows(unsafe { GetCurrentThreadId() }, me) {
                    unsafe { PostMessageW(w as HWND, WM_COMMAND, IDNO as usize, 0) };
                }
                0
            }
            WM_TIMER if wparam == ICON_TIMER => {
                if let Some((warning, tip)) = with_ui(|ui| (ui.warning_icon, ui.tip.clone()))
                    && set_icon(me, true, warning, &tip)
                {
                    // SAFETY: this thread's timer.
                    unsafe { KillTimer(hwnd, ICON_TIMER) };
                }
                0
            }
            WM_CLOSE_UI => {
                let status_window = with_ui(|ui| std::mem::take(&mut ui.status_window)).unwrap_or(0);
                // SAFETY: this thread's windows and icon.
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &icon_data(me));
                    if status_window != 0 {
                        DestroyWindow(status_window as HWND);
                    }
                    DestroyWindow(hwnd);
                    PostQuitMessage(0);
                }
                0
            }
            m if m != 0 && m == TASKBAR_CREATED.load(Ordering::SeqCst) => {
                if let Some((warning, tip)) = with_ui(|ui| (ui.warning_icon, ui.tip.clone()))
                    && set_icon(me, true, warning, &tip)
                {
                    // SAFETY: this thread's timer (none running is fine).
                    unsafe { KillTimer(hwnd, ICON_TIMER) };
                }
                0
            }
            // SAFETY: the default handling for everything else.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    unsafe extern "system" fn status_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_SIZE => {
                if let Some(edit) = with_ui(|ui| ui.edit).filter(|e| *e != 0) {
                    let (w, h) = ((lparam & 0xFFFF) as i32, ((lparam >> 16) & 0xFFFF) as i32);
                    // SAFETY: this window's own child.
                    unsafe { MoveWindow(edit as HWND, 0, 0, w, h, 1) };
                }
                0
            }
            WM_CLOSE => {
                // Closing hides it; the agent keeps running in the tray.
                with_ui(|ui| ui.window_open.store(false, Ordering::SeqCst));
                // SAFETY: this thread's own window.
                unsafe { ShowWindow(hwnd, SW_HIDE) };
                0
            }
            // SAFETY: the default handling for everything else.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }
}

#[cfg(all(test, windows))]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// The real prompt on the screen, answered by the test: Yes, then a timeout (No), then No
    /// after the window is gone. It shows a tray icon and two prompts for about a second, so it
    /// runs only with `PDM_AGENT_UI_TESTS=1`.
    #[test]
    fn the_prompt_answers_yes_times_out_as_no_and_fails_closed() {
        if std::env::var("PDM_AGENT_UI_TESTS").as_deref() != Ok("1") {
            eprintln!("skipped: set PDM_AGENT_UI_TESTS=1 to show a tray icon and prompts on this desktop");
            return;
        }
        let data = tempfile::tempdir().unwrap();
        let ep = crate::pipe::Endpoint::in_dir(data.path()).unwrap();
        let setup = TraySetup { root: data.path().to_path_buf(), floor: false, portal: None, sign_in: None, config: None };
        let tray = Tray::start(ep, setup, Duration::from_secs(2)).unwrap();
        let approver = tray.approver();

        // Yes, clicked by the test as soon as the box is up.
        let asking = {
            let a = approver.clone();
            std::thread::spawn(move || a.approve("An MCP client asks the PDM agent to do this:\n\nCheck out Test/Part.sc\n\nAllow it?"))
        };
        let until = Instant::now() + Duration::from_secs(5);
        let shown = loop {
            if let Some(w) = sys::prompt_windows(tray.thread_id, 0).first().copied() {
                break w;
            }
            assert!(Instant::now() < until, "no prompt appeared");
            std::thread::sleep(Duration::from_millis(20));
        };
        // SAFETY: a message box on the tray's thread; WM_COMMAND IDYES is its Yes button.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                shown as _,
                windows_sys::Win32::UI::WindowsAndMessaging::WM_COMMAND,
                windows_sys::Win32::UI::WindowsAndMessaging::IDYES as usize,
                0,
            )
        };
        assert!(asking.join().unwrap(), "Yes is Yes");

        // Nobody answers: No after the limit.
        let started = Instant::now();
        assert!(!approver.approve("An MCP client asks the PDM agent to do this:\n\nCheck in Test/Part.sc\n\nAllow it?"));
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(1900) && took < Duration::from_secs(6), "{took:?}");
        assert!(sys::prompt_windows(tray.thread_id, 0).is_empty(), "the box closed");

        // The window gone: No at once.
        drop(tray);
        let started = Instant::now();
        assert!(!approver.approve("anything"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
