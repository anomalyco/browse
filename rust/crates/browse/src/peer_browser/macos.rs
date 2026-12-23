//! Darwin's libproc reports descriptors by process. Only resolve a path after matching the socket.
use super::matches_peer;
use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

const PROC_PIDFDSOCKETINFO: i32 = 3;
const SOCKINFO_TCP: i32 = 2;
const TSI_S_ESTABLISHED: i32 = 4;
const INI_IPV4: u8 = 1;
const INI_IPV6: u8 = 2;

// <sys/proc_info.h>: libc exposes the calls but not socket_fdinfo. Keep unused fields opaque.
// soi_proto is a 528-byte union; we only read its tcp_sockinfo arm through tcpsi_state.
#[repr(C)]
struct SocketFdInfo {
    file_info: [u64; 3],
    stat: libc::vinfo_stat,
    handles: [u64; 2],
    socket_fields: [u32; 8],
    socket_buffers: [u32; 12],
    soi_kind: i32,
    reserved: u32,
    insi_fport: i32,
    insi_lport: i32,
    generation: u64,
    flags_and_flow: [u32; 2],
    insi_vflag: u8,
    ttl_and_reserved: [u8; 7],
    insi_faddr: [u8; 16],
    insi_laddr: [u8; 16],
    ip_options: [u8; 16],
    tcpsi_state: i32,
    rest: [u8; 528 - 84],
}

fn connected(pid: i32, fd: i32, peer: SocketAddr, port: u16) -> bool {
    // SAFETY: the C layout contains only integers and byte arrays; every bit pattern is valid.
    let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
    let size = size_of::<SocketFdInfo>() as i32;
    // SAFETY: the output pointer is aligned and writable for exactly size bytes.
    let n = unsafe { libc::proc_pidfdinfo(pid, fd, PROC_PIDFDSOCKETINFO, (&raw mut info).cast(), size) };
    if n != size || info.soi_kind != SOCKINFO_TCP || info.tcpsi_state != TSI_S_ESTABLISHED {
        return false;
    }
    let ip = |addr: [u8; 16]| {
        if info.insi_vflag & INI_IPV4 != 0 {
            // in4in6_addr pads the IPv4 address with three leading words.
            IpAddr::from([addr[12], addr[13], addr[14], addr[15]])
        } else {
            IpAddr::from(addr)
        }
    };
    info.insi_vflag & (INI_IPV4 | INI_IPV6) != 0 && matches_peer(
        peer, port,
        SocketAddr::new(ip(info.insi_laddr), u16::from_be(info.insi_lport as u16)),
        SocketAddr::new(ip(info.insi_faddr), u16::from_be(info.insi_fport as u16)),
    )
}

// Both lists can grow during enumeration. Retry full buffers, bounding work even under churn.
fn list<T: Copy>(initial: usize, empty: T, fill: impl Fn(*mut libc::c_void, i32) -> i32) -> Option<Vec<T>> {
    let mut rows = Vec::new();
    let mut capacity = initial;
    while capacity <= 1 << 20 {
        rows.try_reserve(capacity - rows.len()).ok()?;
        rows.resize(capacity, empty);
        let bytes = i32::try_from(size_of_val(rows.as_slice())).ok()?;
        let count = usize::try_from(fill(rows.as_mut_ptr().cast(), bytes)).ok()?;
        if count == 0 {
            return None;
        }
        if count < capacity {
            rows.truncate(count);
            return Some(rows);
        }
        capacity *= 2;
    }
    None
}

pub(super) fn peer_executable_excluding(peer: SocketAddr, relay_port: u16, exclude_pid: Option<u32>) -> Option<PathBuf> {
    // SAFETY: list supplies a writable array of i32 PIDs and its byte length.
    let pids = list(1024, 0i32, |buf, bytes| unsafe { libc::proc_listallpids(buf, bytes) })?;
    for pid in pids {
        if pid <= 0 || Some(pid as u32) == exclude_pid {
            continue;
        }
        let empty = libc::proc_fdinfo { proc_fd: -1, proc_fdtype: 0 };
        let Some(fds) = list(128, empty, |buf, bytes| {
            // SAFETY: list supplies a writable proc_fdinfo array. This call returns bytes, not rows.
            let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buf, bytes) };
            n / libc::PROC_PIDLISTFD_SIZE
        }) else { continue };
        if fds.iter().any(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32 && connected(pid, fd.proc_fd, peer, relay_port)) {
            let mut path = vec![0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            // SAFETY: path is writable for the given byte count. proc_pidpath excludes the trailing NUL.
            let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
            if len <= 0 || len as usize >= path.len() {
                return None;
            }
            path.truncate(len as usize);
            return Some(OsString::from_vec(path).into());
        }
    }
    None
}
