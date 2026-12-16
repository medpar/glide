//! Wakes a sleeping PC on this computer's network with a magic packet,
//! through the adapters the PC reported while connected.

use crate::store::WakeAdapter;
use std::net::{Ipv4Addr, UdpSocket};

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<u8> = s.split([':', '-']).filter_map(|p| u8::from_str_radix(p, 16).ok()).collect();
    parts.try_into().ok()
}

/// "192.168.1.20/24" → 192.168.1.255.
fn broadcast(cidr: &str) -> Option<Ipv4Addr> {
    let (ip, prefix) = cidr.split_once('/')?;
    let prefix: u32 = prefix.parse().ok().filter(|p| (8..=30).contains(p))?;
    let ip: Ipv4Addr = ip.parse().ok()?;
    let mask = u32::MAX << (32 - prefix);
    Some(Ipv4Addr::from(u32::from(ip) | !mask))
}

fn packet(mac: [u8; 6]) -> Vec<u8> {
    let mut p = vec![0xFF; 6];
    for _ in 0..16 {
        p.extend_from_slice(&mac);
    }
    p
}

/// Sends magic packets for every adapter; false if the PC reported none.
pub fn wake(adapters: &[WakeAdapter]) -> bool {
    if adapters.is_empty() {
        return false;
    }
    let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else { return false };
    let _ = sock.set_broadcast(true);
    for a in adapters {
        let Some(mac) = parse_mac(&a.mac) else { continue };
        let p = packet(mac);
        let mut targets = Vec::new();
        if let Some(b) = a.ipv4.as_deref().and_then(broadcast) {
            targets.push(b);
        }
        targets.push(Ipv4Addr::BROADCAST);
        for t in targets {
            for port in [9u16, 7] {
                let _ = sock.send_to(&p, (t, port));
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet() {
        assert_eq!(broadcast("192.168.1.20/24"), Some(Ipv4Addr::new(192, 168, 1, 255)));
        assert_eq!(broadcast("10.1.2.3/8"), Some(Ipv4Addr::new(10, 255, 255, 255)));
        assert_eq!(broadcast("10.1.2.3/31"), None);
        let mac = parse_mac("AA:BB:CC:DD:EE:0F").unwrap();
        let p = packet(mac);
        assert_eq!(p.len(), 102);
        assert_eq!(&p[..6], &[0xFF; 6]);
        assert_eq!(&p[96..], &mac);
    }
}
