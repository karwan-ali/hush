//! Small Win32 helpers shared by the UI modules.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND,
    MB_YESNO, SW_SHOWNORMAL,
};

use crate::config::APP_TITLE;

/// A NUL-terminated UTF-16 copy of `s`.
pub fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub fn wide_path(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// Copy `s` into a fixed-size UTF-16 field, truncating and terminating it.
pub fn copy_to_field(field: &mut [u16], s: &str) {
    let mut n = 0;
    for unit in s.encode_utf16() {
        if n + 1 >= field.len() {
            break;
        }
        field[n] = unit;
        n += 1;
    }
    field[n] = 0;
}

/// Read a NUL-terminated UTF-16 string.
///
/// # Safety
/// `p` must point at a valid NUL-terminated UTF-16 string.
pub unsafe fn from_wide_ptr(p: *const u16) -> String {
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

pub fn message(owner: HWND, text: &str, kind: MessageKind) {
    let flags = match kind {
        MessageKind::Info => MB_ICONINFORMATION,
        MessageKind::Warning => MB_ICONWARNING,
    };
    let (t, c) = (wide(text), wide(APP_TITLE));
    unsafe { MessageBoxW(owner, t.as_ptr(), c.as_ptr(), MB_OK | flags | MB_SETFOREGROUND) };
}

pub fn confirm(owner: HWND, text: &str) -> bool {
    let (t, c) = (wide(text), wide(APP_TITLE));
    unsafe { MessageBoxW(owner, t.as_ptr(), c.as_ptr(), MB_YESNO | MB_ICONQUESTION) == IDYES }
}

#[derive(Clone, Copy)]
pub enum MessageKind {
    Info,
    Warning,
}

/// Open a URL or folder with whatever the shell associates with it.
pub fn shell_open(target: &str) -> bool {
    let (verb, file) = (wide("open"), wide(target));
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    result as isize > 32
}

/// Put text on the clipboard.
pub fn copy_to_clipboard(owner: HWND, text: &str) -> bool {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    const CF_UNICODETEXT: u32 = 13;
    let data = wide(&crlf(text));
    unsafe {
        if OpenClipboard(owner) == 0 {
            return false;
        }
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2);
        let mut ok = false;
        if !mem.is_null() {
            let p = GlobalLock(mem) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
                GlobalUnlock(mem);
                ok = !SetClipboardData(CF_UNICODETEXT, mem as _).is_null();
            }
            if !ok {
                GlobalFree(mem);
            }
        }
        CloseClipboard();
        ok
    }
}

/// Windows line endings, which edit controls and Notepad want.
pub fn crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// Ask where to save a file. `filters` are (description, pattern) pairs.
pub fn save_dialog(owner: HWND, default_name: &str, filters: &[(&str, &str)], extension: &str) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut filter: Vec<u16> = Vec::new();
    for (desc, pattern) in filters {
        filter.extend(OsStr::new(desc).encode_wide());
        filter.push(0);
        filter.extend(OsStr::new(pattern).encode_wide());
        filter.push(0);
    }
    filter.push(0);
    let mut file = [0u16; 1024];
    let clean: String = default_name.chars().map(|c| if "\\/:*?\"<>|".contains(c) { '_' } else { c }).collect();
    copy_to_field(&mut file, &clean);
    let ext = wide(extension);
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = file.as_mut_ptr();
    ofn.nMaxFile = file.len() as u32;
    ofn.lpstrDefExt = ext.as_ptr();
    ofn.Flags = OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    if unsafe { GetSaveFileNameW(&mut ofn) } == 0 {
        return None;
    }
    Some(std::path::PathBuf::from(unsafe { from_wide_ptr(file.as_ptr()) }))
}

/// Ask for a folder.
pub fn folder_dialog(owner: HWND, title: &str) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW,
    };
    let title = wide(title);
    let mut info: BROWSEINFOW = unsafe { std::mem::zeroed() };
    info.hwndOwner = owner;
    info.lpszTitle = title.as_ptr();
    info.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;
    unsafe {
        let pidl = SHBrowseForFolderW(&info);
        if pidl.is_null() {
            return None;
        }
        let mut path = [0u16; 1024];
        let ok = SHGetPathFromIDListW(pidl, path.as_mut_ptr()) != 0;
        CoTaskMemFree(pidl as *const _);
        ok.then(|| std::path::PathBuf::from(from_wide_ptr(path.as_ptr())))
    }
}

/// Open Explorer with `path` selected.
pub fn show_in_folder(path: &Path) -> bool {
    let (verb, exe) = (wide("open"), wide("explorer.exe"));
    let args = wide(&format!("/select,\"{}\"", path.display()));
    let result = unsafe {
        ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), exe.as_ptr(), args.as_ptr(), std::ptr::null(), SW_SHOWNORMAL)
    };
    result as isize > 32
}

/// The user's Documents folder, following a OneDrive redirection.
pub fn documents_dir() -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Documents, SHGetKnownFolderPath};
    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_Documents, 0, std::ptr::null_mut(), &mut raw) };
    let folder = (hr >= 0 && !raw.is_null()).then(|| unsafe { from_wide_ptr(raw) });
    unsafe { CoTaskMemFree(raw as *const _) };
    folder.map(std::path::PathBuf::from)
}
