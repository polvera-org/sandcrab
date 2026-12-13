//! Minimal rtnetlink: bring an interface up (`RTM_NEWLINK`) and install an `unreachable`
//! IPv4 route (`RTM_NEWROUTE`).
//!
//! Hand-encoded instead of pulling `netlink-packet-route` + `netlink-sys` into the static
//! guest binary for two messages. Encoding / ack parsing are pure and unit-tested;
//! the socket I/O is Linux-only.

const NLMSG_HDRLEN: usize = 16;
const IFINFOMSG_LEN: usize = 16;
const RTM_NEWLINK: u16 = 16;
const NLMSG_ERROR: u16 = 2;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const IFF_UP: u32 = 0x1;
const RTMSG_LEN: usize = 12;
const RTM_NEWROUTE: u16 = 24;
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_CREATE: u16 = 0x400;
const AF_INET: u8 = 2;
const RT_TABLE_MAIN: u8 = 254;
const RTPROT_STATIC: u8 = 4;
const RTN_UNREACHABLE: u8 = 7;
const RTA_DST: u16 = 1;

/// IPv4 ranges a sandbox with internet access must never reach, as `(network, prefix)`:
/// link-local, where cloud hosts serve instance metadata and credentials (169.254.169.254).
pub const DENIED_ROUTES: [(std::net::Ipv4Addr, u8); 1] =
    [(std::net::Ipv4Addr::new(169, 254, 0, 0), 16)];

/// Docker Desktop's name for the host, its loopback-only services included. It does not
/// resolve on Docker Engine.
#[cfg(target_os = "linux")]
const HOST_NAME: &str = "host.docker.internal";

/// `RTM_NEWLINK` setting `IFF_UP` on interface `index` (native endian, as netlink requires).
#[must_use]
pub fn encode_link_up(index: u32, seq: u32) -> [u8; NLMSG_HDRLEN + IFINFOMSG_LEN] {
    let mut m = [0u8; NLMSG_HDRLEN + IFINFOMSG_LEN];
    let len = u32::try_from(m.len()).expect("fixed size");
    m[0..4].copy_from_slice(&len.to_ne_bytes());
    m[4..6].copy_from_slice(&RTM_NEWLINK.to_ne_bytes());
    m[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    // nlmsg_pid = 0 (kernel assigns); ifinfomsg: family AF_UNSPEC, pad, type 0.
    m[20..24].copy_from_slice(&index.to_ne_bytes()); // ifi_index (i32; ifindex > 0)
    m[24..28].copy_from_slice(&IFF_UP.to_ne_bytes()); // ifi_flags
    m[28..32].copy_from_slice(&IFF_UP.to_ne_bytes()); // ifi_change
    m
}

/// `RTM_NEWROUTE` for an `unreachable` route to `dst/prefix` in the main table. Create or
/// replace, so a repeat is not an error. A connect to the range then fails at once with
/// `EHOSTUNREACH`, whatever the default route says.
#[must_use]
pub fn encode_unreachable_route(
    dst: std::net::Ipv4Addr,
    prefix: u8,
    seq: u32,
) -> [u8; NLMSG_HDRLEN + RTMSG_LEN + 8] {
    let mut m = [0u8; NLMSG_HDRLEN + RTMSG_LEN + 8];
    let len = u32::try_from(m.len()).expect("fixed size");
    m[0..4].copy_from_slice(&len.to_ne_bytes());
    m[4..6].copy_from_slice(&RTM_NEWROUTE.to_ne_bytes());
    m[6..8]
        .copy_from_slice(&(NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE).to_ne_bytes());
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    // rtmsg: family, dst_len, src_len 0, tos 0, table, protocol, scope 0 (universe), type.
    m[16] = AF_INET;
    m[17] = prefix;
    m[20] = RT_TABLE_MAIN;
    m[21] = RTPROT_STATIC;
    m[23] = RTN_UNREACHABLE;
    // rtm_flags = 0; then one attribute: RTA_DST, 4 + 4 bytes.
    m[28..30].copy_from_slice(&8u16.to_ne_bytes());
    m[30..32].copy_from_slice(&RTA_DST.to_ne_bytes());
    m[32..36].copy_from_slice(&dst.octets());
    m
}

/// Parse the kernel's `NLMSG_ERROR` ack for `seq`: `Ok(())` for error 0, `Err(errno)` else.
pub fn parse_ack(buf: &[u8], seq: u32) -> Result<(), String> {
    if buf.len() < NLMSG_HDRLEN + 4 {
        return Err(format!("short netlink reply ({} bytes)", buf.len()));
    }
    let ty = u16::from_ne_bytes([buf[4], buf[5]]);
    let got_seq = u32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]);
    if ty != NLMSG_ERROR {
        return Err(format!("unexpected netlink message type {ty}"));
    }
    if got_seq != seq {
        return Err(format!("netlink ack for seq {got_seq}, expected {seq}"));
    }
    let err = i32::from_ne_bytes([buf[16], buf[17], buf[18], buf[19]]);
    if err == 0 {
        Ok(())
    } else {
        Err(format!("netlink error {}", -err))
    }
}

/// Send one request and read its ack.
#[cfg(target_os = "linux")]
fn request(msg: &[u8], seq: u32) -> std::io::Result<()> {
    use rustix::net::{
        AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, netlink, recv, sendto,
        socket_with,
    };
    let fd = socket_with(
        AddressFamily::NETLINK,
        SocketType::RAW,
        SocketFlags::CLOEXEC,
        None,
    )?;
    sendto(
        &fd,
        msg,
        SendFlags::empty(),
        &netlink::SocketAddrNetlink::new(0, 0),
    )?;
    let mut buf = [0u8; 512];
    let (n, _) = recv(&fd, &mut buf, RecvFlags::empty())?;
    parse_ack(&buf[..n], seq).map_err(std::io::Error::other)
}

#[cfg(target_os = "linux")]
pub fn link_up(name: &str) -> std::io::Result<()> {
    use rustix::net::{AddressFamily, SocketType, netdevice, socket};
    let index = {
        let probe = socket(AddressFamily::INET, SocketType::DGRAM, None)?;
        netdevice::name_to_index(&probe, name)?
    };
    request(&encode_link_up(index, 1), 1)
}

/// Make every range of [`DENIED_ROUTES`], and the address of [`HOST_NAME`] where it
/// resolves, unreachable in this network namespace. Needs `CAP_NET_ADMIN`; a process without
/// it cannot undo the routes.
#[cfg(target_os = "linux")]
pub fn deny_routes() -> std::io::Result<()> {
    use std::net::{IpAddr, ToSocketAddrs};
    let host = (HOST_NAME, 0).to_socket_addrs().into_iter().flatten();
    let host = host.filter_map(|a| match a.ip() {
        IpAddr::V4(ip) => Some((ip, 32)),
        IpAddr::V6(_) => None,
    });
    for (seq, (dst, prefix)) in (1u32..).zip(DENIED_ROUTES.into_iter().chain(host)) {
        request(&encode_unreachable_route(dst, prefix, seq), seq)
            .map_err(|e| std::io::Error::new(e.kind(), format!("route {dst}/{prefix}: {e}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_link_up() {
        let m = encode_link_up(1, 7);
        assert_eq!(u32::from_ne_bytes(m[0..4].try_into().unwrap()), 32);
        assert_eq!(u16::from_ne_bytes(m[4..6].try_into().unwrap()), RTM_NEWLINK);
        assert_eq!(u16::from_ne_bytes(m[6..8].try_into().unwrap()), 0x5);
        assert_eq!(u32::from_ne_bytes(m[8..12].try_into().unwrap()), 7);
        assert_eq!(m[16], 0, "AF_UNSPEC");
        assert_eq!(i32::from_ne_bytes(m[20..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_ne_bytes(m[24..28].try_into().unwrap()), IFF_UP);
        assert_eq!(u32::from_ne_bytes(m[28..32].try_into().unwrap()), IFF_UP);
    }

    #[test]
    fn encodes_unreachable_route() {
        let m = encode_unreachable_route(std::net::Ipv4Addr::new(169, 254, 0, 0), 16, 3);
        assert_eq!(u32::from_ne_bytes(m[0..4].try_into().unwrap()), 36);
        assert_eq!(
            u16::from_ne_bytes(m[4..6].try_into().unwrap()),
            RTM_NEWROUTE
        );
        assert_eq!(u16::from_ne_bytes(m[6..8].try_into().unwrap()), 0x505);
        assert_eq!(u32::from_ne_bytes(m[8..12].try_into().unwrap()), 3);
        assert_eq!(&m[16..24], &[2, 16, 0, 0, 254, 4, 0, 7]);
        assert_eq!(&m[24..28], &[0; 4], "no flags");
        assert_eq!(u16::from_ne_bytes(m[28..30].try_into().unwrap()), 8);
        assert_eq!(u16::from_ne_bytes(m[30..32].try_into().unwrap()), RTA_DST);
        assert_eq!(&m[32..36], &[169, 254, 0, 0]);
    }

    /// Unprivileged, the kernel parses the route request and answers EPERM; as root (in a
    /// throwaway namespace only) it would install it, so root skips.
    #[cfg(target_os = "linux")]
    #[test]
    fn kernel_parses_route_request() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        let e = deny_routes().unwrap_err();
        assert!(e.to_string().contains("netlink error 1"), "{e}");
    }

    fn ack(seq: u32, err: i32) -> Vec<u8> {
        let mut b = vec![0u8; 36];
        b[0..4].copy_from_slice(&36u32.to_ne_bytes());
        b[4..6].copy_from_slice(&NLMSG_ERROR.to_ne_bytes());
        b[8..12].copy_from_slice(&seq.to_ne_bytes());
        b[16..20].copy_from_slice(&err.to_ne_bytes());
        b
    }

    #[test]
    fn parses_acks() {
        assert_eq!(parse_ack(&ack(1, 0), 1), Ok(()));
        assert!(parse_ack(&ack(1, -1), 1).unwrap_err().contains("error 1"));
        assert!(parse_ack(&ack(2, 0), 1).is_err());
        assert!(parse_ack(&[0; 4], 1).is_err());
    }

    /// Real kernel round trip: as root `lo` goes up; unprivileged the kernel parses the
    /// request and answers EPERM, which still proves the encoding and ack parsing.
    #[cfg(target_os = "linux")]
    #[test]
    fn kernel_accepts_request() {
        match link_up("lo") {
            Ok(()) => {}
            Err(e) => assert!(e.to_string().contains("netlink error 1"), "{e}"),
        }
    }
}
