//! Wake-on-LAN: the "magic packet" (6 × 0xFF, then the target MAC 16 times; AMD "Magic Packet
//! Technology" white paper, 1995) sent as UDP broadcast to ports 9 and 7. The PC's network adapter
//! must have Wake-on-LAN enabled (adapter settings and, for a PC that is off, the BIOS/UEFI).

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};

use anyhow::{Context, Result, bail};

/// "aa:bb:cc:dd:ee:ff" (or with '-') → bytes.
pub fn parse_mac(s: &str) -> Result<[u8; 6]> {
    let parts: Vec<&str> = s.split([':', '-']).collect();
    if parts.len() != 6 {
        bail!("bad MAC address {s}");
    }
    let mut m = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        m[i] = u8::from_str_radix(p, 16).with_context(|| format!("bad MAC address {s}"))?;
    }
    Ok(m)
}

pub fn magic_packet(mac: [u8; 6]) -> Vec<u8> {
    let mut p = vec![0xFF; 6];
    for _ in 0..16 {
        p.extend_from_slice(&mac);
    }
    p
}

/// Sends the magic packet to the LAN broadcast address and, when the PC's last address is known, to
/// its /24 subnet broadcast (some routers drop 255.255.255.255).
pub fn wake(mac: &str, last_addr: Option<SocketAddr>) -> Result<()> {
    let packet = magic_packet(parse_mac(mac)?);
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    sock.set_broadcast(true)?;
    let mut targets = vec![Ipv4Addr::BROADCAST];
    if let Some(SocketAddr::V4(a)) = last_addr {
        let o = a.ip().octets();
        targets.push(Ipv4Addr::new(o[0], o[1], o[2], 255));
    }
    let mut sent = 0;
    for ip in targets {
        for port in [9u16, 7] {
            if sock.send_to(&packet, (ip, port)).is_ok() {
                sent += 1;
            }
        }
    }
    if sent == 0 {
        bail!("could not send the wake-up packet");
    }
    tracing::info!(mac, sent, "Wake-on-LAN packet sent");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_shape() {
        let m = parse_mac("0A:1b:2c:3D:4e:5F").unwrap();
        assert_eq!(m, [0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x5f]);
        let p = magic_packet(m);
        assert_eq!(p.len(), 102);
        assert_eq!(&p[..6], &[0xFF; 6]);
        assert_eq!(&p[96..], &m);
        assert!(parse_mac("0a:1b:2c").is_err());
        assert!(parse_mac("zz:1b:2c:3d:4e:5f").is_err());
    }
}
