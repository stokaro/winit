#![allow(non_snake_case, unused_unsafe)]

use std::sync::Once;

use windows_sys::Win32::Foundation::{HWND, RECT, S_OK};
use windows_sys::Win32::Graphics::Gdi::{
    GetDC, GetDeviceCaps, MonitorFromWindow, HMONITOR, LOGPIXELSX, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    MDT_EFFECTIVE_DPI, PROCESS_PER_MONITOR_DPI_AWARE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::IsProcessDPIAware;

use crate::dpi::PhysicalSize;
use crate::platform_impl::platform::util::{
    ENABLE_NON_CLIENT_DPI_SCALING, GET_DPI_FOR_MONITOR, GET_DPI_FOR_WINDOW, SET_PROCESS_DPI_AWARE,
    SET_PROCESS_DPI_AWARENESS, SET_PROCESS_DPI_AWARENESS_CONTEXT,
};

pub fn become_dpi_aware() {
    static ENABLE_DPI_AWARENESS: Once = Once::new();
    ENABLE_DPI_AWARENESS.call_once(|| {
        unsafe {
            if let Some(SetProcessDpiAwarenessContext) = *SET_PROCESS_DPI_AWARENESS_CONTEXT {
                // We are on Windows 10 Anniversary Update (1607) or later.
                if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
                    == false.into()
                {
                    // V2 only works with Windows 10 Creators Update (1703). Try using the older
                    // V1 if we can't set V2.
                    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
                }
            } else if let Some(SetProcessDpiAwareness) = *SET_PROCESS_DPI_AWARENESS {
                // We are on Windows 8.1 or later.
                SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
            } else if let Some(SetProcessDPIAware) = *SET_PROCESS_DPI_AWARE {
                // We are on Vista or later.
                SetProcessDPIAware();
            }
        }
    });
}

pub fn enable_non_client_dpi_scaling(hwnd: HWND) {
    unsafe {
        if let Some(EnableNonClientDpiScaling) = *ENABLE_NON_CLIENT_DPI_SCALING {
            EnableNonClientDpiScaling(hwnd);
        }
    }
}

pub fn get_monitor_dpi(hmonitor: HMONITOR) -> Option<u32> {
    unsafe {
        if let Some(GetDpiForMonitor) = *GET_DPI_FOR_MONITOR {
            // We are on Windows 8.1 or later.
            let mut dpi_x = 0;
            let mut dpi_y = 0;
            if GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) == S_OK {
                // MSDN says that "the values of *dpiX and *dpiY are identical. You only need to
                // record one of the values to determine the DPI and respond appropriately".
                // https://msdn.microsoft.com/en-us/library/windows/desktop/dn280510(v=vs.85).aspx
                return Some(dpi_x);
            }
        }
    }
    None
}

pub const BASE_DPI: u32 = 96;
pub fn dpi_to_scale_factor(dpi: u32) -> f64 {
    dpi as f64 / BASE_DPI as f64
}

pub unsafe fn hwnd_dpi(hwnd: HWND) -> u32 {
    let hdc = unsafe { GetDC(hwnd) };
    if hdc == 0 {
        panic!("[winit] `GetDC` returned null!");
    }
    if let Some(GetDpiForWindow) = *GET_DPI_FOR_WINDOW {
        // We are on Windows 10 Anniversary Update (1607) or later.
        match unsafe { GetDpiForWindow(hwnd) } {
            0 => BASE_DPI, // 0 is returned if hwnd is invalid
            dpi => dpi,
        }
    } else if let Some(GetDpiForMonitor) = *GET_DPI_FOR_MONITOR {
        // We are on Windows 8.1 or later.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if monitor == 0 {
            return BASE_DPI;
        }

        let mut dpi_x = 0;
        let mut dpi_y = 0;
        if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) } == S_OK {
            dpi_x
        } else {
            BASE_DPI
        }
    } else {
        // We are on Vista or later.
        if unsafe { IsProcessDPIAware() } != false.into() {
            // If the process is DPI aware, then scaling must be handled by the application using
            // this DPI value.
            unsafe { GetDeviceCaps(hdc, LOGPIXELSX as i32) as u32 }
        } else {
            // If the process is DPI unaware, then scaling is performed by the OS; we thus return
            // 96 (scale factor 1.0) to prevent the window from being re-scaled by both the
            // application and the WM.
            BASE_DPI
        }
    }
}

/// The thickness of each side of the frame between a window's outer and inner rectangles.
pub fn frame_thickness(outer: RECT, inner: RECT) -> RECT {
    RECT {
        left: inner.left - outer.left,
        top: inner.top - outer.top,
        right: outer.right - inner.right,
        bottom: outer.bottom - inner.bottom,
    }
}

/// The inner size that the outer rectangle `outer` leaves at `new_scale_factor`, for a window
/// whose frame was `frame` thick at `old_scale_factor`.
///
/// The frame is measured rather than computed from the window styles: an application can draw
/// its own title bar inside the client area, where `AdjustWindowRectEx` would add a caption that
/// the window does not have.
pub fn inner_size_within(
    outer: RECT,
    frame: RECT,
    old_scale_factor: f64,
    new_scale_factor: f64,
) -> PhysicalSize<u32> {
    let scaled = |side: i32| (side as f64 * new_scale_factor / old_scale_factor).round() as i32;
    let width = outer.right - outer.left - scaled(frame.left) - scaled(frame.right);
    let height = outer.bottom - outer.top - scaled(frame.top) - scaled(frame.bottom);
    PhysicalSize::new(width.max(0) as u32, height.max(0) as u32)
}

/// `rect` with the same top-left corner, grown or shrunk by as much as `to` differs from `from`.
pub fn resized(rect: RECT, from: PhysicalSize<u32>, to: PhysicalSize<u32>) -> RECT {
    RECT {
        right: rect.right + (to.width as i32 - from.width as i32),
        bottom: rect.bottom + (to.height as i32 - from.height as i32),
        ..rect
    }
}

/// `rect` moved so that its top-left corner is at `(left, top)`.
pub fn moved_to(rect: RECT, left: i32, top: i32) -> RECT {
    RECT {
        left,
        top,
        right: left + (rect.right - rect.left),
        bottom: top + (rect.bottom - rect.top),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    fn sides(rect: RECT) -> (i32, i32, i32, i32) {
        (rect.left, rect.top, rect.right, rect.bottom)
    }

    #[test]
    fn the_frame_is_measured_on_each_side() {
        let frame = frame_thickness(rect(100, 50, 1396, 858), rect(108, 81, 1388, 850));
        assert_eq!(sides(frame), (8, 31, 8, 8));
    }

    #[test]
    fn a_standard_frame_is_scaled_with_the_window() {
        // A window with a standard caption, 1280 x 800 inside and 1296 x 839 outside, moving from
        // 100% to 150%: Windows suggests the outer rectangle scaled by 1.5.
        let size = inner_size_within(rect(0, 0, 1944, 1259), rect(8, 31, 8, 8), 1.0, 1.5);
        assert_eq!(size, PhysicalSize::new(1920, 1200));
    }

    #[test]
    fn a_title_bar_inside_the_client_area_adds_no_caption() {
        // The application draws its title bar in the client area: the frame has no caption.
        let size = inner_size_within(rect(0, 0, 1944, 1212), rect(8, 0, 8, 8), 1.0, 1.5);
        assert_eq!(size, PhysicalSize::new(1920, 1200));
        let back = inner_size_within(rect(0, 0, 1296, 808), rect(12, 0, 12, 12), 1.5, 1.0);
        assert_eq!(back, PhysicalSize::new(1280, 800));
    }

    #[test]
    fn a_frame_wider_than_the_window_leaves_no_inner_size() {
        let size = inner_size_within(rect(0, 0, 10, 10), rect(8, 31, 8, 8), 1.0, 2.0);
        assert_eq!(size, PhysicalSize::new(0, 0));
    }

    #[test]
    fn an_unchanged_size_keeps_the_rectangle() {
        let suggested = rect(1979, 40, 3923, 1252);
        let size = PhysicalSize::new(1920, 1200);
        assert_eq!(sides(resized(suggested, size, size)), sides(suggested));
    }

    #[test]
    fn a_changed_size_keeps_the_top_left_corner() {
        let suggested = rect(1979, 40, 3923, 1252);
        let changed =
            resized(suggested, PhysicalSize::new(1920, 1200), PhysicalSize::new(1600, 1300));
        assert_eq!(sides(changed), (1979, 40, 3603, 1352));
    }

    #[test]
    fn a_moved_rectangle_keeps_its_size() {
        assert_eq!(sides(moved_to(rect(10, 20, 110, 70), -1920, 0)), (-1920, 0, -1820, 50));
    }
}
