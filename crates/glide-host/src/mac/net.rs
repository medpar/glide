//! The Mac's network adapters, so a viewer can wake it later (Wake on LAN).

use glide_core::WakeAdapter;
use objc2_core_foundation::CFString;
use std::collections::HashMap;
use std::ffi::{CStr, c_void};

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCNetworkInterfaceCopyAll() -> *const c_void;
    fn SCNetworkInterfaceGetBSDName(iface: *const c_void) -> *const CFString;
    fn SCNetworkInterfaceGetInterfaceType(iface: *const c_void) -> *const CFString;
    fn SCNetworkInterfaceGetHardwareAddressString(iface: *const c_void) -> *const CFString;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, i: isize) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

/// Wired and Wi-Fi adapters on a network, and whether "Wake for network
/// access" is on.
pub fn wake_adapters() -> Vec<WakeAdapter> {
    let armed = wake_for_network();
    let v4 = ipv4_by_name();
    interfaces()
        .into_iter()
        .filter_map(|(name, kind, mac)| {
            let wired = kind == "Ethernet";
            if !wired && kind != "IEEE80211" {
                return None;
            }
            // Thunderbolt ports and unplugged adapters have no address; they can't wake it.
            let ipv4 = Some(*v4.get(&name)?);
            Some(WakeAdapter { mac, ipv4, wired, armed })
        })
        .collect()
}

/// (BSD name, SystemConfiguration type, hardware address) of each adapter.
fn interfaces() -> Vec<(String, String, [u8; 6])> {
    let text = |s: *const CFString| (!s.is_null()).then(|| unsafe { &*s }.to_string());
    let mut out = Vec::new();
    // SAFETY: SystemConfiguration returns a CFArray of interfaces we release;
    // the strings belong to the interfaces and are copied before the release.
    unsafe {
        let all = SCNetworkInterfaceCopyAll();
        if all.is_null() {
            return out;
        }
        for i in 0..CFArrayGetCount(all) {
            let iface = CFArrayGetValueAtIndex(all, i);
            let (Some(name), Some(kind), Some(addr)) =
                (text(SCNetworkInterfaceGetBSDName(iface)), text(SCNetworkInterfaceGetInterfaceType(iface)), text(SCNetworkInterfaceGetHardwareAddressString(iface)))
            else {
                continue;
            };
            if let Some(mac) = parse_mac(&addr) {
                out.push((name, kind, mac));
            }
        }
        CFRelease(all);
    }
    out
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let bytes: Vec<u8> = s.split(':').map(|p| u8::from_str_radix(p, 16)).collect::<Result<_, _>>().ok()?;
    bytes.try_into().ok()
}

/// Each adapter's first IPv4 address and prefix length.
fn ipv4_by_name() -> HashMap<String, ([u8; 4], u8)> {
    let mut out = HashMap::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a list we walk and free.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut p = list;
        while let Some(ifa) = p.as_ref() {
            p = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() || (*ifa.ifa_addr).sa_family as i32 != libc::AF_INET {
                continue;
            }
            let addr = (*(ifa.ifa_addr as *const libc::sockaddr_in)).sin_addr.s_addr.to_ne_bytes();
            let mask = u32::from_be((*(ifa.ifa_netmask as *const libc::sockaddr_in)).sin_addr.s_addr);
            let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy().to_string();
            out.entry(name).or_insert((addr, mask.count_ones() as u8));
        }
        libc::freeifaddrs(list);
    }
    out
}

/// "Wake for network access" (pmset's womp) for the current power source.
fn wake_for_network() -> bool {
    let Ok(out) = std::process::Command::new("/usr/bin/pmset").arg("-g").output() else { return false };
    String::from_utf8_lossy(&out.stdout).lines().any(|l| {
        let mut words = l.split_whitespace();
        words.next() == Some("womp") && words.next() == Some("1")
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn hardware_addresses() {
        assert_eq!(super::parse_mac("a4:83:e7:0b:1c:2d"), Some([0xa4, 0x83, 0xe7, 0x0b, 0x1c, 0x2d]));
        assert_eq!(super::parse_mac("a4:83:e7"), None);
        assert_eq!(super::parse_mac("zz:83:e7:0b:1c:2d"), None);
    }
}
