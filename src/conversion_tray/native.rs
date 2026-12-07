use super::{Action, View};
use image::{ImageFormat, Rgba, RgbaImage, imageops};
use std::{
    cell::{Cell, RefCell},
    io,
    mem::size_of,
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
            DeleteObject,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NIM_SETFOCUS, NIM_SETVERSION, NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
                NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
                DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EndMenu, GWLP_USERDATA,
                GetCursorPos, GetMessageW, GetSystemMetrics, GetWindowLongPtrW, HICON, ICONINFO,
                IDI_APPLICATION, LoadIconW, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW,
                PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON,
                SetForegroundWindow, SetMenuDefaultItem, SetWindowLongPtrW, TPM_RIGHTBUTTON,
                TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU,
                WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
            },
        },
    },
    w,
};

const CLASS: *const u16 = w!("ConvertHere.NotificationArea");
const ICON_ID: u32 = 1;
const ICON_EVENT: u32 = WM_APP + 1;
const UPDATE_ICON: u32 = WM_APP + 2;
const OPEN_ITEM: u32 = 1;
const CANCEL_ITEM: u32 = 2;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

struct CachedIcon {
    size: u32,
    fill: Option<u32>,
    icon: Icon,
}

pub(super) struct NativeTray {
    window: usize,
    view: Arc<Mutex<Option<View>>>,
    thread: Option<JoinHandle<()>>,
}

impl NativeTray {
    pub(super) fn spawn(events: Sender<Action>) -> anyhow::Result<Self> {
        let view = Arc::new(Mutex::new(None));
        let shared_view = Arc::clone(&view);
        let (ready, window) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("conversion-tray".into())
            .spawn(move || {
                let state = match WindowState::new(shared_view, events) {
                    Ok(state) => state,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                if ready.send(Ok(state.window as usize)).is_ok() {
                    state.run();
                }
                state.close();
            })?;
        let window = window.recv()??;
        Ok(Self {
            window,
            view,
            thread: Some(thread),
        })
    }

    pub(super) fn update(&self, view: Option<View>) {
        if let Ok(mut pending) = self.view.lock() {
            *pending = view;
        }
        // The worker coalesces updates by reading the latest view when it wakes.
        unsafe { PostMessageW(self.window as HWND, UPDATE_ICON, 0, 0) };
    }
}

impl Drop for NativeTray {
    fn drop(&mut self) {
        // WM_CLOSE runs on the owning thread, including when a menu is open.
        unsafe { PostMessageW(self.window as HWND, WM_CLOSE, 0, 0) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct WindowState {
    window: HWND,
    taskbar_created: u32,
    view: Arc<Mutex<Option<View>>>,
    events: Sender<Action>,
    alive: Cell<bool>,
    visible: Cell<bool>,
    version4: Cell<bool>,
    menu_open: Cell<bool>,
    menu_command: Cell<Option<u32>>,
    last_open: Cell<Option<Instant>>,
    glyph: Option<RgbaImage>,
    icon: RefCell<Option<CachedIcon>>,
    fallback: HICON,
}

impl WindowState {
    fn new(view: Arc<Mutex<Option<View>>>, events: Sender<Action>) -> io::Result<Box<Self>> {
        let instance = unsafe { GetModuleHandleW(null()) };
        if instance.is_null() {
            return Err(io::Error::last_os_error());
        }
        register_class(instance)?;

        // Use a hidden top-level window to receive TaskbarCreated broadcasts.
        let window = unsafe {
            CreateWindowExW(
                0,
                CLASS,
                w!("Convert Here"),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null(),
            )
        };
        if window.is_null() {
            return Err(io::Error::last_os_error());
        }

        let glyph = image::load_from_memory_with_format(
            include_bytes!("../../assets/app.png"),
            ImageFormat::Png,
        )
        .ok()
        .map(|glyph| glyph.into_rgba8());
        let state = Box::new(Self {
            window,
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            view,
            events,
            alive: Cell::new(true),
            visible: Cell::new(false),
            version4: Cell::new(false),
            menu_open: Cell::new(false),
            menu_command: Cell::new(None),
            last_open: Cell::new(None),
            glyph,
            icon: RefCell::new(None),
            fallback: unsafe { LoadIconW(null_mut(), IDI_APPLICATION) },
        });
        // The state is pinned by its Box until all messages stop and the HWND
        // has been destroyed. WndProc only creates shared references to it.
        unsafe { SetWindowLongPtrW(window, GWLP_USERDATA, (&*state as *const Self) as isize) };
        Ok(state)
    }

    fn run(&self) {
        let mut message = MSG::default();
        while unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    fn close(&self) {
        if self.alive.get() {
            unsafe { DestroyWindow(self.window) };
        }
    }

    fn notification(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    fn refresh(&self) {
        let display = self.view.lock().ok().and_then(|view| {
            let view = view.as_ref()?;
            Some((tooltip(&view.title), view.fraction))
        });
        let Some((tip, fraction)) = display else {
            self.hide();
            return;
        };
        let mut notification = self.notification();
        notification.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        notification.uCallbackMessage = ICON_EVENT;
        notification.hIcon = self.draw_icon(fraction);
        notification.szTip = tip;
        unsafe {
            if self.visible.get() && Shell_NotifyIconW(NIM_MODIFY, &notification) != 0 {
                return;
            }
            self.visible
                .set(Shell_NotifyIconW(NIM_ADD, &notification) != 0);
            if self.visible.get() {
                notification.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                self.version4
                    .set(Shell_NotifyIconW(NIM_SETVERSION, &notification) != 0);
            }
        }
    }

    fn hide(&self) {
        if self.visible.replace(false) {
            unsafe { Shell_NotifyIconW(NIM_DELETE, &self.notification()) };
        }
    }

    fn draw_icon(&self, fraction: Option<f32>) -> HICON {
        let Some(glyph) = &self.glyph else {
            return self.fallback;
        };
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64) as u32;
        let inset = (size / 12).max(1);
        let width = size - 2 * inset;
        let fill = fraction
            .filter(|value| value.is_finite())
            .map(|value| (value.clamp(0.0, 1.0) * (width - 2) as f32).round() as u32);
        let mut cache = self.icon.borrow_mut();
        if let Some(cached) = cache.as_ref()
            && cached.fill == fill
            && cached.size == size
        {
            return cached.icon.0;
        }

        let mut pixels = RgbaImage::new(size, size);
        let bar_height = (size / 5).max(3);
        let margin = if fill.is_some() {
            bar_height + inset
        } else {
            0
        };
        let symbol = imageops::resize(
            glyph,
            width,
            size - 2 * inset - margin,
            imageops::FilterType::Triangle,
        );
        imageops::overlay(&mut pixels, &symbol, i64::from(inset), i64::from(inset));
        if let Some(fill) = fill {
            let top = size - inset - bar_height;
            let right = size - inset - 1;
            let bottom = size - inset - 1;
            for y in top..=bottom {
                for x in inset..=right {
                    let border = y == top || y == bottom || x == inset || x == right;
                    let pixel = if border {
                        [25, 30, 42, 255]
                    } else if x <= inset + fill {
                        [42, 157, 250, 255]
                    } else {
                        [233, 238, 248, 255]
                    };
                    pixels.put_pixel(x, y, Rgba(pixel));
                }
            }
        }
        if let Some(icon) = Icon::from_rgba(&pixels) {
            let handle = icon.0;
            *cache = Some(CachedIcon { size, fill, icon });
            handle
        } else {
            self.fallback
        }
    }

    fn can_open(&self) -> bool {
        self.view
            .lock()
            .is_ok_and(|view| view.as_ref().is_some_and(|view| view.open.is_some()))
    }

    fn open(&self) {
        let debounce = Duration::from_millis(400);
        if !self.can_open()
            || self
                .last_open
                .get()
                .is_some_and(|last| last.elapsed() < debounce)
        {
            return;
        }
        self.last_open.set(Some(Instant::now()));
        let _ = self.events.send(Action::Open);
    }

    fn command(&self, command: u32) {
        match command {
            OPEN_ITEM => self.open(),
            CANCEL_ITEM
                if self
                    .view
                    .lock()
                    .is_ok_and(|view| view.as_ref().is_some_and(|view| view.cancel.is_some())) =>
            {
                let _ = self.events.send(Action::Cancel);
            }
            _ => {}
        }
    }

    fn show_menu(&self) {
        if self.menu_open.replace(true) {
            return;
        }
        self.track_menu();
        self.menu_open.set(false);
        // Explorer's menu focus is restored before dispatching an action that
        // can activate the conversion window.
        if let Some(command) = self.menu_command.take()
            && self.alive.get()
        {
            self.command(command);
        }
    }

    fn track_menu(&self) {
        let Some((details, open, cancel)) = self.view.lock().ok().and_then(|view| {
            let view = view.as_ref()?;
            Some((
                menu_text(&view.details),
                view.open.as_deref().map(menu_text),
                view.cancel.as_deref().map(menu_text),
            ))
        }) else {
            return;
        };
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, details.as_ptr());
            if open.is_some() || cancel.is_some() {
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
            }
            if let Some(label) = open {
                AppendMenuW(menu, MF_STRING, OPEN_ITEM as usize, label.as_ptr());
                SetMenuDefaultItem(menu, OPEN_ITEM, 0);
            }
            if let Some(label) = cancel {
                AppendMenuW(menu, MF_STRING, CANCEL_ITEM as usize, label.as_ptr());
            }
            let anchor = self.menu_anchor();
            SetForegroundWindow(self.window);
            TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON,
                anchor.x,
                anchor.y,
                0,
                self.window,
                null(),
            );
            DestroyMenu(menu);
            // Give foreground and keyboard focus back to Explorer after the menu.
            PostMessageW(self.window, WM_NULL, 0, 0);
            Shell_NotifyIconW(NIM_SETFOCUS, &self.notification());
        }
    }

    fn menu_anchor(&self) -> POINT {
        let mut cursor = POINT::default();
        let mut icon = RECT::default();
        let identifier = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: self.window,
            uID: ICON_ID,
            ..Default::default()
        };
        unsafe {
            GetCursorPos(&mut cursor);
            if Shell_NotifyIconGetRect(&identifier, &mut icon) >= 0
                && !(icon.left <= cursor.x
                    && cursor.x < icon.right
                    && icon.top <= cursor.y
                    && cursor.y < icon.bottom)
            {
                // A keyboard invocation should appear beside the icon, even
                // if the mouse is on a different monitor.
                return POINT {
                    x: (icon.left + icon.right) / 2,
                    y: (icon.top + icon.bottom) / 2,
                };
            }
        }
        cursor
    }
}

#[cfg(test)]
const TEST_ICON_FILL: u32 = WM_APP + 100;

fn register_class(instance: HINSTANCE) -> io::Result<()> {
    static CLASS_ERROR: OnceLock<Option<i32>> = OnceLock::new();
    if let Some(error) = *CLASS_ERROR.get_or_init(|| {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        (unsafe { RegisterClassW(&class) } == 0)
            .then(|| io::Error::last_os_error().raw_os_error().unwrap_or(1))
    }) {
        return Err(io::Error::from_raw_os_error(error));
    }
    Ok(())
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state =
        unsafe { (GetWindowLongPtrW(window, GWLP_USERDATA) as *const WindowState).as_ref() };
    if let Some(state) = state {
        match message {
            UPDATE_ICON => state.refresh(),
            ICON_EVENT => {
                let event = lparam as u32 & 0xFFFF;
                match event {
                    NIN_SELECT | NIN_KEYSELECT => state.open(),
                    WM_LBUTTONUP if !state.version4.get() => state.open(),
                    WM_CONTEXTMENU => state.show_menu(),
                    WM_RBUTTONUP if !state.version4.get() => state.show_menu(),
                    _ => {}
                }
            }
            WM_COMMAND if lparam == 0 => {
                if state.menu_open.get() {
                    state.menu_command.set(Some(wparam as u32));
                } else {
                    state.command(wparam as u32);
                }
            }
            #[cfg(test)]
            TEST_ICON_FILL => {
                return state
                    .icon
                    .borrow()
                    .as_ref()
                    .and_then(|cached| cached.fill)
                    .map_or(-1, |fill| fill as LRESULT);
            }
            WM_CLOSE => unsafe {
                EndMenu();
                DestroyWindow(window);
            },
            WM_DESTROY => unsafe {
                state.alive.set(false);
                state.hide();
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                PostQuitMessage(0);
            },
            message if message == state.taskbar_created && message != 0 => {
                state.refresh();
            }
            _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
        }
        0
    } else {
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }
}

struct Icon(HICON);

impl Icon {
    fn from_rgba(image: &RgbaImage) -> Option<Self> {
        let size = image.width();
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };

        // Icons expect premultiplied BGRA, with a monochrome AND mask. The
        // alpha channel in the 32-bit DIB makes the legacy mask unnecessary.
        let stride = size.div_ceil(16) * 2;
        let clear_mask = vec![0u8; (stride * size) as usize];
        let mut bits = null_mut();
        unsafe {
            let color =
                CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if color.is_null() {
                return None;
            }
            if bits.is_null() {
                DeleteObject(color);
                return None;
            }
            let output = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (size * size) as usize);
            for (output, pixel) in output.iter_mut().zip(image.pixels()) {
                let [r, g, b, a] = pixel.0;
                let multiply = |v| (u32::from(v) * u32::from(a) + 127) / 255;
                *output = u32::from_le_bytes([
                    multiply(b) as u8,
                    multiply(g) as u8,
                    multiply(r) as u8,
                    a,
                ]);
            }
            let mask = CreateBitmap(size as i32, size as i32, 1, 1, clear_mask.as_ptr().cast());
            let icon = if mask.is_null() {
                null_mut()
            } else {
                let icon = CreateIconIndirect(&ICONINFO {
                    fIcon: 1,
                    hbmMask: mask,
                    hbmColor: color,
                    ..Default::default()
                });
                DeleteObject(mask);
                icon
            };
            DeleteObject(color);
            (!icon.is_null()).then_some(Self(icon))
        }
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        unsafe { DestroyIcon(self.0) };
    }
}

fn tooltip(title: &str) -> [u16; 128] {
    let mut buffer = [0; 128];
    let mut index = 0;
    for character in title.chars() {
        let length = character.len_utf16();
        if index + length >= buffer.len() {
            break;
        }
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        character.encode_utf16(&mut buffer[index..]);
        index += length;
    }
    buffer
}

fn menu_text(text: &str) -> Vec<u16> {
    let mut wide = Vec::new();
    for character in text.chars().take(128) {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if character == '&' {
            wide.push(b'&' as u16);
        }
        wide.extend_from_slice(character.encode_utf16(&mut [0; 2]));
    }
    wide.push(0);
    wide
}

#[cfg(test)]
mod tests {
    use super::*;

    fn within(mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if condition() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(30));
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows Explorer notification area"]
    fn notification_area_shows_progress_dispatches_actions_and_removes_icon() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GUI_INMENUMODE, GUITHREADINFO, GetGUIThreadInfo, GetWindowThreadProcessId,
            SMTO_ABORTIFHUNG, SendMessageTimeoutW,
        };

        let (send, events) = mpsc::channel();
        let tray = NativeTray::spawn(send).expect("start notification area window");
        let window = tray.window as HWND;
        let identifier = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: window,
            uID: ICON_ID,
            ..Default::default()
        };
        let has_icon =
            || (unsafe { Shell_NotifyIconGetRect(&identifier, &mut RECT::default()) }) >= 0;
        assert!(!has_icon(), "idle icon must be absent");
        let view = |fraction: f32| View {
            title: format!("Convert Here integration test · {fraction:.0}%"),
            details: "Synthetic conversion for Windows Shell testing".into(),
            open: Some("Show test conversion".into()),
            cancel: Some("Cancel test conversion".into()),
            fraction: Some(fraction / 100.0),
        };
        let fill = || {
            let mut result = 0;
            let handled = unsafe {
                SendMessageTimeoutW(
                    window,
                    TEST_ICON_FILL,
                    0,
                    0,
                    SMTO_ABORTIFHUNG,
                    300,
                    &mut result,
                )
            };
            (handled != 0 && result != usize::MAX).then_some(result)
        };

        tray.update(Some(view(20.0)));
        assert!(within(has_icon), "Windows Shell did not register the icon");
        let mut initial = None;
        assert!(
            within(|| {
                initial = fill();
                initial.is_some()
            }),
            "20% icon was not drawn"
        );
        tray.update(Some(view(70.0)));
        assert!(within(|| fill() > initial), "70% icon did not advance");
        assert!(has_icon(), "updating progress removed the icon");

        let notification = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: window,
            uID: ICON_ID,
            ..Default::default()
        };
        let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        assert_ne!(taskbar_created, 0);
        assert_ne!(unsafe { Shell_NotifyIconW(NIM_DELETE, &notification) }, 0);
        assert!(within(|| !has_icon()), "test icon was not removed");
        unsafe { PostMessageW(window, taskbar_created, 0, 0) };
        assert!(within(has_icon), "taskbar restart did not restore the icon");

        unsafe {
            // Send callback and menu command messages only to the HWND owned by
            // this test. No global pointer or keyboard events are generated.
            PostMessageW(window, ICON_EVENT, 0, NIN_SELECT as LPARAM);
            PostMessageW(window, WM_COMMAND, CANCEL_ITEM as WPARAM, 0);
        }
        assert_eq!(
            events.recv_timeout(Duration::from_secs(3)).unwrap(),
            Action::Open
        );
        assert_eq!(
            events.recv_timeout(Duration::from_secs(3)).unwrap(),
            Action::Cancel
        );
        tray.update(None);
        assert!(within(|| !has_icon()), "hidden icon stayed registered");

        tray.update(Some(view(70.0)));
        assert!(within(has_icon), "icon did not reappear");
        unsafe { PostMessageW(window, ICON_EVENT, 0, WM_CONTEXTMENU as LPARAM) };
        let tray_thread = unsafe { GetWindowThreadProcessId(window, null_mut()) };
        let menu_open = within(|| {
            let mut info = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            (unsafe { GetGUIThreadInfo(tray_thread, &mut info) }) != 0
                && info.flags & GUI_INMENUMODE != 0
                && info.hwndMenuOwner == window
        });

        let (finished, closed) = mpsc::channel();
        thread::spawn(move || {
            drop(tray);
            let _ = finished.send(());
        });
        closed
            .recv_timeout(Duration::from_secs(3))
            .expect("tray window did not stop while a menu was open");
        assert!(menu_open, "Windows did not open the native menu");
        assert!(!has_icon(), "dropping the tray left a stale registration");
    }

    #[test]
    fn tooltip_keeps_complete_surrogate_pairs_and_terminates() {
        let title = format!("{}💿", "x".repeat(126));
        let tip = tooltip(&title);
        assert_eq!(String::from_utf16(&tip[..126]).unwrap(), "x".repeat(126));
        assert_eq!(tip[126..], [0, 0]);

        let title = format!("{}💿", "x".repeat(125));
        let tip = tooltip(&title);
        assert_eq!(String::from_utf16(&tip[..127]).unwrap(), title);
        assert_eq!(tip[127], 0);
    }
}
