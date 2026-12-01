use crate::storage::Paths;
use anyhow::{Context, Result, ensure};
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

pub const ADAPTER: &str = "AimiliVPN-TUN";

pub struct Platform {
    pub admin: bool,
    pub adapter: &'static str,
    pub openvpn: Option<PathBuf>,
    pub wintun: bool,
}

impl Platform {
    pub fn detect(paths: &Paths, adapter: &'static str) -> Self {
        let openvpn = std::env::var_os("OPENVPN_EXE")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_file())
            .or_else(|| {
                [
                    "runtime/openvpn26/OpenVPN/bin/openvpn.exe",
                    "runtime/openvpn/OpenVPN/bin/openvpn.exe",
                    "openvpn.exe",
                ]
                .into_iter()
                .map(|p| paths.at(p))
                .find(|p| p.is_file())
            })
            .or_else(|| {
                std::env::var_os("ProgramFiles")
                    .map(PathBuf::from)
                    .map(|p| p.join("OpenVPN/bin/openvpn.exe"))
                    .filter(|p| p.is_file())
            });
        let wintun = openvpn
            .as_ref()
            .is_some_and(|p| p.with_file_name("wintun.dll").is_file());
        Self {
            admin: elevated(),
            adapter,
            openvpn,
            wintun,
        }
    }

    pub fn executable(&self) -> Result<&Path> {
        ensure!(self.admin, "请通过 Start.cmd 启动并允许管理员权限");
        let exe = self.openvpn.as_deref().context("未找到内置 OpenVPN")?;
        ensure!(self.wintun, "找不到 Wintun 驱动库");
        Ok(exe)
    }
}

pub fn command(path: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(path);
    cmd.kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd
}

pub async fn ensure_adapter(exe: &Path, adapter: &str) -> Result<()> {
    if adapter_index(adapter).is_some() {
        return Ok(());
    }
    let output = timeout(
        Duration::from_secs(30),
        command(exe.with_file_name("tapctl.exe"))
            .args(["create", "--hwid", "wintun", "--name", adapter])
            .output(),
    )
    .await??;
    ensure!(
        output.status.success() && adapter_index(adapter).is_some(),
        "无法创建专用 Wintun 网卡: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

pub async fn clear_routes(adapter: &str) {
    if adapter_index(adapter).is_none() {
        return;
    }
    let _ = timeout(
        Duration::from_secs(4),
        command("netsh.exe")
            .args([
                "interface",
                "ipv4",
                "delete",
                "route",
                "prefix=0.0.0.0/0",
                &format!("interface={adapter}"),
                "store=active",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status(),
    )
    .await;
}

#[cfg(windows)]
fn elevated() -> bool {
    // This is queried once, not for each status request.
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

#[cfg(windows)]
fn adapter_index(adapter: &str) -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::{
        IpHelper::{ConvertInterfaceAliasToLuid, ConvertInterfaceLuidToIndex},
        Ndis::NET_LUID_LH,
    };
    let name: Vec<u16> = adapter.encode_utf16().chain(Some(0)).collect();
    let mut luid = NET_LUID_LH::default();
    let mut index = 0;
    // Both calls write to local initialized values and do not retain pointers.
    unsafe {
        if ConvertInterfaceAliasToLuid(name.as_ptr(), &mut luid) == 0
            && ConvertInterfaceLuidToIndex(&luid, &mut index) == 0
            && index != 0
        {
            return Some(index);
        }
    }
    None
}

#[cfg(windows)]
pub fn adapter_address(adapter: &str) -> Option<(u32, Ipv4Addr)> {
    use windows_sys::Win32::{
        NetworkManagement::IpHelper::{FreeMibTable, GetUnicastIpAddressTable},
        Networking::WinSock::{AF_INET, IpDadStatePreferred},
    };
    let index = adapter_index(adapter)?;
    let mut table = std::ptr::null_mut();
    // The IP helper allocates a row array sized by NumEntries. Always free it,
    // including when this adapter has no preferred address yet.
    unsafe {
        if GetUnicastIpAddressTable(AF_INET, &mut table) != 0 || table.is_null() {
            return None;
        }
        let rows = std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).Table).cast(),
            (*table).NumEntries as usize,
        );
        let ip = rows.iter().find_map(
            |row: &windows_sys::Win32::NetworkManagement::IpHelper::MIB_UNICASTIPADDRESS_ROW| {
                if row.InterfaceIndex != index || row.DadState != IpDadStatePreferred {
                    return None;
                }
                let ip = Ipv4Addr::from(row.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes());
                (!ip.is_link_local() && !ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
            },
        );
        FreeMibTable(table.cast());
        ip.map(|value| (index, value))
    }
}

#[cfg(windows)]
pub fn pin_socket(socket: &socket2::Socket, index: u32) -> std::io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        IP_UNICAST_IF, IPPROTO_IP, SOCKET_ERROR, WSAGetLastError, setsockopt,
    };
    // Winsock requires the interface index in network byte order.
    let index = index.to_be();
    unsafe {
        let result = setsockopt(
            socket.as_raw_socket() as usize,
            IPPROTO_IP,
            IP_UNICAST_IF,
            std::ptr::addr_of!(index).cast(),
            std::mem::size_of_val(&index) as i32,
        );
        if result == SOCKET_ERROR {
            return Err(std::io::Error::from_raw_os_error(WSAGetLastError()));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn elevated() -> bool {
    false
}
#[cfg(not(windows))]
fn adapter_index(_: &str) -> Option<u32> {
    None
}
#[cfg(not(windows))]
pub fn adapter_address(_: &str) -> Option<(u32, Ipv4Addr)> {
    None
}
#[cfg(not(windows))]
pub fn pin_socket(_: &socket2::Socket, _: u32) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Windows Wintun required",
    ))
}
