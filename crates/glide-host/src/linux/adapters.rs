//! The network adapters a Mac can wake this computer through (Wake on LAN):
//! physical wired and Wi-Fi adapters from /sys/class/net, with their IPv4
//! address and whether the kernel lets them wake the computer.

use glide_core::WakeAdapter;
use std::collections::HashMap;
use std::path::Path;

pub fn list() -> Vec<WakeAdapter> {
    let v4 = ipv4_addresses();
    let Ok(dir) = std::fs::read_dir("/sys/class/net") else { return Vec::new() };
    let mut out = Vec::new();
    let mut names: Vec<String> = dir.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    for name in names {
        let base = Path::new("/sys/class/net").join(&name);
        // Physical adapters have a device; bridges, tunnels and lo don't.
        if !base.join("device").exists() {
            continue;
        }
        let read = |f: &str| std::fs::read_to_string(base.join(f)).map(|s| s.trim().to_string()).unwrap_or_default();
        // ARPHRD_ETHER: Ethernet and Wi-Fi.
        if read("type") != "1" {
            continue;
        }
        let Some(mac) = parse_mac(&read("address")) else { continue };
        if mac == [0; 6] {
            continue;
        }
        let wired = !base.join("wireless").exists() && !base.join("phy80211").exists();
        let armed = read("device/power/wakeup") == "enabled";
        out.push(WakeAdapter { mac, ipv4: v4.get(&name).copied(), wired, armed });
    }
    out
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<u8> = s.split(':').map(|p| u8::from_str_radix(p, 16)).collect::<Result<_, _>>().ok()?;
    parts.try_into().ok()
}

/// Each adapter's first IPv4 address and prefix length.
fn ipv4_addresses() -> HashMap<String, ([u8; 4], u8)> {
    let mut out = HashMap::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 {
        return out;
    }
    let mut p = ifap;
    while !p.is_null() {
        let ifa = unsafe { &*p };
        p = ifa.ifa_next;
        if ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() || unsafe { (*ifa.ifa_addr).sa_family } as i32 != libc::AF_INET {
            continue;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned();
        let addr = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
        let mask = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
        let ip = addr.sin_addr.s_addr.to_ne_bytes();
        let prefix = u32::from_be(mask.sin_addr.s_addr).count_ones() as u8;
        out.entry(name).or_insert((ip, prefix));
    }
    unsafe { libc::freeifaddrs(ifap) };
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn macs() {
        assert_eq!(super::parse_mac("02:00:5e:00:00:01"), Some([2, 0, 0x5e, 0, 0, 1]));
        assert_eq!(super::parse_mac("02:00"), None);
        // Whatever this machine has, listing never fails.
        let _ = super::list();
    }
}
