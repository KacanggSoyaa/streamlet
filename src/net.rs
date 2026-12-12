//! Local IPv4 adapter discovery (Wi-Fi, Ethernet, USB RNDIS tethering, link-local).

use std::net::{Ipv4Addr, UdpSocket};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalAddr {
    pub ip: String,
    pub adapter: String,
    pub is_usb_or_wired: bool,
    pub is_link_local: bool,
}

impl LocalAddr {
    pub fn display_label(&self) -> String {
        format!("{} ({})", self.ip, self.adapter)
    }
}

pub fn local_ipv4_addrs() -> Vec<LocalAddr> {
    let mut addrs = windows_ipv4_addrs();
    if addrs.is_empty() {
        if let Some(ip) = udp_outbound_ip() {
            addrs.push(LocalAddr {
                ip,
                adapter: "Default route".into(),
                is_usb_or_wired: false,
                is_link_local: false,
            });
        }
    }
    sort_addrs(&mut addrs);
    addrs
}

fn udp_outbound_ip() -> Option<String> {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .ok()
        .map(|a| a.ip().to_string())
}

fn sort_addrs(addrs: &mut [LocalAddr]) {
    addrs.sort_by(|a, b| {
        a.is_link_local
            .cmp(&b.is_link_local)
            .then_with(|| b.is_usb_or_wired.cmp(&a.is_usb_or_wired))
            .then_with(|| a.adapter.cmp(&b.adapter))
            .then_with(|| a.ip.cmp(&b.ip))
    });
}

fn looks_usb_or_wired(adapter: &str, desc: &str) -> bool {
    let joined = format!("{adapter} {desc}").to_ascii_lowercase();
    joined.contains("rndis")
        || joined.contains("usb")
        || joined.contains("tether")
        || joined.contains("ethernet")
        || joined.contains("android")
}

#[cfg(windows)]
fn windows_ipv4_addrs() -> Vec<LocalAddr> {
    use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;

    let mut size: u32 = 16 * 1024;
    let mut buf = vec![0u8; size as usize];
    let mut ret = unsafe {
        GetAdaptersAddresses(
            AF_INET as u32,
            flags,
            std::ptr::null(),
            buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
            &mut size,
        )
    };
    if ret == ERROR_BUFFER_OVERFLOW && size > 0 {
        buf.resize(size as usize, 0);
        ret = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
    }
    if ret != 0 {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut ptr = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !ptr.is_null() {
        let adapter = unsafe { &*ptr };
        if adapter.OperStatus == IfOperStatusUp && adapter.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
            let friendly = unsafe { wide_to_string(adapter.FriendlyName) };
            let desc = unsafe { wide_to_string(adapter.Description) };
            let usb_or_wired = looks_usb_or_wired(&friendly, &desc);
            let label = if friendly.is_empty() { desc } else { friendly };

            let mut u = adapter.FirstUnicastAddress;
            while !u.is_null() {
                let ua = unsafe { &*u };
                let sa = ua.Address.lpSockaddr;
                if !sa.is_null() && unsafe { (*sa).sa_family } == AF_INET {
                    let sin = unsafe { &*(sa as *const SOCKADDR_IN) };
                    let b = unsafe { sin.sin_addr.S_un.S_un_b };
                    let ip = Ipv4Addr::new(b.s_b1, b.s_b2, b.s_b3, b.s_b4);
                    if !ip.is_loopback() && !ip.is_unspecified() {
                        out.push(LocalAddr {
                            ip: ip.to_string(),
                            adapter: label.clone(),
                            is_usb_or_wired: usb_or_wired,
                            is_link_local: ip.is_link_local(),
                        });
                    }
                }
                u = ua.Next;
            }
        }
        ptr = adapter.Next;
    }
    out
}

#[cfg(not(windows))]
fn windows_ipv4_addrs() -> Vec<LocalAddr> {
    Vec::new()
}

#[cfg(windows)]
unsafe fn wide_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_usb_and_routable_ahead_of_link_local() {
        let mut addrs = vec![
            LocalAddr {
                ip: "169.254.10.2".into(),
                adapter: "Ethernet".into(),
                is_usb_or_wired: true,
                is_link_local: true,
            },
            LocalAddr {
                ip: "192.168.1.5".into(),
                adapter: "Wi-Fi".into(),
                is_usb_or_wired: false,
                is_link_local: false,
            },
            LocalAddr {
                ip: "192.168.42.10".into(),
                adapter: "Remote NDIS".into(),
                is_usb_or_wired: true,
                is_link_local: false,
            },
        ];
        sort_addrs(&mut addrs);
        assert_eq!(addrs[0].ip, "192.168.42.10");
        assert_eq!(addrs[1].ip, "192.168.1.5");
        assert_eq!(addrs[2].ip, "169.254.10.2");
    }
}
