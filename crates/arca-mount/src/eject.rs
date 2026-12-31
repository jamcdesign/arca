//! The program's event loop, and what lets Windows eject a disk the native way
//! ("Safely Remove Hardware").
//!
//! Windows asks every program holding a disk open whether it may be removed. We
//! answer by letting go of the disk first, so the eject succeeds. The same code
//! notices a disk that was unplugged without ejecting.

use std::cell::RefCell;
use std::ffi::c_void;
use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};

pub enum Event {
    /// Fires a few times per second.
    Tick,
    /// Windows wants to remove the watched disk with this id, or it is already
    /// gone. The handler must close everything it holds on the disk before
    /// returning.
    Remove(u32),
    /// The user pressed Eject for this disk in the panel.
    Eject(u32),
    /// The user asked to close the program.
    Quit,
}

type Hwnd = *mut c_void;
type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

#[repr(C)]
struct WndClassW {
    style: u32,
    wnd_proc: Option<WndProc>,
    cls_extra: i32,
    wnd_extra: i32,
    instance: *mut c_void,
    icon: *mut c_void,
    cursor: *mut c_void,
    background: *mut c_void,
    menu_name: *const u16,
    class_name: *const u16,
}

#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: [i32; 2],
}

#[repr(C)]
struct DevBroadcastHandle {
    size: u32,
    device_type: u32,
    reserved: u32,
    handle: *mut c_void,
    dev_notify: *mut c_void,
    event_guid: [u8; 16],
    name_offset: i32,
    data: [u8; 1],
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Hwnd,
        menu: *mut c_void,
        instance: *mut c_void,
        param: *mut c_void,
    ) -> Hwnd;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostQuitMessage(code: i32);
    fn SetTimer(hwnd: Hwnd, id: usize, millis: u32, callback: *const c_void) -> usize;
    fn RegisterDeviceNotificationW(recipient: Hwnd, filter: *const c_void, flags: u32) -> *mut c_void;
    fn UnregisterDeviceNotification(handle: *mut c_void) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn SHChangeNotify(event: i32, flags: u32, item1: *const c_void, item2: *const c_void);
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetLogicalDrives() -> u32;
}

/// Tells Explorer that a drive appeared or went away, so it shows the change
/// without a manual refresh. `root` is a path such as `E:\`.
pub fn announce_drive(root: &str, present: bool) {
    const SHCNE_DRIVEREMOVED: i32 = 0x80;
    const SHCNE_DRIVEADD: i32 = 0x100;
    const SHCNF_PATHW: u32 = 0x5;
    const SHCNF_FLUSH: u32 = 0x1000;
    let path: Vec<u16> = root.encode_utf16().chain([0]).collect();
    let event = if present { SHCNE_DRIVEADD } else { SHCNE_DRIVEREMOVED };
    // SAFETY: `path` is a NUL-terminated wide string that outlives the call.
    unsafe { SHChangeNotify(event, SHCNF_PATHW | SHCNF_FLUSH, path.as_ptr().cast(), null()) };
}

/// The first drive letter from E: on that nothing uses.
pub fn free_drive_letter() -> Option<char> {
    // SAFETY: no preconditions.
    let used = unsafe { GetLogicalDrives() };
    ('E'..='Z').find(|&letter| used & (1 << (letter as u32 - 'A' as u32)) == 0)
}

const WM_TIMER: u32 = 0x0113;
const WM_DEVICECHANGE: u32 = 0x0219;
const DBT_DEVICEQUERYREMOVE: usize = 0x8001;
const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;
const DBT_DEVTYP_HANDLE: u32 = 6;
/// Parent that makes a window invisible and message-only.
const HWND_MESSAGE: isize = -3;

/// A disk being watched: our own handle on it, kept only so that Windows tells us
/// about its removal.
struct Watched {
    id: u32,
    _device: File,
    notification: *mut c_void,
}

struct State {
    hwnd: Hwnd,
    /// Taken out while it runs, so that it can call back into this module.
    handler: Option<Box<dyn FnMut(Event) -> bool>>,
    watched: Vec<Watched>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Asks Windows to tell us before the disk behind `device` is removed. The handler
/// then gets `Event::Remove(id)`. Only works on the thread inside [`run`].
pub fn watch_device(id: u32, device: File) -> std::io::Result<()> {
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let state = state.as_mut().ok_or(std::io::ErrorKind::NotConnected)?;
        let filter = DevBroadcastHandle {
            size: std::mem::size_of::<DevBroadcastHandle>() as u32,
            device_type: DBT_DEVTYP_HANDLE,
            reserved: 0,
            handle: device.as_raw_handle() as *mut c_void,
            dev_notify: null_mut(),
            event_guid: [0; 16],
            name_offset: 0,
            data: [0],
        };
        // SAFETY: `filter` is a correctly sized DEV_BROADCAST_HANDLE and the file
        // handle stays open until the notification is unregistered.
        let notification = unsafe {
            RegisterDeviceNotificationW(state.hwnd, (&filter as *const DevBroadcastHandle).cast(), 0)
        };
        if notification.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        state.watched.push(Watched { id, _device: device, notification });
        Ok(())
    })
}

/// Stops watching disk `id` and closes our handle on it.
pub fn unwatch_device(id: u32) {
    STATE.with(|state| {
        if let Some(state) = state.borrow_mut().as_mut() {
            state.watched.retain(|w| {
                if w.id == id {
                    // SAFETY: the handle came from RegisterDeviceNotificationW and
                    // is released exactly once, here.
                    unsafe { UnregisterDeviceNotification(w.notification) };
                }
                w.id != id
            });
        }
    });
}

/// Hands an event to the handler from elsewhere on the event-loop thread.
pub fn emit(event: Event) -> bool {
    dispatch(event)
}

fn dispatch(event: Event) -> bool {
    let handler = STATE.with(|s| s.borrow_mut().as_mut().and_then(|s| s.handler.take()));
    let Some(mut handler) = handler else { return false };
    let quit = handler(event);
    STATE.with(|s| {
        if let Some(state) = s.borrow_mut().as_mut() {
            state.handler = Some(handler);
        }
    });
    quit
}

unsafe extern "system" fn wnd_proc(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
    let quit = match (msg, wparam) {
        (WM_TIMER, _) => dispatch(Event::Tick),
        (crate::ui::WM_TRAY, _) => {
            crate::ui::on_tray(lparam);
            false
        }
        (WM_DEVICECHANGE, DBT_DEVICEQUERYREMOVE | DBT_DEVICEREMOVECOMPLETE) if lparam != 0 => {
            // SAFETY: for these events Windows passes a DEV_BROADCAST_HDR, whose
            // first three fields every variant shares; the rest is read only
            // when the header says it is the handle variant.
            let which = unsafe {
                let info = lparam as *const DevBroadcastHandle;
                ((*info).device_type == DBT_DEVTYP_HANDLE).then(|| (*info).dev_notify)
            };
            let id = which.and_then(|notification| {
                STATE.with(|s| {
                    let state = s.borrow();
                    let watched = &state.as_ref()?.watched;
                    watched.iter().find(|w| w.notification == notification).map(|w| w.id)
                })
            });
            match id {
                Some(id) => {
                    unwatch_device(id);
                    dispatch(Event::Remove(id))
                }
                None => false,
            }
        }
        // SAFETY: forwarding the arguments Windows gave us.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    };
    if quit {
        // SAFETY: no preconditions.
        unsafe { PostQuitMessage(0) };
    }
    // TRUE: for a removal query this grants the removal.
    1
}

/// Runs until `handler` returns true for an event. With `tray`, shows the tray
/// icon and its panel meanwhile.
pub fn run(handler: Box<dyn FnMut(Event) -> bool>, tray: bool) -> std::io::Result<()> {
    let class_name: Vec<u16> = "ArcaMountWindow\0".encode_utf16().collect();
    // SAFETY: plain Win32 window creation; every pointer passed outlives its call.
    let hwnd = unsafe {
        let instance = GetModuleHandleW(null());
        let class = WndClassW {
            style: 0,
            wnd_proc: Some(wnd_proc),
            cls_extra: 0,
            wnd_extra: 0,
            instance,
            icon: null_mut(),
            cursor: null_mut(),
            background: null_mut(),
            menu_name: null(),
            class_name: class_name.as_ptr(),
        };
        if RegisterClassW(&class) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE as Hwnd,
            null_mut(),
            instance,
            null_mut(),
        )
    };
    if hwnd.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    STATE.with(|state| {
        *state.borrow_mut() = Some(State { hwnd, handler: Some(handler), watched: Vec::new() })
    });
    if tray {
        crate::ui::init(hwnd);
    }

    // SAFETY: standard message loop on the thread that owns the window.
    unsafe {
        SetTimer(hwnd, 1, 300, null());
        let mut msg = std::mem::zeroed::<Msg>();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    }
    if tray {
        crate::ui::shutdown();
    }
    // Dropping the state drops the handler and whatever it still holds.
    let state = STATE.with(|state| state.borrow_mut().take());
    if let Some(state) = state {
        for w in &state.watched {
            // SAFETY: each handle is released exactly once.
            unsafe { UnregisterDeviceNotification(w.notification) };
        }
    }
    Ok(())
}
