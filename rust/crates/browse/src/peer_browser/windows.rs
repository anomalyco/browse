//! Windows IP Helper owner-PID tables, followed by a limited-information process query.
use super::matches_peer;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

#[cfg(windows)]
pub(super) use api::peer_executable_excluding;

const MIB_TCP_STATE_ESTAB: u32 = 5;

fn owner(words: &[u32], ipv6: bool, peer: SocketAddr, port: u16, exclude_pid: Option<u32>) -> Option<u32> {
    let (&count, rows) = words.split_first()?;
    let width = if ipv6 { 14 } else { 6 };
    let v4 = |ip: u32, port: u32| SocketAddr::from((Ipv4Addr::from(ip.to_ne_bytes()), u16::from_be(port as u16)));
    let v6 = |ip: [u32; 4], port: u32| {
        let mut bytes = [0; 16];
        for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(ip) {
            *chunk = word.to_ne_bytes();
        }
        SocketAddr::from((Ipv6Addr::from(bytes), u16::from_be(port as u16)))
    };
    rows.chunks_exact(width).take(count as usize).find_map(|row| {
        let (state, local, remote, pid) = match *row {
            // MIB_TCPROW_OWNER_PID
            [state, src, sport, dst, dport, pid] => (state, v4(src, sport), v4(dst, dport), pid),
            // MIB_TCP6ROW_OWNER_PID (the scope IDs are immaterial for loopback).
            [a, b, c, d, _, sport, e, f, g, h, _, dport, state, pid] =>
                (state, v6([a, b, c, d], sport), v6([e, f, g, h], dport), pid),
            _ => return None,
        };
        (state == MIB_TCP_STATE_ESTAB && Some(pid) != exclude_pid && matches_peer(peer, port, local, remote)).then_some(pid)
    })
}

#[cfg(windows)]
mod api {
    use std::ffi::{OsString, c_void};
    use std::net::SocketAddr;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    const TCP_TABLE_OWNER_PID_CONNECTIONS: i32 = 4;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedTcpTable(table: *mut c_void, size: *mut u32, sorted: i32, family: u32, class: i32, reserved: u32) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn QueryFullProcessImageNameW(process: *mut c_void, flags: u32, path: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    struct Process(*mut c_void);

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: Process owns one successful OpenProcess handle.
            unsafe { CloseHandle(self.0) };
        }
    }

    fn executable(pid: u32) -> Option<PathBuf> {
        // SAFETY: no pointer arguments, and a null result never enters Process.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let process = Process(handle);
        let mut path = vec![0u16; 32768];
        let mut len = path.len() as u32;
        // SAFETY: the live handle and writable UTF-16 buffer cover the entire call.
        let ok = unsafe { QueryFullProcessImageNameW(process.0, 0, path.as_mut_ptr(), &mut len) };
        if ok == 0 {
            return None;
        }
        Some(OsString::from_wide(path.get(..len as usize)?).into())
    }

    // Both tables start with a DWORD count followed by DWORD-aligned rows.
    fn table(family: u32) -> Option<Vec<u32>> {
        let mut words = Vec::<u32>::new();
        let mut bytes = 0;
        for _ in 0..4 {
            let buf = if words.is_empty() { std::ptr::null_mut() } else { words.as_mut_ptr().cast() };
            // SAFETY: null with zero size requests the required length. On each retry the allocation
            // covers at least that many bytes, including if the table grew between calls.
            let status = unsafe { GetExtendedTcpTable(buf, &mut bytes, 0, family, TCP_TABLE_OWNER_PID_CONNECTIONS, 0) };
            match status {
                0 => return Some(words),
                ERROR_INSUFFICIENT_BUFFER => {
                    let count = (bytes as usize).div_ceil(4);
                    words.try_reserve(count.saturating_sub(words.len())).ok()?;
                    words.resize(count, 0);
                }
                _ => return None,
            }
        }
        None
    }

    pub(crate) fn peer_executable_excluding(peer: SocketAddr, relay_port: u16, exclude_pid: Option<u32>) -> Option<PathBuf> {
        let pid = [AF_INET, AF_INET6].into_iter().find_map(|family| {
            super::owner(&table(family)?, family == AF_INET6, peer, relay_port, exclude_pid)
        })?;
        executable(pid)
    }
}

#[test]
fn owner_pid_tables_match_both_families_and_skip_unrelated_connections() {
    let peer = "127.0.0.1:12345".parse().unwrap();
    let ip = u32::from_ne_bytes([127, 0, 0, 1]);
    let mapped = u32::from_ne_bytes([0, 0, 255, 255]);
    let local = u32::from(12345u16.to_be());
    let remote = u32::from(8080u16.to_be());
    let rows = [2, 2, ip, local, ip, remote, 100, 5, ip, local, ip, remote, 101];
    assert_eq!(owner(&rows, false, peer, 8080, None), Some(101));
    assert_eq!(owner(&rows, false, peer, 8080, Some(101)), None);
    assert_eq!(owner(&rows[..7], false, peer, 8080, None), None);
    let rows = [1, 0, 0, mapped, ip, 0, local, 0, 0, mapped, ip, 0, remote, 5, 102];
    assert_eq!(owner(&rows, true, peer, 8080, None), Some(102));
    assert_eq!(owner(&rows, true, peer, 8081, None), None);
}
