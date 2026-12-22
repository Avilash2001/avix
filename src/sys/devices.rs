//! Wireless input hardware, for the health check: 2.4 GHz USB receivers (keyboard, mouse, headset
//! dongles) and whether Bluetooth is present. Read from Windows' device list; nothing is changed.

use super::from_wide;
use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW,
    SetupDiGetDevicePropertyW, SetupDiGetDeviceRegistryPropertyW, DIGCF_ALLCLASSES, DIGCF_PRESENT, GUID_DEVCLASS_KEYBOARD,
    GUID_DEVCLASS_MOUSE, HDEVINFO, SPDRP_CLASS, SP_DEVINFO_DATA,
};
use windows_sys::Win32::Devices::Properties::DEVPKEY_Device_BusReportedDeviceDesc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receiver {
    /// What the device calls itself, with the maker's name when known ("Logitech USB Receiver").
    pub name: String,
    pub keyboard: bool,
    pub mouse: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Wireless {
    pub receivers: Vec<Receiver>,
    pub bluetooth: bool,
}

/// "USB\VID_046D&PID_C534&MI_00\7&2a..." -> "VID_046D&PID_C534"
pub fn vid_pid(instance_id: &str) -> Option<String> {
    let u = instance_id.to_uppercase();
    let i = u.find("VID_")?;
    let rest = &u[i..];
    let j = rest.find("&PID_")?;
    let end = j + 5 + rest[j + 5..].chars().take_while(|c| c.is_ascii_hexdigit()).count();
    (end > j + 5).then(|| rest[..end].to_string())
}

fn maker(vid_pid: &str) -> Option<&'static str> {
    Some(match vid_pid.get(4..8)? {
        "046D" => "Logitech",
        "1532" => "Razer",
        "1B1C" => "Corsair",
        "1038" => "SteelSeries",
        "0951" | "03F0" => "HyperX",
        "054C" => "Sony",
        "045E" => "Microsoft",
        "3434" => "Keychron",
        "31E3" => "Wooting",
        "258A" | "320F" => "Glorious",
        "0B05" => "ASUS",
        "1EA7" | "2EA8" => "Rapoo",
        "04D9" | "25A7" => "Redragon / generic",
        _ => return None,
    })
}

/// Does a USB device's own description sound like a 2.4 GHz receiver?
pub fn is_receiver_name(desc: &str) -> bool {
    let d = desc.to_lowercase();
    let hit = ["receiver", "wireless", "2.4g", "2.4 g", "dongle", "lightspeed", "unifying", "hyperspeed", "slipstream", "quantum 2.0"]
        .iter()
        .any(|k| d.contains(k));
    let other = ["bluetooth", "wi-fi", "wifi", "wlan", "802.11", "lan ", "network", "camera", "display", "charger", "controller hub"]
        .iter()
        .any(|k| d.contains(k));
    hit && !other
}

unsafe fn each_device(class: *const GUID, enumerator: Option<&str>, mut f: impl FnMut(HDEVINFO, &SP_DEVINFO_DATA, String)) {
    let e = enumerator.map(super::wide);
    let flags = if class.is_null() { DIGCF_PRESENT | DIGCF_ALLCLASSES } else { DIGCF_PRESENT };
    let set = SetupDiGetClassDevsW(class, e.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()), std::ptr::null_mut(), flags);
    if set as isize == -1 || set as isize == 0 {
        return;
    }
    let mut i = 0;
    loop {
        let mut d: SP_DEVINFO_DATA = std::mem::zeroed();
        d.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        if SetupDiEnumDeviceInfo(set, i, &mut d) == 0 {
            break;
        }
        i += 1;
        let mut id = [0u16; 400];
        if SetupDiGetDeviceInstanceIdW(set, &d, id.as_mut_ptr(), id.len() as u32, std::ptr::null_mut()) != 0 {
            f(set, &d, from_wide(&id));
        }
    }
    SetupDiDestroyDeviceInfoList(set);
}

unsafe fn bus_description(set: HDEVINFO, d: &SP_DEVINFO_DATA) -> String {
    let mut buf = [0u16; 256];
    let mut kind = 0u32;
    let ok = SetupDiGetDevicePropertyW(
        set,
        d,
        &DEVPKEY_Device_BusReportedDeviceDesc,
        &mut kind,
        buf.as_mut_ptr() as *mut u8,
        (buf.len() * 2) as u32,
        std::ptr::null_mut(),
        0,
    );
    if ok == 0 {
        String::new()
    } else {
        from_wide(&buf).trim().to_string()
    }
}

unsafe fn class_name(set: HDEVINFO, d: &SP_DEVINFO_DATA) -> String {
    let mut buf = [0u16; 128];
    let ok = SetupDiGetDeviceRegistryPropertyW(set, d, SPDRP_CLASS, std::ptr::null_mut(), buf.as_mut_ptr() as *mut u8, (buf.len() * 2) as u32, std::ptr::null_mut());
    if ok == 0 {
        String::new()
    } else {
        from_wide(&buf)
    }
}

pub fn wireless() -> Wireless {
    let mut out = Wireless::default();
    // (VID&PID, description) of every USB device, and the VID&PIDs that are network / Bluetooth chips
    let mut usb: Vec<(String, String)> = Vec::new();
    let mut not_receivers: Vec<String> = Vec::new();
    let (mut keyboards, mut mice): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    unsafe {
        each_device(std::ptr::null(), Some("USB"), |set, d, id| {
            let Some(vp) = vid_pid(&id) else { return };
            let class = class_name(set, d).to_lowercase();
            if class == "bluetooth" || class == "net" {
                out.bluetooth |= class == "bluetooth";
                not_receivers.push(vp);
                return;
            }
            // interface nodes of a composite device repeat the parent's description
            if !id.to_uppercase().contains("&MI_") {
                usb.push((vp, bus_description(set, d)));
            }
        });
        each_device(&GUID_DEVCLASS_KEYBOARD, None, |_, _, id| keyboards.extend(vid_pid(&id)));
        each_device(&GUID_DEVCLASS_MOUSE, None, |_, _, id| mice.extend(vid_pid(&id)));
        if !out.bluetooth {
            each_device(std::ptr::null(), Some("BTH"), |_, _, _| out.bluetooth = true);
        }
    }
    for (vp, desc) in usb {
        if not_receivers.contains(&vp) || !is_receiver_name(&desc) {
            continue;
        }
        let name = match maker(&vp) {
            Some(m) if !desc.to_lowercase().contains(&m.to_lowercase()) => format!("{m} {desc}"),
            _ => desc,
        };
        out.receivers.push(Receiver { name, keyboard: keyboards.contains(&vp), mouse: mice.contains(&vp) });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(vid_pid(r"USB\VID_046D&PID_C534&MI_00\7&2a1b&0&0000").as_deref(), Some("VID_046D&PID_C534"));
        assert_eq!(vid_pid(r"HID\vid_3151&pid_3020&mi_01&col01\8&1").as_deref(), Some("VID_3151&PID_3020"));
        assert_eq!(vid_pid(r"USB\ROOT_HUB30\4&1"), None);
        assert_eq!(maker("VID_046D&PID_C534"), Some("Logitech"));
    }

    #[test]
    fn receiver_names() {
        for n in ["USB Receiver", "Wireless Device", "2.4G Wireless Mouse", "G502 LIGHTSPEED", "Wireless Headset", "Wireless Dongle"] {
            assert!(is_receiver_name(n), "{n}");
        }
        for n in ["USB Gaming Keyboard", "USB2.0 Hub", "Bluetooth Wireless Adapter", "802.11ac Wireless LAN Card", "USB 2.0 Camera", "MYSTIC LIGHT", ""] {
            assert!(!is_receiver_name(n), "{n}");
        }
    }

    #[test]
    fn listing_devices_does_not_fail() {
        let w = wireless();
        assert!(w.receivers.iter().all(|r| !r.name.is_empty()));
    }
}
