use crate::view_state::{
    MAX_WINDOW_HEIGHT, MAX_WINDOW_WIDTH, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::GetDpiForWindow,
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GCLP_HICON, GCLP_HICONSM, ICON_BIG, ICON_SMALL, IMAGE_ICON, IsZoomed,
            LR_SHARED, LoadImageW, SWP_NOSIZE, SendMessageW, SetClassLongPtrW, WINDOWPOS,
            WM_NCDESTROY, WM_SETICON, WM_WINDOWPOSCHANGING,
        },
    },
};

pub(crate) fn install(window: &slint::Window) {
    // The first event runs on the owning thread with the native window ready.
    let mut pending = true;
    window.on_winit_window_event(move |window, _| {
        if pending {
            let hwnd = window.with_winit_window(|window| {
                let handle = window.window_handle().ok()?;
                let RawWindowHandle::Win32(handle) = handle.as_raw() else {
                    return None;
                };
                Some(handle.hwnd.get() as HWND)
            });
            if let Some(Some(hwnd)) = hwnd {
                pending = false;
                // Let DWM draw the same soft rounded corners as other
                // Windows 11 windows (it is a no-op on older versions).
                let preference: i32 = DWMWCP_ROUND;
                unsafe {
                    DwmSetWindowAttribute(
                        hwnd,
                        DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                        &preference as *const i32 as *const std::ffi::c_void,
                        std::mem::size_of::<i32>() as u32,
                    )
                };
                // The executable embeds the icon (assets/icon.rc, ID 1). Set it
                // on the window and its class so Alt-Tab and the taskbar use it
                // instead of the generic placeholder.
                unsafe {
                    let instance = GetModuleHandleW(std::ptr::null());
                    // LoadImageW accepts an integer resource ID in the pointer slot.
                    let id = std::ptr::without_provenance(1);
                    let big = LoadImageW(instance, id, IMAGE_ICON, 32, 32, LR_SHARED);
                    let small = LoadImageW(instance, id, IMAGE_ICON, 16, 16, LR_SHARED);
                    if !big.is_null() {
                        SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, big as isize);
                        SetClassLongPtrW(hwnd, GCLP_HICON, big as isize);
                    }
                    if !small.is_null() {
                        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as isize);
                        SetClassLongPtrW(hwnd, GCLP_HICONSM, small as isize);
                    }
                }
                if unsafe { SetWindowSubclass(hwnd, Some(limit_resize), 1, 0) } == 0 {
                    eprintln!("Couldn't install the Stocks window size limit.");
                }
            }
        }
        EventResult::Propagate
    });
}

unsafe extern "system" fn limit_resize(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    if message == WM_WINDOWPOSCHANGING && lparam != 0 {
        // Windows permits adjusting the proposed size before it reaches the
        // renderer. External SetWindowPos calls can bypass track-size limits.
        let proposed = unsafe { &mut *(lparam as *mut WINDOWPOS) };
        // A maximized window may legitimately fill a display larger than the
        // app's own size limit; only clamp normal windows.
        if proposed.flags & SWP_NOSIZE == 0 && unsafe { IsZoomed(hwnd) } == 0 {
            let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
            proposed.cx = proposed.cx.clamp(
                (MIN_WINDOW_WIDTH * scale).round() as i32,
                (MAX_WINDOW_WIDTH * scale).round() as i32,
            );
            proposed.cy = proposed.cy.clamp(
                (MIN_WINDOW_HEIGHT * scale).round() as i32,
                (MAX_WINDOW_HEIGHT * scale).round() as i32,
            );
        }
    } else if message == WM_NCDESTROY {
        unsafe { RemoveWindowSubclass(hwnd, Some(limit_resize), id) };
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}
