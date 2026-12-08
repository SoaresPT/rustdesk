//! Pen (stylus) input on Windows.
//!
//! Controlled side: `inject_pen` feeds a `PenEvent` into Windows Ink through a synthetic
//! pointer device, so apps that read pen input from the OS (WM_POINTER / Windows Ink)
//! see pressure, tilt, barrel button and eraser. WinTab-only apps do not see it.
//!
//! Controller side: the Flutter 3.24 Windows embedder discards pen input (it drops the
//! mouse messages Windows synthesizes from a pen). `enable_pen_capture` installs a
//! message hook on the UI thread that remembers the latest pen state from the
//! `WM_POINTER*` messages and clears the pen signature on the synthesized mouse messages,
//! so Flutter forwards them as mouse events. `pen_event_from_mouse` then turns such a
//! mouse event back into a `PenEvent`. This part can go once Flutter handles pens itself.
//!
//! All pointer APIs are resolved at runtime: they do not exist on Windows 7.

use crate::input::{
    MOUSE_BUTTON_LEFT, MOUSE_BUTTON_RIGHT, MOUSE_TYPE_DOWN, MOUSE_TYPE_MASK, MOUSE_TYPE_MOVE,
    MOUSE_TYPE_UP,
};
use base::message_proto::{pen_event::Type as PenType, PenEvent};
use hbb_common::log;
use std::{
    ffi::CString,
    ptr::null_mut,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use winapi::{
    shared::{
        minwindef::{BOOL, FALSE, LPARAM, LRESULT, UINT, WPARAM},
        windef::{HWND, POINT, RECT},
    },
    um::{
        libloaderapi::{GetProcAddress, LoadLibraryA},
        processthreadsapi::GetCurrentThreadId,
        winnt::HANDLE,
        winuser::{
            CallNextHookEx, GetMessageExtraInfo, SetMessageExtraInfo, SetWindowsHookExW,
            HC_ACTION, MSG, PM_REMOVE, WH_GETMESSAGE, WM_LBUTTONDOWN, WM_LBUTTONUP,
            WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP,
        },
    },
};

pub const PEN_BUTTON_TIP: u32 = 1;
pub const PEN_BUTTON_BARREL: u32 = 2;
pub const PEN_BUTTON_ERASER: u32 = 4;
pub const PEN_MAX_PRESSURE: u32 = 1024;

const PT_PEN: UINT = 3;
const POINTER_FEEDBACK_DEFAULT: UINT = 1;

const POINTER_FLAG_INRANGE: u32 = 0x0000_0002;
const POINTER_FLAG_INCONTACT: u32 = 0x0000_0004;
const POINTER_FLAG_FIRSTBUTTON: u32 = 0x0000_0010;
const POINTER_FLAG_SECONDBUTTON: u32 = 0x0000_0020;
const POINTER_FLAG_PRIMARY: u32 = 0x0000_2000;
const POINTER_FLAG_DOWN: u32 = 0x0001_0000;
const POINTER_FLAG_UPDATE: u32 = 0x0002_0000;
const POINTER_FLAG_UP: u32 = 0x0004_0000;

const POINTER_CHANGE_NONE: u32 = 0;
const POINTER_CHANGE_FIRSTBUTTON_DOWN: u32 = 1;
const POINTER_CHANGE_FIRSTBUTTON_UP: u32 = 2;

const PEN_FLAG_BARREL: u32 = 0x1;
const PEN_FLAG_INVERTED: u32 = 0x2;
const PEN_FLAG_ERASER: u32 = 0x4;
const PEN_MASK_PRESSURE: u32 = 0x1;
const PEN_MASK_ROTATION: u32 = 0x2;
const PEN_MASK_TILT_X: u32 = 0x4;
const PEN_MASK_TILT_Y: u32 = 0x8;

const WM_POINTERUPDATE: UINT = 0x0245;
const WM_POINTERDOWN: UINT = 0x0246;
const WM_POINTERUP: UINT = 0x0247;
const WM_POINTERLEAVE: UINT = 0x024A;

// https://learn.microsoft.com/windows/win32/tablet/system-events-and-mouse-messages
const MOUSE_FROM_PEN_SIGNATURE: u32 = 0xFF51_5700;
const MOUSE_FROM_PEN_MASK: u32 = 0xFFFF_FF00;
const MOUSE_FROM_TOUCH_BIT: u32 = 0x80;

// How long a captured pen state may precede the mouse event it belongs to.
const CAPTURE_MAX_AGE: Duration = Duration::from_millis(150);
// Windows cancels an injected contact that is not updated for about a second, which
// would cut a stroke while the pen rests. Repeat the last contact frame meanwhile.
const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(50);

#[repr(C)]
#[derive(Clone, Copy)]
struct PointerInfo {
    pointer_type: UINT,
    pointer_id: u32,
    frame_id: u32,
    pointer_flags: u32,
    source_device: HANDLE,
    hwnd_target: HWND,
    pt_pixel_location: POINT,
    pt_himetric_location: POINT,
    pt_pixel_location_raw: POINT,
    pt_himetric_location_raw: POINT,
    dw_time: u32,
    history_count: u32,
    input_data: i32,
    dw_key_states: u32,
    performance_count: u64,
    button_change_type: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PointerPenInfo {
    pointer_info: PointerInfo,
    pen_flags: u32,
    pen_mask: u32,
    pressure: u32,
    rotation: u32,
    tilt_x: i32,
    tilt_y: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PointerTouchInfo {
    pointer_info: PointerInfo,
    touch_flags: u32,
    touch_mask: u32,
    rc_contact: RECT,
    rc_contact_raw: RECT,
    orientation: u32,
    pressure: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
union PointerTypeUnion {
    pen: PointerPenInfo,
    touch: PointerTouchInfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PointerTypeInfo {
    pointer_type: UINT,
    u: PointerTypeUnion,
}

unsafe impl Send for PointerTypeInfo {}

type CreateSyntheticPointerDeviceFn = unsafe extern "system" fn(UINT, u32, UINT) -> HANDLE;
type InjectSyntheticPointerInputFn =
    unsafe extern "system" fn(HANDLE, *const PointerTypeInfo, u32) -> BOOL;
type GetPointerTypeFn = unsafe extern "system" fn(u32, *mut UINT) -> BOOL;
type GetPointerPenInfoFn = unsafe extern "system" fn(u32, *mut PointerPenInfo) -> BOOL;

#[derive(Clone, Copy)]
struct Procs {
    create_device: CreateSyntheticPointerDeviceFn,
    inject: InjectSyntheticPointerInputFn,
    get_pointer_type: GetPointerTypeFn,
    get_pen_info: GetPointerPenInfoFn,
}

static PROCS: OnceLock<Option<Procs>> = OnceLock::new();
static DEVICE: Mutex<Option<usize>> = Mutex::new(None);
// The last injected contact frame, repeated by the keepalive thread until the pen lifts.
static CONTACT: Mutex<Option<(PointerTypeInfo, Instant)>> = Mutex::new(None);
static KEEPALIVE: OnceLock<()> = OnceLock::new();
static HOOKED_THREADS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static CAPTURE: Mutex<Option<(CapturedPen, Instant)>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CapturedPen {
    pub pressure: u32,
    pub tilt_x: i32,
    pub tilt_y: i32,
    pub rotation: u32,
    pub barrel: bool,
    pub eraser: bool,
    pub in_contact: bool,
    pub in_range: bool,
}

fn procs() -> Option<Procs> {
    *PROCS.get_or_init(|| unsafe { load_procs() })
}

unsafe fn load_procs() -> Option<Procs> {
    let user32 = LoadLibraryA(CString::new("user32.dll").ok()?.as_ptr());
    if user32.is_null() {
        return None;
    }
    let get = |name: &str| {
        let name = CString::new(name).ok()?;
        let p = GetProcAddress(user32, name.as_ptr());
        if p.is_null() {
            None
        } else {
            Some(p)
        }
    };
    Some(Procs {
        create_device: std::mem::transmute(get("CreateSyntheticPointerDevice")?),
        inject: std::mem::transmute(get("InjectSyntheticPointerInput")?),
        get_pointer_type: std::mem::transmute(get("GetPointerType")?),
        get_pen_info: std::mem::transmute(get("GetPointerPenInfo")?),
    })
}

/// Whether this Windows can inject pen input (Windows 10 1809 or later).
pub fn pen_supported() -> bool {
    procs().is_some()
}

fn pointer_flags(type_: PenType, buttons: u32) -> u32 {
    let mut flags = match type_ {
        PenType::HOVER => POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE,
        PenType::DOWN => POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
        PenType::MOVE => POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_UPDATE,
        // The next hover frame puts the pen back in range.
        PenType::UP => POINTER_FLAG_UP,
        PenType::LEAVE => POINTER_FLAG_UPDATE,
    };
    if flags & POINTER_FLAG_INCONTACT != 0 {
        flags |= POINTER_FLAG_FIRSTBUTTON;
    }
    if buttons & PEN_BUTTON_BARREL != 0 && flags & POINTER_FLAG_INRANGE != 0 {
        flags |= POINTER_FLAG_SECONDBUTTON;
    }
    flags | POINTER_FLAG_PRIMARY
}

fn button_change(type_: PenType) -> u32 {
    match type_ {
        PenType::DOWN => POINTER_CHANGE_FIRSTBUTTON_DOWN,
        PenType::UP => POINTER_CHANGE_FIRSTBUTTON_UP,
        _ => POINTER_CHANGE_NONE,
    }
}

fn pen_flags(buttons: u32) -> u32 {
    let mut flags = 0;
    if buttons & PEN_BUTTON_BARREL != 0 {
        flags |= PEN_FLAG_BARREL;
    }
    if buttons & PEN_BUTTON_ERASER != 0 {
        flags |= PEN_FLAG_INVERTED | PEN_FLAG_ERASER;
    }
    flags
}

fn pen_type_info(evt: &PenEvent) -> PointerTypeInfo {
    let type_ = evt.type_.enum_value_or_default();
    let in_contact = matches!(type_, PenType::DOWN | PenType::MOVE);
    let location = POINT { x: evt.x, y: evt.y };
    let pen = PointerPenInfo {
        pointer_info: PointerInfo {
            pointer_type: PT_PEN,
            pointer_id: 0,
            frame_id: 0,
            pointer_flags: pointer_flags(type_, evt.buttons),
            source_device: null_mut(),
            hwnd_target: null_mut(),
            pt_pixel_location: location,
            pt_himetric_location: POINT { x: 0, y: 0 },
            pt_pixel_location_raw: location,
            pt_himetric_location_raw: POINT { x: 0, y: 0 },
            dw_time: 0,
            history_count: 1,
            input_data: 0,
            dw_key_states: 0,
            performance_count: 0,
            button_change_type: button_change(type_),
        },
        pen_flags: pen_flags(evt.buttons),
        pen_mask: PEN_MASK_PRESSURE | PEN_MASK_ROTATION | PEN_MASK_TILT_X | PEN_MASK_TILT_Y,
        pressure: if in_contact {
            evt.pressure.min(PEN_MAX_PRESSURE)
        } else {
            0
        },
        rotation: evt.rotation % 360,
        tilt_x: evt.tilt_x.clamp(-90, 90),
        tilt_y: evt.tilt_y.clamp(-90, 90),
    };
    PointerTypeInfo {
        pointer_type: PT_PEN,
        u: PointerTypeUnion { pen },
    }
}

/// The frame to repeat while the pen rests in contact: the same frame as an update.
fn keepalive_frame(mut info: PointerTypeInfo) -> Option<PointerTypeInfo> {
    let pointer = unsafe { &mut info.u.pen.pointer_info };
    if pointer.pointer_flags & POINTER_FLAG_INCONTACT == 0 {
        return None;
    }
    pointer.pointer_flags = (pointer.pointer_flags & !POINTER_FLAG_DOWN) | POINTER_FLAG_UPDATE;
    pointer.button_change_type = POINTER_CHANGE_NONE;
    Some(info)
}

fn inject(procs: &Procs, info: &PointerTypeInfo) -> bool {
    let mut device = DEVICE.lock().unwrap();
    if device.is_none() {
        let handle = unsafe { (procs.create_device)(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT) };
        if handle.is_null() {
            hbb_common::throttled_log!(
                Duration::from_secs(60),
                warn,
                "CreateSyntheticPointerDevice failed: {}",
                std::io::Error::last_os_error()
            );
            return false;
        }
        *device = Some(handle as usize);
    }
    let Some(handle) = *device else {
        return false;
    };
    if unsafe { (procs.inject)(handle as HANDLE, info, 1) } == FALSE {
        hbb_common::throttled_log!(
            Duration::from_secs(60),
            warn,
            "InjectSyntheticPointerInput failed: {}",
            std::io::Error::last_os_error()
        );
        return false;
    }
    true
}

fn start_keepalive(procs: Procs) {
    KEEPALIVE.get_or_init(|| {
        std::thread::spawn(move || loop {
            std::thread::sleep(KEEPALIVE_INTERVAL);
            let mut contact = CONTACT.lock().unwrap();
            if let Some((info, at)) = contact.as_mut() {
                if at.elapsed() >= KEEPALIVE_INTERVAL {
                    inject(&procs, info);
                    *at = Instant::now();
                }
            }
        });
    });
}

/// Inject one pen event into the local desktop. `x`/`y` are screen pixels, the same
/// space `MouseEvent` uses.
pub fn inject_pen(evt: &PenEvent) {
    let Some(procs) = procs() else {
        return;
    };
    super::try_change_desktop();
    let info = pen_type_info(evt);
    let mut contact = CONTACT.lock().unwrap();
    if !inject(&procs, &info) {
        *contact = None;
        return;
    }
    *contact = keepalive_frame(info).map(|frame| (frame, Instant::now()));
    if contact.is_some() {
        start_keepalive(procs);
    }
}

/// Install the pen capture hook for the calling (UI) thread. Returns whether pen state
/// will be available to `pen_event_from_mouse`.
pub fn enable_pen_capture() -> bool {
    if procs().is_none() {
        return false;
    }
    let thread = unsafe { GetCurrentThreadId() };
    let mut hooked = HOOKED_THREADS.lock().unwrap();
    if hooked.contains(&thread) {
        return true;
    }
    let hook =
        unsafe { SetWindowsHookExW(WH_GETMESSAGE, Some(get_message_hook), null_mut(), thread) };
    if hook.is_null() {
        log::warn!(
            "pen capture hook failed: {}",
            std::io::Error::last_os_error()
        );
        return false;
    }
    hooked.push(thread);
    true
}

unsafe extern "system" fn get_message_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION && wparam == PM_REMOVE as WPARAM && lparam != 0 {
        on_message(&*(lparam as *const MSG));
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

unsafe fn on_message(msg: &MSG) {
    match msg.message {
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP => {
            capture_pointer((msg.wParam & 0xffff) as u32);
        }
        WM_POINTERLEAVE => {
            if let Some((pen, at)) = CAPTURE.lock().unwrap().as_mut() {
                pen.in_range = false;
                pen.in_contact = false;
                *at = Instant::now();
            }
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_MBUTTONDOWN | WM_MBUTTONUP => {
            if mouse_is_from_pen(GetMessageExtraInfo()) {
                SetMessageExtraInfo(0);
            }
        }
        _ => {}
    }
}

fn mouse_is_from_pen(extra_info: LPARAM) -> bool {
    let info = extra_info as u32;
    info & MOUSE_FROM_PEN_MASK == MOUSE_FROM_PEN_SIGNATURE && info & MOUSE_FROM_TOUCH_BIT == 0
}

unsafe fn capture_pointer(pointer_id: u32) {
    let Some(procs) = procs() else {
        return;
    };
    let mut pointer_type: UINT = 0;
    if (procs.get_pointer_type)(pointer_id, &mut pointer_type) == FALSE || pointer_type != PT_PEN
    {
        return;
    }
    let mut info: PointerPenInfo = std::mem::zeroed();
    if (procs.get_pen_info)(pointer_id, &mut info) == FALSE {
        return;
    }
    let flags = info.pointer_info.pointer_flags;
    let pen = CapturedPen {
        pressure: info.pressure.min(PEN_MAX_PRESSURE),
        tilt_x: info.tilt_x,
        tilt_y: info.tilt_y,
        rotation: info.rotation % 360,
        barrel: info.pen_flags & PEN_FLAG_BARREL != 0,
        eraser: info.pen_flags & (PEN_FLAG_INVERTED | PEN_FLAG_ERASER) != 0,
        in_contact: flags & POINTER_FLAG_INCONTACT != 0,
        in_range: flags & POINTER_FLAG_INRANGE != 0,
    };
    *CAPTURE.lock().unwrap() = Some((pen, Instant::now()));
}

/// The pen state captured by the hook, if a pen is in range and was seen recently.
fn recent_pen() -> Option<CapturedPen> {
    let (pen, at) = (*CAPTURE.lock().unwrap())?;
    if !pen.in_range || at.elapsed() > CAPTURE_MAX_AGE {
        return None;
    }
    Some(pen)
}

/// Turn a mouse event Flutter produced from a pen back into the pen event it came from.
/// `mask`, `x`, `y` are the arguments of `Session::send_mouse`. Returns `None` for real
/// mouse input and for event types a pen does not produce (wheel, relative moves).
pub fn pen_event_from_mouse(mask: i32, x: i32, y: i32) -> Option<PenEvent> {
    let pen = recent_pen()?;
    pen_event_from_captured(&pen, mask, x, y)
}

fn pen_event_from_captured(pen: &CapturedPen, mask: i32, x: i32, y: i32) -> Option<PenEvent> {
    let evt_type = mask & MOUSE_TYPE_MASK;
    let mouse_buttons = mask >> 3;
    let pen_button = mouse_buttons == MOUSE_BUTTON_LEFT || mouse_buttons == MOUSE_BUTTON_RIGHT;
    let type_ = match evt_type {
        MOUSE_TYPE_DOWN if pen_button => PenType::DOWN,
        MOUSE_TYPE_UP if pen_button => PenType::UP,
        MOUSE_TYPE_MOVE if pen.in_contact => PenType::MOVE,
        MOUSE_TYPE_MOVE => PenType::HOVER,
        _ => return None,
    };
    let in_contact = matches!(type_, PenType::DOWN | PenType::MOVE);
    let mut buttons = 0;
    if in_contact {
        buttons |= PEN_BUTTON_TIP;
    }
    if pen.barrel {
        buttons |= PEN_BUTTON_BARREL;
    }
    if pen.eraser {
        buttons |= PEN_BUTTON_ERASER;
    }
    Some(PenEvent {
        type_: type_.into(),
        x,
        y,
        pressure: if in_contact { pen.pressure } else { 0 },
        tilt_x: pen.tilt_x,
        tilt_y: pen.tilt_y,
        rotation: pen.rotation,
        buttons,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn struct_layouts_match_winuser() {
        assert_eq!(std::mem::size_of::<PointerInfo>(), 96);
        assert_eq!(std::mem::size_of::<PointerPenInfo>(), 120);
        assert_eq!(std::mem::size_of::<PointerTouchInfo>(), 144);
        assert_eq!(std::mem::size_of::<PointerTypeInfo>(), 152);
    }

    #[test]
    fn contact_and_hover_flags() {
        let down = pointer_flags(PenType::DOWN, PEN_BUTTON_TIP);
        assert_eq!(
            down,
            POINTER_FLAG_INRANGE
                | POINTER_FLAG_INCONTACT
                | POINTER_FLAG_DOWN
                | POINTER_FLAG_FIRSTBUTTON
                | POINTER_FLAG_PRIMARY
        );
        let hover = pointer_flags(PenType::HOVER, PEN_BUTTON_BARREL);
        assert_eq!(
            hover,
            POINTER_FLAG_INRANGE
                | POINTER_FLAG_UPDATE
                | POINTER_FLAG_SECONDBUTTON
                | POINTER_FLAG_PRIMARY
        );
        assert_eq!(
            pointer_flags(PenType::UP, PEN_BUTTON_BARREL),
            POINTER_FLAG_UP | POINTER_FLAG_PRIMARY
        );
        assert_eq!(
            pointer_flags(PenType::LEAVE, PEN_BUTTON_BARREL),
            POINTER_FLAG_UPDATE | POINTER_FLAG_PRIMARY
        );
    }

    #[test]
    fn eraser_and_barrel_pen_flags() {
        assert_eq!(
            pen_flags(PEN_BUTTON_ERASER | PEN_BUTTON_TIP),
            PEN_FLAG_INVERTED | PEN_FLAG_ERASER
        );
        assert_eq!(pen_flags(PEN_BUTTON_BARREL), PEN_FLAG_BARREL);
        assert_eq!(pen_flags(PEN_BUTTON_TIP), 0);
    }

    #[test]
    fn hover_pressure_is_zero_and_contact_pressure_is_capped() {
        let mut evt = PenEvent {
            pressure: 5000,
            ..Default::default()
        };
        evt.type_ = PenType::HOVER.into();
        assert_eq!(unsafe { pen_type_info(&evt).u.pen }.pressure, 0);
        evt.type_ = PenType::MOVE.into();
        assert_eq!(unsafe { pen_type_info(&evt).u.pen }.pressure, PEN_MAX_PRESSURE);
    }

    #[test]
    fn only_contact_frames_are_kept_alive_as_updates() {
        let mut evt = PenEvent::default();
        evt.type_ = PenType::DOWN.into();
        let frame = keepalive_frame(pen_type_info(&evt)).unwrap();
        let pen = unsafe { frame.u.pen };
        assert_eq!(pen.pointer_info.pointer_flags & POINTER_FLAG_DOWN, 0);
        assert_ne!(pen.pointer_info.pointer_flags & POINTER_FLAG_UPDATE, 0);
        assert_ne!(pen.pointer_info.pointer_flags & POINTER_FLAG_INCONTACT, 0);
        assert_eq!(pen.pointer_info.button_change_type, POINTER_CHANGE_NONE);
        for t in [PenType::HOVER, PenType::UP, PenType::LEAVE] {
            evt.type_ = t.into();
            assert!(keepalive_frame(pen_type_info(&evt)).is_none());
        }
    }

    #[test]
    fn pen_signature_is_told_apart_from_touch_and_mouse() {
        assert!(mouse_is_from_pen(0xFF51_5700u32 as i32 as LPARAM));
        assert!(mouse_is_from_pen(0xFF51_5701u32 as i32 as LPARAM));
        assert!(!mouse_is_from_pen(0xFF51_5780u32 as i32 as LPARAM));
        assert!(!mouse_is_from_pen(0));
    }

    #[test]
    fn mouse_from_pen_becomes_pen_event() {
        let pen = CapturedPen {
            pressure: 300,
            tilt_x: 10,
            tilt_y: -5,
            rotation: 0,
            barrel: true,
            eraser: false,
            in_contact: true,
            in_range: true,
        };
        let down = pen_event_from_captured(&pen, MOUSE_TYPE_DOWN | (MOUSE_BUTTON_LEFT << 3), 7, 9)
            .unwrap();
        assert_eq!(down.type_.enum_value(), Ok(PenType::DOWN));
        assert_eq!((down.x, down.y, down.pressure), (7, 9, 300));
        assert_eq!(down.buttons, PEN_BUTTON_TIP | PEN_BUTTON_BARREL);
        assert_eq!((down.tilt_x, down.tilt_y), (10, -5));

        let hover_pen = CapturedPen {
            in_contact: false,
            ..pen
        };
        let hover = pen_event_from_captured(&hover_pen, MOUSE_TYPE_MOVE, 1, 2).unwrap();
        assert_eq!(hover.type_.enum_value(), Ok(PenType::HOVER));
        assert_eq!(hover.pressure, 0);
        assert_eq!(hover.buttons, PEN_BUTTON_BARREL);

        assert!(pen_event_from_captured(&pen, crate::input::MOUSE_TYPE_WHEEL, 0, 0).is_none());
    }
}
