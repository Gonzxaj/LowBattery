//! What the OS exposes, written to the log so a user can send it in when a
//! peripheral is missing. No network, no API: the log file is the channel.

use crate::monitor::DeviceState;
use crate::providers::claimed;
#[cfg(any(windows, target_os = "linux"))]
use crate::providers::VENDORS;
#[cfg(windows)]
use crate::usb::usb_key;
use crate::usb::usb_keys;
use crate::{Device, DeviceKind};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

thread_local! {
    /// Per-poll candidate memo. `Monitor::poll` bumps the HID epoch once per cycle
    /// (`hid::native::refresh`), so `candidates()` builds
    /// once per poll instead of once per caller. Standalone callers that
    /// never refresh just keep epoch 0 and memoize forever — same staleness
    /// the HID snapshot itself already has off the monitor thread.
    static MEMO: RefCell<PollMemo> = RefCell::new(PollMemo::default());
}

#[derive(Default)]
struct PollMemo {
    epoch: Option<u64>,
    candidates: Option<Rc<Vec<Candidate>>>,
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
            m.candidates = None;
        }
        f(&mut m)
    })
}

/// Full snapshot of vendor HID interfaces and the OS battery nodes
/// (Bluetooth devnodes on Windows, power_supply on Linux).
pub fn diagnostics() -> Value {
    #[cfg(any(windows, target_os = "linux"))]
    {
        let hid: Vec<Value> = crate::hid::native::enumerate()
            .iter()
            .filter(|d| {
                use crate::providers::keyboards::{USAGE, USAGE_PAGE};
                VENDORS.contains(&d.vendor_id()) || (d.usage_page(), d.usage()) == (USAGE_PAGE, USAGE)
            })
            .map(|d| {
                json!({
                    "vid": format!("{:04x}", d.vendor_id()), "pid": format!("{:04x}", d.product_id()),
                    "usage_page": format!("{:04x}", d.usage_page()), "usage": format!("{:04x}", d.usage()),
                    "interface": d.interface_number(), "product": d.product_string(),
                })
            })
            .collect();
        #[cfg(windows)]
        return json!({ "hid": hid, "bluetooth": crate::providers::bluetooth::diagnostics() });
        #[cfg(target_os = "linux")]
        return json!({ "hid": hid, "power_supply": crate::providers::power_supply::diagnostics() });
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    json!({ "hid": [], "bluetooth": [] })
}

/// Logs, once per run, every keyboard / mouse / gamepad / headset-like HID
/// device that no provider turned into a card, with what's needed to add it.
#[derive(Default)]
pub struct UnsupportedReporter {
    reported: HashSet<String>,
}

impl UnsupportedReporter {
    pub fn check(&mut self, shown: &[DeviceState]) {
        // Generic cards carry no battery protocol either: keep reporting them.
        let handled: HashSet<String> =
            shown.iter().filter(|s| s.device.provider != GENERIC).flat_map(|s| usb_keys(&s.device.locator)).collect();
        for c in candidates().iter() {
            if !handled.contains(&c.key) && !has_protocol(c) && self.reported.insert(c.key.clone()) {
                log::info!(
                    "UNSUPPORTED peripheral {} \"{}\" by \"{}\" collections [{}] - detected but no battery protocol for it yet. \
                     If it is wireless and should show up, send this log file to add support.",
                    c.key,
                    c.product,
                    c.manufacturer,
                    c.cols.join(", ")
                );
            }
        }
    }
}

/// Provider name of the "connected, no battery info" cards.
pub const GENERIC: &str = "generic";

/// Wireless-looking peripherals no provider claimed. They get a card that only
/// says they're connected: cheap 2.4G receivers (YICHIP and the like) expose
/// no battery at all, but the user still sees the device is there.
pub fn generic_devices(shown: &[Device]) -> Vec<Device> {
    let handled: HashSet<String> = shown.iter().flat_map(|d| usb_keys(&d.locator)).collect();
    candidates()
        .iter()
        .filter(|c| !handled.contains(&c.key) && !has_protocol(c) && looks_wireless(&c.product))
        .map(|c| Device {
            id: format!("{GENERIC}:{}", c.key),
            kind: generic_kind(&c.product, &c.cols),
            name: c.product.clone(),
            vendor: c.manufacturer.clone(),
            model: None,
            provider: GENERIC,
            locator: c.key.clone(),
        })
        .collect()
}

/// A device some provider speaks to, only silent right now (asleep, out of
/// range): it must not turn into a "no battery info" card.
fn has_protocol(c: &Candidate) -> bool {
    let parsed = c
        .key
        .strip_prefix("vid_")
        .and_then(|ids| ids.split_once("&pid_"))
        .and_then(|(v, p)| Some((u16::from_str_radix(v, 16).ok()?, u16::from_str_radix(p, 16).ok()?)));
    let Some((vid, pid)) = parsed else { return false };
    claimed(vid, pid) || c.cols.iter().any(|col| col.ends_with("ff1c/0092") || col.ends_with("ffff/0002"))
}

/// shortcut: judged by the product string; wired gear named like this would show too.
pub fn looks_wireless(product: &str) -> bool {
    let p = product.to_lowercase();
    ["2.4g", "wireless", "receiver", "dongle", "nano"].iter().any(|w| p.contains(w))
}

/// Name first; else the collections. Receivers often add a keyboard
/// interface for macro keys, so a mouse collection wins.
pub fn generic_kind(product: &str, cols: &[String]) -> DeviceKind {
    let has = |u: &str| cols.iter().any(|c| c.ends_with(u));
    match crate::guess_kind(product) {
        DeviceKind::Other if has("0001/0002") => DeviceKind::Mouse,
        DeviceKind::Other if has("0001/0006") => DeviceKind::Keyboard,
        DeviceKind::Other if has("0001/0004") || has("0001/0005") => DeviceKind::Controller,
        k => k,
    }
}

/// A peripheral-looking HID device, one per USB id.
pub struct Candidate {
    pub key: String,
    pub product: String,
    pub manufacturer: String,
    /// "if<interface>:<page>/<usage>" per collection.
    pub cols: Vec<String>,
}

/// Peripheral candidates for this poll, shared between `generic_devices`
/// and `UnsupportedReporter::check` (both run once per `Monitor::poll`).
fn candidates() -> Rc<Vec<Candidate>> {
    with_memo(|m| {
        if let Some(c) = &m.candidates {
            return c.clone();
        }
        let c = Rc::new(candidates_fresh());
        m.candidates = Some(c.clone());
        c
    })
}

#[cfg(any(windows, target_os = "linux"))]
fn candidates_fresh() -> Vec<Candidate> {
    use std::collections::BTreeMap;
    let mut by_key: BTreeMap<String, Candidate> = BTreeMap::new();
    for d in crate::hid::native::enumerate().iter() {
        #[cfg(windows)]
        let Some(key) = usb_key(&d.path().to_string_lossy()) else { continue };
        // hidraw paths carry no ids; hidapi reads them from sysfs.
        #[cfg(target_os = "linux")]
        let key = format!("vid_{:04x}&pid_{:04x}", d.vendor_id(), d.product_id());
        let entry = by_key.entry(key.clone()).or_insert_with(|| Candidate {
            key,
            product: d.product_string().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("?").to_string(),
            manufacturer: d.manufacturer_string().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("?").to_string(),
            cols: Vec::new(),
        });
        entry.cols.push(format!("if{}:{:04x}/{:04x}", d.interface_number(), d.usage_page(), d.usage()));
    }
    by_key.into_values().filter(|c| c.cols.iter().any(|col| PERIPHERAL.iter().any(|p| col.ends_with(p)))).collect()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn candidates_fresh() -> Vec<Candidate> {
    Vec::new()
}

/// Generic Desktop mouse / joystick / gamepad / keyboard, Consumer Control (headsets).
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
const PERIPHERAL: [&str; 5] = ["0001/0002", "0001/0004", "0001/0005", "0001/0006", "000c/0001"];

#[cfg(test)]
mod tests {
    #[test]
    fn generic_receivers() {
        use crate::DeviceKind;
        // The YICHIP 3151:3020 mouse receiver seen on a real machine.
        let cols: Vec<String> = ["if1:0001/0002", "if1:0001/0001", "if1:000c/0001", "if1:ff00/000e", "if0:0001/0006"].map(String::from).into();
        assert!(super::looks_wireless("2.4G Receiver"));
        assert!(!super::looks_wireless("SYNA32D8:00 06CB:CEE7"));
        assert_eq!(super::generic_kind("2.4G Receiver", &cols), DeviceKind::Mouse);
        assert_eq!(super::generic_kind("Wireless Keyboard", &cols), DeviceKind::Keyboard);
        assert_eq!(super::generic_kind("USB Receiver", &cols[4..]), DeviceKind::Keyboard);
        let c = |key: &str, col: &str| super::Candidate { key: key.into(), product: "2.4G Receiver".into(), manufacturer: "?".into(), cols: vec![col.into()] };
        assert!(!super::has_protocol(&c("vid_3151&pid_3020", "if1:ff00/000e")));
        assert!(super::has_protocol(&c("vid_320f&pid_5088", "if1:ff1c/0092"))); // silent FF1C keyboard
        assert!(super::has_protocol(&c("vid_046d&pid_c54d", "if2:0001/0002"))); // Logitech
    }
}
