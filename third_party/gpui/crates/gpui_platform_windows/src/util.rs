use std::{
    marker::PhantomData,
    sync::atomic::{AtomicBool, Ordering},
};

use gpui_util::ResultExt;
use windows::{
    UI::{
        Color,
        ViewManagement::{UIColorType, UISettings},
    },
    Win32::{
        Foundation::*,
        Graphics::Dwm::*,
        System::{
            Com::{COINIT, CoInitializeEx, CoUninitialize},
            SystemInformation::OSVERSIONINFOW,
        },
        UI::WindowsAndMessaging::*,
    },
    core::BOOL,
};

use gpui::*;

pub(crate) trait HiLoWord {
    fn hiword(&self) -> u16;
    fn loword(&self) -> u16;
    fn signed_hiword(&self) -> i16;
    fn signed_loword(&self) -> i16;
}

impl HiLoWord for WPARAM {
    fn hiword(&self) -> u16 {
        ((self.0 >> 16) & 0xFFFF) as u16
    }

    fn loword(&self) -> u16 {
        (self.0 & 0xFFFF) as u16
    }

    fn signed_hiword(&self) -> i16 {
        ((self.0 >> 16) & 0xFFFF) as i16
    }

    fn signed_loword(&self) -> i16 {
        (self.0 & 0xFFFF) as i16
    }
}

impl HiLoWord for LPARAM {
    fn hiword(&self) -> u16 {
        ((self.0 >> 16) & 0xFFFF) as u16
    }

    fn loword(&self) -> u16 {
        (self.0 & 0xFFFF) as u16
    }

    fn signed_hiword(&self) -> i16 {
        ((self.0 >> 16) & 0xFFFF) as i16
    }

    fn signed_loword(&self) -> i16 {
        (self.0 & 0xFFFF) as i16
    }
}

pub(crate) fn get_window_long(hwnd: HWND, nindex: WINDOW_LONG_PTR_INDEX) -> isize {
    // SAFETY: reading a window value only fails, returning 0, for an invalid window or
    // index; the value is returned as an integer and never dereferenced here.
    #[cfg(target_pointer_width = "64")]
    unsafe {
        GetWindowLongPtrW(hwnd, nindex)
    }
    // SAFETY: as above.
    #[cfg(target_pointer_width = "32")]
    unsafe {
        GetWindowLongW(hwnd, nindex) as isize
    }
}

pub(crate) unsafe fn set_window_long(
    hwnd: HWND,
    nindex: WINDOW_LONG_PTR_INDEX,
    dwnewlong: isize,
) -> isize {
    #[cfg(target_pointer_width = "64")]
    unsafe {
        SetWindowLongPtrW(hwnd, nindex, dwnewlong)
    }
    #[cfg(target_pointer_width = "32")]
    unsafe {
        SetWindowLongW(hwnd, nindex, dwnewlong as i32) as isize
    }
}

pub(crate) fn windows_credentials_target_name(url: &str) -> String {
    format!("zed:url={}", url)
}

pub(crate) fn load_cursor(style: CursorStyle) -> windows::core::Result<HCURSOR> {
    let name = match style {
        CursorStyle::Arrow | CursorStyle::DragCopy | CursorStyle::ContextualMenu => IDC_ARROW,
        CursorStyle::IBeam | CursorStyle::IBeamCursorForVerticalLayout => IDC_IBEAM,
        CursorStyle::Crosshair => IDC_CROSS,
        CursorStyle::PointingHand | CursorStyle::DragLink => IDC_HAND,
        CursorStyle::ResizeLeft
        | CursorStyle::ResizeRight
        | CursorStyle::ResizeLeftRight
        | CursorStyle::ResizeColumn => IDC_SIZEWE,
        CursorStyle::ResizeUp
        | CursorStyle::ResizeDown
        | CursorStyle::ResizeUpDown
        | CursorStyle::ResizeRow => IDC_SIZENS,
        CursorStyle::ResizeUpLeftDownRight => IDC_SIZENWSE,
        CursorStyle::ResizeUpRightDownLeft => IDC_SIZENESW,
        CursorStyle::OperationNotAllowed => IDC_NO,
        // Windows ships no open or closed hand, and falling through to the
        // arrow would leave the places that can be picked up and dragged -
        // the band along a spreadsheet selection, an image being panned -
        // looking like anything else. The four way arrow is what Windows
        // itself shows for "this can be moved".
        CursorStyle::OpenHand | CursorStyle::ClosedHand => IDC_SIZEALL,
    };
    // SAFETY: All names are predefined system cursors. Windows owns the shared handle.
    unsafe { LoadCursorW(None, name) }
}

/// Configures dark mode for the built-in title bar.
pub(crate) fn configure_dwm_dark_mode(
    hwnd: HWND,
    appearance: WindowAppearance,
    windows_build_number: u32,
) {
    apply_dark_mode(windows_build_number, appearance, |attribute, enabled| {
        // SAFETY: DWM reads one BOOL for the duration of the call.
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                attribute,
                (&raw const enabled).cast(),
                std::mem::size_of_val(&enabled) as u32,
            )
            .log_err();
        }
    });
}

/// Windows 10 introduced the dark frame in 1809 and renumbered its attribute in 20H1.
fn apply_dark_mode(
    windows_build_number: u32,
    appearance: WindowAppearance,
    set_attribute: impl FnOnce(DWMWINDOWATTRIBUTE, BOOL),
) {
    let attribute = match windows_build_number {
        18985.. => DWMWA_USE_IMMERSIVE_DARK_MODE,
        // `DWMWA_USE_IMMERSIVE_DARK_MODE_BEFORE_20H1`, which the windows crate doesn't define.
        17763..18985 => DWMWINDOWATTRIBUTE(19),
        _ => return,
    };
    let enabled = match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => true,
        WindowAppearance::Light | WindowAppearance::VibrantLight => false,
    };
    set_attribute(attribute, enabled.into());
}

#[inline]
pub(crate) fn logical_point(x: f32, y: f32, scale_factor: f32) -> Point<Pixels> {
    Point {
        x: px(x / scale_factor),
        y: px(y / scale_factor),
    }
}

/// `GetCursorPos` is denied for as long as the session's desktop is not the
/// one taking input - a locked workstation, a disconnected remote desktop -
/// and every resize, move and activation of a window asks for the cursor, so
/// only the first failure of such a stretch is worth a warning.
static CURSOR_POSITION_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

pub(crate) fn cursor_position() -> Option<POINT> {
    let mut position = POINT::default();
    match unsafe { GetCursorPos(&mut position) } {
        Ok(()) => {
            CURSOR_POSITION_UNAVAILABLE.store(false, Ordering::Relaxed);
            Some(position)
        }
        Err(error) => {
            if CURSOR_POSITION_UNAVAILABLE.swap(true, Ordering::Relaxed) {
                log::debug!("unable to get cursor position: {error}");
            } else {
                log::warn!("unable to get cursor position: {error}");
            }
            None
        }
    }
}

// https://learn.microsoft.com/en-us/windows/apps/desktop/modernize/apply-windows-themes
#[inline]
pub(crate) fn system_appearance() -> Result<WindowAppearance> {
    let ui_settings = UISettings::new()?;
    let foreground_color = ui_settings.GetColorValue(UIColorType::Foreground)?;
    // If the foreground is light, then is_color_light will evaluate to true,
    // meaning Dark mode is enabled.
    if is_color_light(&foreground_color) {
        Ok(WindowAppearance::Dark)
    } else {
        Ok(WindowAppearance::Light)
    }
}

#[inline(always)]
fn is_color_light(color: &Color) -> bool {
    ((5 * color.G as u32) + (2 * color.R as u32) + color.B as u32) > (8 * 128)
}

/// Returns the build number of the running Windows OS, or 0 if it can't be determined.
pub(crate) fn windows_build_number() -> u32 {
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // `RtlGetVersion` is used over `GetVersionEx`, which lies about the version for
    // applications that aren't manifested for it.
    let status = unsafe { windows::Wdk::System::SystemServices::RtlGetVersion(&mut version) };
    if let Err(error) = status.ok() {
        log::error!("Failed to query the Windows version: {error}");
        return 0;
    }
    version.dwBuildNumber
}

/// Initializes COM on the current thread for as long as the guard lives.
pub(crate) struct ComApartment(PhantomData<*const ()>);

impl ComApartment {
    pub(crate) fn new(model: COINIT) -> windows::core::Result<Self> {
        // SAFETY: the matching `CoUninitialize` runs on drop, and the guard is
        // `!Send`, so it runs on the thread that initialized COM.
        unsafe { CoInitializeEx(None, model).ok()? };
        Ok(Self(PhantomData))
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: `new` initialized COM on this thread.
        unsafe { CoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::load_cursor;
    use gpui::CursorStyle;

    /// A style that has no cursor of its own falls through to the plain arrow,
    /// which tells the user nothing: the band along a spreadsheet selection,
    /// which is there to be picked up and dragged, would look like every other
    /// part of the grid.
    #[test]
    fn a_hand_that_grabs_gets_a_cursor_of_its_own() {
        let arrow = load_cursor(CursorStyle::Arrow).expect("the arrow is always loadable");
        let open_hand = load_cursor(CursorStyle::OpenHand).expect("an open hand needs a cursor");
        assert_ne!(
            arrow, open_hand,
            "an open hand must not fall through to the default arrow"
        );
        assert_eq!(
            load_cursor(CursorStyle::ClosedHand).expect("a closed hand needs a cursor"),
            open_hand,
            "holding the thing being dragged shows the same cursor as hovering it"
        );
        assert_ne!(
            load_cursor(CursorStyle::PointingHand).expect("the link hand is always loadable"),
            open_hand,
            "grabbing something is not the same gesture as following a link"
        );
    }
}
