use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static LAST_NOTIFY_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn should_fire(min_gap_ms: u64) -> bool {
    let now = now_ms();
    let last = LAST_NOTIFY_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < min_gap_ms {
        return false;
    }
    LAST_NOTIFY_MS.store(now, Ordering::Relaxed);
    true
}

#[cfg(windows)]
pub fn error_notify(hwnd: isize, title: &str, msg: &str) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC};
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_TIP, NIIF_ERROR, NIM_ADD, NIM_DELETE,
        NIM_MODIFY, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, LoadIconW, IDI_ERROR};

    if !should_fire(2500) {
        return;
    }

    fn copy_wide(dst: &mut [u16], src: &str) {
        let mut i = 0usize;
        for c in src.encode_utf16() {
            if i + 1 >= dst.len() {
                break;
            }
            dst[i] = c;
            i += 1;
        }
        dst[i] = 0;
    }

    let mut msg_short: String = msg.chars().take(180).collect();
    if msg_short.is_empty() {
        msg_short = "Request failed".to_string();
    }

    let hwnd_fg = unsafe { GetForegroundWindow() };
    let _ = hwnd_fg;

    unsafe {
        // Windows critical-stop chime, async so the UI thread never blocks.
        let alias: Vec<u16> = "SystemHand\0".encode_utf16().collect();
        PlaySoundW(alias.as_ptr(), std::ptr::null_mut(), SND_ALIAS | SND_ASYNC);

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd as HWND;
        nid.uID = 0x4152;
        nid.uFlags = NIF_INFO | NIF_ICON | NIF_TIP;
        nid.hIcon = LoadIconW(std::ptr::null_mut(), IDI_ERROR);
        copy_wide(&mut nid.szTip, "API Roller");
        copy_wide(&mut nid.szInfoTitle, title);
        copy_wide(&mut nid.szInfo, &msg_short);
        nid.dwInfoFlags = NIIF_ERROR;

        if Shell_NotifyIconW(NIM_MODIFY, &nid) == 0 {
            Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }

    // Remove the temporary notification icon shortly after showing the toast.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(12));
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd as HWND;
            nid.uID = 0x4152;
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    });
}

#[cfg(not(windows))]
pub fn error_notify(_hwnd: isize, _title: &str, _msg: &str) {}
