//! What the menu does on the desktop: open the page in the user's browser,
//! open a file or a folder, and put the token on the clipboard. All are plain
//! system calls from this process — no command is started, so no window
//! can appear (BT-005 NFR-1).

/// The page's address, token included, as the browser is given it.
pub fn page_url(address: &str, token: &str) -> String {
    let query: String = form_urlencoded::Serializer::new(String::new()).append_pair("token", token).finish();
    format!("http://{address}/?{query}")
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Open `url` with the program the user has chosen for it.
#[cfg(windows)]
pub fn open(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    // SAFETY: terminated strings that outlive the call.
    let result = unsafe {
        ShellExecuteW(std::ptr::null_mut(), wide("open").as_ptr(), wide(url).as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL)
    };
    // "Greater than 32" is this function's way of saying it worked.
    if result as usize > 32 {
        Ok(())
    } else {
        Err(format!("the browser could not be opened (code {})", result as usize))
    }
}

/// Open a file with the program the user has for its kind, or a folder in
/// the file manager. `path` is one the product made; one that is not
/// there is an error, and nothing is opened.
pub fn open_path(path: &std::path::Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("{} is not there", path.display()));
    }
    // DEBUG BUILDS ONLY (`BT_DEBUG_TRAY_OPENED=<file>`): the path is added
    // there, as a line, and nothing is opened: no window comes up where
    // tests run.
    if let Some(file) = std::env::var_os("BT_DEBUG_TRAY_OPENED").filter(|_| cfg!(debug_assertions)) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(file).map_err(|e| e.to_string())?;
        return file.write_all(format!("{}\n", path.display()).as_bytes()).map_err(|e| e.to_string());
    }
    show_path(path)
}

#[cfg(windows)]
fn show_path(path: &std::path::Path) -> Result<(), String> {
    open(&path.to_string_lossy()).map_err(|_| format!("{} could not be opened", path.display()))
}

#[cfg(target_os = "macos")]
fn show_path(path: &std::path::Path) -> Result<(), String> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSString, NSURL};
    objc2::rc::autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        if NSWorkspace::sharedWorkspace().openURL(&url) {
            Ok(())
        } else {
            Err(format!("{} could not be opened", path.display()))
        }
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
fn show_path(_path: &std::path::Path) -> Result<(), String> {
    Err("opening a file from the tray is not implemented on this system yet".to_string())
}

/// Replace the clipboard's content with `text`.
#[cfg(windows)]
pub fn copy(text: &str) -> Result<(), String> {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    const CF_UNICODETEXT: u32 = 13;

    let data = wide(text);
    let last = || std::io::Error::last_os_error();
    // Another program may hold the clipboard for a moment.
    let mut opened = false;
    for _ in 0..20 {
        // SAFETY: no window owns the clipboard for this call.
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    if !opened {
        return Err(format!("the clipboard is in use: {}", last()));
    }
    // SAFETY: the clipboard is open and is closed on every path; the
    // memory is `data`'s size, is written only while locked, and belongs
    // to the system once SetClipboardData has taken it.
    let result = unsafe {
        let result = (|| {
            if EmptyClipboard() == 0 {
                return Err(format!("the clipboard could not be emptied: {}", last()));
            }
            let bytes = data.len() * 2;
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if memory.is_null() {
                return Err(format!("no memory for the clipboard: {}", last()));
            }
            let target = GlobalLock(memory);
            if target.is_null() {
                GlobalFree(memory);
                return Err(format!("no memory for the clipboard: {}", last()));
            }
            std::ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), target.cast::<u8>(), bytes);
            GlobalUnlock(memory);
            if SetClipboardData(CF_UNICODETEXT, memory).is_null() {
                let why = last();
                GlobalFree(memory);
                return Err(format!("the clipboard did not take the text: {why}"));
            }
            Ok(())
        })();
        CloseClipboard();
        result
    };
    result
}

/// Open `url` with the program the user has chosen for it (the
/// workspace does that; no `open` command is started).
#[cfg(target_os = "macos")]
pub fn open(url: &str) -> Result<(), String> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSString, NSURL};
    objc2::rc::autoreleasepool(|_| {
        let url = NSURL::URLWithString(&NSString::from_str(url)).ok_or("the page's address is not one the system can open")?;
        if NSWorkspace::sharedWorkspace().openURL(&url) {
            Ok(())
        } else {
            Err("the browser could not be opened".to_string())
        }
    })
}

/// Replace the clipboard's content with `text` (the general pasteboard).
#[cfg(target_os = "macos")]
pub fn copy(text: &str) -> Result<(), String> {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    use objc2_foundation::NSString;
    objc2::rc::autoreleasepool(|_| {
        let pasteboard = NSPasteboard::generalPasteboard();
        pasteboard.clearContents();
        // SAFETY: the type's name is a constant of the system's.
        if pasteboard.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString }) {
            Ok(())
        } else {
            Err("the clipboard did not take the text".to_string())
        }
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn open(_url: &str) -> Result<(), String> {
    Err("opening the browser from the tray is not implemented on this system yet".to_string())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn copy(_text: &str) -> Result<(), String> {
    Err("the clipboard is not implemented on this system yet".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_url_carries_the_token_encoded() {
        assert_eq!(page_url("127.0.0.1:17337", "abc123"), "http://127.0.0.1:17337/?token=abc123");
        assert_eq!(page_url("[::1]:8080", "a b&c=d"), "http://[::1]:8080/?token=a+b%26c%3Dd");
    }
}
