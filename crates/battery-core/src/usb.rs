//! USB identity extracted from device locators.

use std::cell::RefCell;
use std::collections::HashMap;

thread_local! {
    static MEMO: RefCell<PollMemo> = RefCell::new(PollMemo::default());
}

#[derive(Default)]
struct PollMemo {
    epoch: Option<u64>,
    keys: HashMap<String, Vec<String>>,
}

#[cfg(any(windows, target_os = "linux"))]
fn poll_epoch() -> u64 {
    crate::hid::native::epoch()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn poll_epoch() -> u64 {
    0
}

/// Runs `f` against the per-epoch memo, resetting it when the HID snapshot
/// was rebuilt. `f` gets `&mut PollMemo` and must return the memoized value.
fn with_memo<T>(f: impl FnOnce(&mut PollMemo) -> T) -> T {
    let epoch = poll_epoch();
    MEMO.with(|cell| {
        let mut m = cell.borrow_mut();
        if m.epoch != Some(epoch) {
            m.epoch = Some(epoch);
            m.keys.clear();
        }
        f(&mut m)
    })
}

/// USB `vid_xxxx&pid_xxxx` key of a Windows HID path, lower-case.
pub fn usb_key(path: &str) -> Option<String> {
    let p = path.to_ascii_lowercase();
    let i = p.find("vid_")?;
    let key = p.get(i..i + 17)?; // "vid_046d&pid_c54d"
    (key.as_bytes()[8] == b'&' && key[9..].starts_with("pid_")).then(|| key.to_string())
}

/// Every USB key in a locator. Windows HID paths carry `vid_xxxx&pid_xxxx`;
/// Linux sysfs paths name each HID node `BBBB:VVVV:PPPP.NNNN` (a receiver
/// and its paired device both appear), and `/dev/hidrawN` resolves to one.
pub fn usb_keys(locator: &str) -> Vec<String> {
    with_memo(|m| {
        if let Some(k) = m.keys.get(locator) {
            return k.clone();
        }
        let v = usb_keys_fresh(locator);
        m.keys.insert(locator.to_string(), v.clone());
        v
    })
}

fn usb_keys_fresh(locator: &str) -> Vec<String> {
    let mut out = Vec::new();
    for field in locator.split('\t') {
        out.extend(usb_key(field));
        let sys = field
            .strip_prefix("/dev/")
            .and_then(|n| std::fs::canonicalize(format!("/sys/class/hidraw/{n}")).ok());
        let path = sys.map_or_else(|| field.to_string(), |p| p.to_string_lossy().into_owned());
        for seg in path.split('/') {
            let b = seg.as_bytes();
            if b.len() == 19 && b[4] == b':' && b[9] == b':' && b[14] == b'.' && seg.is_ascii() {
                out.push(format!(
                    "vid_{}&pid_{}",
                    seg[5..9].to_ascii_lowercase(),
                    seg[10..14].to_ascii_lowercase()
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn usb_key_from_windows_paths() {
        let p = r"\\?\HID#VID_046D&PID_C54D&MI_02&Col02#8&2b2&0&0001#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(super::usb_key(p).as_deref(), Some("vid_046d&pid_c54d"));
        assert_eq!(
            super::usb_key("{f7a14153-b985-5303-bf2a-9b2455087e18}"),
            None
        );
        assert_eq!(super::usb_key("vid_12"), None);
    }

    #[test]
    fn usb_keys_from_sysfs_paths() {
        let p = "/sys/devices/pci0000:00/0000:00:14.0/usb1/1-2/1-2:1.2/0003:046D:C54D.0003/0003:046D:4082.0007/power_supply/hidpp_battery_0";
        assert_eq!(
            super::usb_keys(p),
            ["vid_046d&pid_c54d", "vid_046d&pid_4082"]
        );
        assert_eq!(
            super::usb_keys("1838\t/dev/hidraw-missing"),
            Vec::<String>::new()
        );
    }
}
