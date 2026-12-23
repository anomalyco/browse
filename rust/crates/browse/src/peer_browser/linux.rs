use super::matches_peer;
use std::net::{IpAddr, SocketAddr};

// /proc prints each network-order 32-bit word as a host-order integer.
fn endpoint(text: &str, ipv6: bool) -> Option<SocketAddr> {
    let (address, port) = text.split_once(':')?;
    if address.len() != if ipv6 { 32 } else { 8 } {
        return None;
    }
    let mut octets = [0; 16];
    for (src, dst) in address.as_bytes().as_chunks::<8>().0.iter().zip(octets.as_chunks_mut::<4>().0) {
        let raw = u32::from_str_radix(std::str::from_utf8(src).ok()?, 16).ok()?;
        *dst = raw.to_ne_bytes();
    }
    let ip = if ipv6 { IpAddr::from(octets) } else { IpAddr::from([octets[0], octets[1], octets[2], octets[3]]) };
    Some(SocketAddr::new(ip, u16::from_str_radix(port, 16).ok()?))
}

pub(super) fn parse_proc_net_tcp(contents: &str, peer: SocketAddr, relay_port: u16, ipv6: bool) -> Option<u64> {
    contents.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let local = fields.nth(1)?;
        let remote = fields.next()?;
        if fields.next()? != "01" || !matches_peer(peer, relay_port, endpoint(local, ipv6)?, endpoint(remote, ipv6)?) {
            return None;
        }
        // tx_queue:rx_queue, timer, retrnsmt, uid, timeout, inode
        fields.nth(5)?.parse().ok().filter(|&inode| inode != 0)
    })
}

#[cfg(target_os = "linux")]
pub(super) fn peer_executable_excluding(peer: SocketAddr, relay_port: u16, exclude_pid: Option<u32>) -> Option<std::path::PathBuf> {
    use std::{fs, path::PathBuf};
    // An IPv4 listener can also accept a connection from an IPv4-mapped IPv6 client.
    let inode = [("/proc/net/tcp", false), ("/proc/net/tcp6", true)].into_iter().find_map(|(path, ipv6)| {
        if !ipv6 && peer.ip().to_canonical().is_ipv6() {
            return None;
        }
        parse_proc_net_tcp(&fs::read_to_string(path).ok()?, peer, relay_port, ipv6)
    })?;
    let socket = PathBuf::from(format!("socket:[{inode}]"));
    for process in fs::read_dir("/proc").ok()?.flatten() {
        let Ok(pid) = process.file_name().to_string_lossy().parse::<u32>() else { continue };
        if Some(pid) == exclude_pid {
            continue;
        }
        let Ok(fds) = fs::read_dir(process.path().join("fd")) else { continue };
        if fds.flatten().any(|fd| fs::read_link(fd.path()).is_ok_and(|target| target == socket)) {
            return fs::read_link(process.path().join("exe")).ok();
        }
    }
    None
}
