//! Relay host helpers: local hostname, reverse DNS lookup, and Linux allocator / RSS controls.

/// This computer's short name ("Alex-MacBook-Pro.local" -> "Alex-MacBook-Pro").
pub fn short_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0 {
            let end = buffer.iter().position(|&byte| byte == 0).unwrap_or(buffer.len());
            let name = String::from_utf8_lossy(&buffer[..end]).to_string();
            if let Some(short) = name.trim_end_matches('.').split('.').next().filter(|s| !s.is_empty()) {
                return short.to_string();
            }
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "this computer".into())
}

/// The name DNS gives an address (`getnameinfo`, so `/etc/hosts` and the system resolver count). Blocks: call it off
/// the async runtime.
pub fn reverse_lookup(ip: std::net::IpAddr) -> Option<String> {
    #[cfg(unix)]
    {
        use std::net::IpAddr;
        // SAFETY: zeroed sockaddrs are valid; getnameinfo receives the right length for the family and a sized buffer.
        unsafe {
            let mut storage: libc::sockaddr_storage = std::mem::zeroed();
            let length = match ip {
                IpAddr::V4(v4) => {
                    let address = &mut *(&mut storage as *mut libc::sockaddr_storage).cast::<libc::sockaddr_in>();
                    address.sin_family = libc::AF_INET as libc::sa_family_t;
                    address.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(v4.octets()) };
                    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
                    {
                        address.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
                    }
                    std::mem::size_of::<libc::sockaddr_in>()
                }
                IpAddr::V6(v6) => {
                    let address = &mut *(&mut storage as *mut libc::sockaddr_storage).cast::<libc::sockaddr_in6>();
                    address.sin6_family = libc::AF_INET6 as libc::sa_family_t;
                    address.sin6_addr = libc::in6_addr { s6_addr: v6.octets() };
                    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
                    {
                        address.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
                    }
                    std::mem::size_of::<libc::sockaddr_in6>()
                }
            };
            let mut host = [0 as libc::c_char; 1025];
            let status = libc::getnameinfo(
                (&storage as *const libc::sockaddr_storage).cast(),
                length as libc::socklen_t,
                host.as_mut_ptr(),
                host.len() as libc::socklen_t,
                std::ptr::null_mut(),
                0,
                libc::NI_NAMEREQD,
            );
            if status != 0 {
                return None;
            }
            let name = std::ffi::CStr::from_ptr(host.as_ptr()).to_string_lossy().trim().to_string();
            (!name.is_empty() && name.parse::<IpAddr>().is_err()).then_some(name)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = ip;
        None
    }
}

/// Keeps glibc from holding on to large buffers (CDP answers, screenshots) once the relay frees them. Once per process.
pub fn tune_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // SAFETY: mallopt only changes allocator parameters.
            unsafe {
                libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
                libc::mallopt(libc::M_TRIM_THRESHOLD, 4 * 1024 * 1024);
                libc::mallopt(libc::M_ARENA_MAX, 2);
            }
        });
    }
}

/// Hands freed heap memory back to the OS on glibc. Blocks briefly: call it off the async runtime.
pub fn release_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only returns free memory.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// The process's resident memory in bytes on Linux.
pub fn resident_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let kb: u64 = status.lines().find(|l| l.starts_with("VmRSS:"))?.split_whitespace().nth(1)?.parse().ok()?;
        Some(kb * 1024)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
