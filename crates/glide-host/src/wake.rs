//! The network adapters a Mac can wake this PC through (Wake on LAN).

use glide_core::WakeAdapter;

/// Physical wired and Wi-Fi adapters, with their IPv4 address and whether
/// Windows lets them wake the PC.
#[cfg(windows)]
pub fn adapters() -> Vec<WakeAdapter> {
    match windows_adapters() {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("wake on LAN: {e:#}");
            Vec::new()
        }
    }
}

/// The Mac and Linux hosts list their own adapters. The synthetic host
/// reports one made-up adapter, so the path can be tested.
#[cfg(not(windows))]
pub fn adapters() -> Vec<WakeAdapter> {
    #[cfg(target_os = "macos")]
    if let Some(v) = crate::mac::wake_adapters() {
        return v;
    }
    #[cfg(target_os = "linux")]
    if let Some(v) = crate::linux::wake_adapters() {
        return v;
    }
    vec![WakeAdapter { mac: [0x02, 0, 0, 0x5e, 0, 0x01], ipv4: Some(([192, 168, 1, 20], 24)), wired: true, armed: true }]
}

#[cfg(windows)]
fn windows_adapters() -> anyhow::Result<Vec<WakeAdapter>> {
    use windows::Win32::NetworkManagement::IpHelper::*;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
    const IF_TYPE_IEEE80211: u32 = 71;

    let armed = armed_devices();
    let mut size = 32 * 1024u32;
    let mut buf: Vec<u64>;
    loop {
        buf = vec![0u64; size as usize / 8 + 1];
        let p = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        // SAFETY: the buffer is `size` bytes, 8-byte aligned.
        let r = unsafe {
            GetAdaptersAddresses(
                AF_INET.0 as u32,
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_INCLUDE_ALL_INTERFACES,
                None,
                Some(p),
                &mut size,
            )
        };
        match r {
            0 => break,
            111 => continue, // ERROR_BUFFER_OVERFLOW: `size` now holds what's needed
            232 => return Ok(Vec::new()), // ERROR_NO_DATA
            e => anyhow::bail!("GetAdaptersAddresses failed ({e})"),
        }
    }
    let mut out = Vec::new();
    let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !p.is_null() {
        // SAFETY: a list GetAdaptersAddresses filled in, alive while `buf` is.
        let a = unsafe { &*p };
        p = a.Next;
        if a.IfType != IF_TYPE_ETHERNET_CSMACD && a.IfType != IF_TYPE_IEEE80211 {
            continue;
        }
        if a.PhysicalAddressLength != 6 {
            continue;
        }
        let description = unsafe { a.Description.to_string() }.unwrap_or_default();
        let lower = description.to_lowercase();
        // Virtual switches, VPNs and the like can't wake anything.
        if ["virtual", "hyper-v", "vpn", "tap-", "wintun", "loopback", "bluetooth", "wi-fi direct", "vmware", "virtualbox"]
            .iter()
            .any(|w| lower.contains(w))
        {
            continue;
        }
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&a.PhysicalAddress[..6]);
        if mac == [0; 6] {
            continue;
        }
        let mut ipv4 = None;
        let mut u = a.FirstUnicastAddress;
        while !u.is_null() {
            // SAFETY: as above.
            let ua = unsafe { &*u };
            u = ua.Next;
            let sa = ua.Address.lpSockaddr;
            if sa.is_null() || unsafe { (*sa).sa_family } != AF_INET {
                continue;
            }
            let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
            let ip = unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes();
            if ip[0] == 169 && ip[1] == 254 {
                continue;
            }
            ipv4 = Some((ip, ua.OnLinkPrefixLength));
            break;
        }
        let armed = armed.iter().any(|d| d.eq_ignore_ascii_case(&description) || d.to_lowercase().starts_with(&lower));
        out.push(WakeAdapter { mac, ipv4, wired: a.IfType == IF_TYPE_ETHERNET_CSMACD, armed });
    }
    // Wired first: a wired adapter wakes from sleep far more reliably.
    out.sort_by_key(|a| (!a.wired, a.ipv4.is_none(), !a.armed));
    Ok(out)
}

/// The devices Windows lets wake the PC, as `powercfg` names them.
#[cfg(windows)]
fn armed_devices() -> Vec<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("powercfg")
        .args(["/devicequery", "wake_armed"])
        .creation_flags(0x0800_0000)
        .output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
        Err(_) => Vec::new(),
    }
}
