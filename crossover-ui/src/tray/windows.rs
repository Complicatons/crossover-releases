use tray_icon::TrayIcon;
use windows_sys::Win32::UI::Shell::{
    NIF_GUID, NIF_INFO, NIIF_NOSOUND, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::core::GUID;

pub fn show_hidden_notice(tray: &TrayIcon, guid: u128) {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: tray.window_handle(),
        uFlags: NIF_INFO | NIF_GUID,
        dwInfoFlags: NIIF_NOSOUND,
        guidItem: GUID::from_u128(guid),
        ..Default::default()
    };
    for (slot, unit) in data.szInfoTitle.iter_mut().zip("Crossover".encode_utf16()) {
        *slot = unit;
    }
    for (slot, unit) in data.szInfo.iter_mut().zip("Still open here".encode_utf16()) {
        *slot = unit;
    }
    // SAFETY: the live tray owns this HWND. The shell copies the data
    // synchronously and controls when the notification dismisses.
    if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } == 0 {
        log::debug!("could not display the Crossover tray notice");
    }
}
