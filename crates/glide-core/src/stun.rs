//! Minimal STUN (RFC 5389) binding client used to learn our public UDP mapping.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const MAGIC: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

pub const SERVERS: &[&str] = &["stun.cloudflare.com:3478", "stun.l.google.com:19302"];

pub fn binding_request(txid: &[u8; 12]) -> Vec<u8> {
    let mut m = Vec::with_capacity(20);
    m.extend_from_slice(&0x0001u16.to_be_bytes());
    m.extend_from_slice(&0u16.to_be_bytes());
    m.extend_from_slice(&MAGIC);
    m.extend_from_slice(txid);
    m
}

pub fn is_stun(b: &[u8]) -> bool {
    b.len() >= 20 && b[0] & 0xC0 == 0 && b[4..8] == MAGIC
}

/// Parse a Binding Success Response and return the (XOR-)MAPPED-ADDRESS.
pub fn parse_response(b: &[u8], txid: &[u8; 12]) -> Option<SocketAddr> {
    if !is_stun(b) || u16::from_be_bytes([b[0], b[1]]) != 0x0101 || &b[8..20] != txid {
        return None;
    }
    let len = u16::from_be_bytes([b[2], b[3]]) as usize;
    let attrs = b.get(20..20 + len)?;
    let mut i = 0;
    let mut mapped = None;
    while i + 4 <= attrs.len() {
        let ty = u16::from_be_bytes([attrs[i], attrs[i + 1]]);
        let alen = u16::from_be_bytes([attrs[i + 2], attrs[i + 3]]) as usize;
        let v = attrs.get(i + 4..i + 4 + alen)?;
        match ty {
            0x0020 => return parse_addr(v, true, txid),
            0x0001 => mapped = parse_addr(v, false, txid),
            _ => {}
        }
        i += 4 + ((alen + 3) & !3);
    }
    mapped
}

fn parse_addr(v: &[u8], xor: bool, txid: &[u8; 12]) -> Option<SocketAddr> {
    if v.len() < 8 {
        return None;
    }
    let family = v[1];
    let mut port = u16::from_be_bytes([v[2], v[3]]);
    if xor {
        port ^= 0x2112;
    }
    match family {
        0x01 => {
            let mut a = [v[4], v[5], v[6], v[7]];
            if xor {
                for (i, x) in a.iter_mut().enumerate() {
                    *x ^= MAGIC[i];
                }
            }
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(a)), port))
        }
        0x02 if v.len() >= 20 => {
            let mut a = [0u8; 16];
            a.copy_from_slice(&v[4..20]);
            if xor {
                let mut key = [0u8; 16];
                key[..4].copy_from_slice(&MAGIC);
                key[4..].copy_from_slice(txid);
                for i in 0..16 {
                    a[i] ^= key[i];
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(a)), port))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xor_mapped() {
        let txid = [7u8; 12];
        // Response for 203.0.113.9:54321
        let ip = [203u8, 0, 113, 9];
        let port: u16 = 54321;
        let mut attr = vec![0x00, 0x01];
        attr.extend_from_slice(&(port ^ 0x2112).to_be_bytes());
        for i in 0..4 {
            attr.push(ip[i] ^ MAGIC[i]);
        }
        let mut m = vec![0x01, 0x01];
        m.extend_from_slice(&((4 + attr.len()) as u16).to_be_bytes());
        m.extend_from_slice(&MAGIC);
        m.extend_from_slice(&txid);
        m.extend_from_slice(&0x0020u16.to_be_bytes());
        m.extend_from_slice(&(attr.len() as u16).to_be_bytes());
        m.extend_from_slice(&attr);
        assert_eq!(parse_response(&m, &txid), Some("203.0.113.9:54321".parse().unwrap()));
    }
}
