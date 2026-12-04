//! Optional routed office networks. Windows stores this machine-wide decision with its firewall rules.
use base64::Engine;
use std::{io::ErrorKind, net::Ipv4Addr, path::{Path, PathBuf}};
use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};

const REGISTRY: &str = r"SOFTWARE\Atlas\LanDiagnostics";
const VALUE: &str = "TrustedIPv4";

pub(crate) fn networks(values: &[String]) -> Result<Vec<String>, String> {
    if values.len() > 16 {
        return Err("Можно указать до 16 доверенных подсетей.".into());
    }
    let mut result = Vec::new();
    for value in values {
        let invalid = || format!("Укажите частную IPv4-подсеть в формате CIDR, например 192.168.2.0/24. Ошибка в «{value}».");
        let (ip, prefix) = value.trim().split_once('/').ok_or_else(invalid)?;
        let ip: Ipv4Addr = ip.parse().map_err(|_| invalid())?;
        let prefix: u32 = prefix.parse().map_err(|_| invalid())?;
        if !(1..=32).contains(&prefix) { return Err(invalid()); }
        let mask = u32::MAX << (32 - prefix);
        let first = u32::from(ip) & mask;
        if !ip.is_private() || !Ipv4Addr::from(first).is_private() || !Ipv4Addr::from(first | !mask).is_private() {
            return Err(invalid());
        }
        if first != u32::from(ip) {
            return Err(format!("Адрес сети для «{value}» — {}/{}.", Ipv4Addr::from(first), prefix));
        }
        let cidr = format!("{ip}/{prefix}");
        if !result.contains(&cidr) { result.push(cidr); }
    }
    result.sort();
    Ok(result)
}

pub(crate) fn saved() -> Result<Option<Vec<String>>, String> {
    let key = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(REGISTRY);
    let value = key.and_then(|key| key.get_value::<String, _>(VALUE));
    match value {
        Ok(text) => networks(&text.split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect::<Vec<_>>()).map(Some),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Не удалось прочитать доверенные подсети Windows: {error}")),
    }
}

pub(crate) fn powershell() -> Result<PathBuf, String> {
    let mut buffer = [0u16; 260];
    let size = unsafe { windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if size == 0 || size >= buffer.len() { return Err("Не удалось определить системный каталог Windows.".into()); }
    Ok(PathBuf::from(String::from_utf16_lossy(&buffer[..size])).join(r"WindowsPowerShell\v1.0\powershell.exe"))
}

pub(crate) fn encoded_script(desktop: &Path, values: &[String], seed: bool) -> Result<String, String> {
    let values = networks(values)?.join(",");
    let exe = desktop.to_string_lossy();
    let exe = exe.trim_start_matches(r"\\?\").replace('\'', "''");
    let mode = if seed { "$true" } else { "$false" };
    let script = format!("$atlasExe='{exe}'\n$atlasCidrs='{values}'\n$atlasSeed={mode}\n{}", include_str!("lan_trust.ps1"));
    Ok(base64::engine::general_purpose::STANDARD.encode(script.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_canonical_networks_fully_inside_private_ipv4_are_accepted() {
        for invalid in ["0.0.0.0/0", "172.16.0.0/11", "192.168.0.0/15", "10.0.0.0/7",
                        "192.168.41.97/24", "127.0.0.0/8", "169.254.0.0/16", "::1/128", "1.1.1.1/32", "Any", "10.0.0.0/33", "x';throw 1"] {
            assert!(networks(&[invalid.into()]).is_err(), "{invalid}");
        }
        let values = ["192.168.42.0/24", "192.168.41.0/24", "192.168.42.0/24"].map(String::from);
        assert_eq!(networks(&values).unwrap(), ["192.168.41.0/24","192.168.42.0/24"]);
        for allowed in ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "192.168.42.111/32"] {
            assert!(networks(&[allowed.into()]).is_ok());
        }
        assert!(networks(&[]).unwrap().is_empty());
        assert!(networks(&vec!["10.0.0.0/8".into();17]).is_err());
    }
}
