//! "Open with FotoSwipe" in Explorer's right-click menu for folders, folder backgrounds and
//! drives. Per-user (HKCU), so no admin rights are needed. Windows 11 lists classic entries
//! under "Show more options".

use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW,
};
use windows::core::{HSTRING, PCWSTR};

const VERB: &str = "FotoSwipe";
const LABEL: &str = "Open with FotoSwipe";
/// (key under Software\Classes, placeholder Explorer substitutes with the folder)
const TARGETS: [(&str, &str); 3] = [("Directory", "%1"), ("Directory\\Background", "%V"), ("Drive", "%1")];

fn exe() -> Option<String> {
    std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned())
}

const BASE: &str = "Software\\Classes";

fn key_path_at(base: &str, target: &str) -> String {
    format!("{base}\\{target}\\shell\\{VERB}")
}

fn command_for(exe: &str, placeholder: &str) -> String {
    format!("\"{exe}\" \"{placeholder}\"")
}

fn read_default(path: &str) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(path), PCWSTR::null(), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len))
    };
    (r == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]))
}

/// Installed, and pointing at this copy of the exe.
pub fn is_installed() -> bool {
    is_installed_at(BASE)
}

fn is_installed_at(base: &str) -> bool {
    let Some(exe) = exe() else { return false };
    TARGETS
        .iter()
        .all(|(t, ph)| read_default(&format!("{}\\command", key_path_at(base, t))).is_some_and(|c| c.eq_ignore_ascii_case(&command_for(&exe, ph))))
}

/// Installed for some (possibly moved) copy of the exe.
pub fn is_registered() -> bool {
    read_default(&format!("{}\\command", key_path_at(BASE, TARGETS[0].0))).is_some()
}

fn set_value(key: HKEY, name: Option<&str>, value: &str) -> Result<(), String> {
    let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
    let name_h = name.map(HSTRING::from);
    let name_p = name_h.as_ref().map_or(PCWSTR::null(), |h| PCWSTR(h.as_ptr()));
    let r = unsafe { RegSetValueExW(key, name_p, None, REG_SZ, Some(bytes)) };
    if r == ERROR_SUCCESS { Ok(()) } else { Err(format!("registry write failed ({})", r.0)) }
}

fn create(path: &str) -> Result<HKEY, String> {
    let mut key = HKEY::default();
    let r = unsafe {
        RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(path), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut key, None)
    };
    if r == ERROR_SUCCESS { Ok(key) } else { Err(format!("registry create failed ({})", r.0)) }
}

pub fn install() -> Result<(), String> {
    install_at(BASE)
}

fn install_at(base: &str) -> Result<(), String> {
    let exe = exe().ok_or("can't find FotoSwipe.exe")?;
    for (target, ph) in TARGETS {
        let verb = create(&key_path_at(base, target))?;
        let r1 = set_value(verb, None, LABEL);
        let r2 = set_value(verb, Some("Icon"), &format!("\"{exe}\",0"));
        unsafe {
            let _ = RegCloseKey(verb);
        }
        r1?;
        r2?;
        let cmd = create(&format!("{}\\command", key_path_at(base, target)))?;
        let r = set_value(cmd, None, &command_for(&exe, ph));
        unsafe {
            let _ = RegCloseKey(cmd);
        }
        r?;
    }
    Ok(())
}

pub fn uninstall() {
    uninstall_at(BASE);
}

fn uninstall_at(base: &str) {
    for (target, _) in TARGETS {
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key_path_at(base, target)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Same code path as the real menu, under a scratch key that Explorer never reads.
    #[test]
    fn install_roundtrip_in_scratch_key() {
        let base = format!("Software\\FotoSwipe-test-{}", std::process::id());
        assert!(!is_installed_at(&base));
        install_at(&base).unwrap();
        assert!(is_installed_at(&base));
        let cmd = read_default(&format!("{}\\command", key_path_at(&base, "Directory\\Background"))).unwrap();
        assert!(cmd.ends_with("\"%V\""), "{cmd}");
        uninstall_at(&base);
        assert!(!is_installed_at(&base));
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(base.as_str()));
        }
    }
}
