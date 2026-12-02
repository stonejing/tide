//! Navigation pane entries.
//!
//! Registering a sync root makes Windows add the folder to File Explorer's
//! navigation pane by itself (next to OneDrive). Earlier versions of Tide
//! also added an entry of their own, which then showed twice; [`cleanup`]
//! removes those.

use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};

const CLASSES: &str = r"Software\Classes\CLSID";
const NAMESPACE: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace";
const HIDE_ON_DESKTOP: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons\NewStartPanel";
/// Marked the per-folder entries of earlier versions.
const MARKER: &str = "TideFolder";
/// The single entry of the first version.
const LEGACY: &str = "{6C3B7E2A-9F41-4D8B-A5E2-1B7C0D9E4F12}";

/// Removes the entries earlier versions of Tide added themselves.
pub fn cleanup() {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(ns) = hkcu.open_subkey_with_flags(NAMESPACE, KEY_READ) else { return };
    let ids: Vec<String> = ns.enum_keys().flatten().collect();
    let mut changed = false;
    for id in ids {
        let ours = id.eq_ignore_ascii_case(LEGACY)
            || hkcu
                .open_subkey(format!(r"{CLASSES}\{id}"))
                .and_then(|k| k.get_value::<u32, _>(MARKER))
                .is_ok();
        if ours {
            let _ = hkcu.delete_subkey_all(format!(r"{NAMESPACE}\{id}"));
            let _ = hkcu.delete_subkey_all(format!(r"{CLASSES}\{id}"));
            if let Ok(k) = hkcu.open_subkey_with_flags(HIDE_ON_DESKTOP, KEY_SET_VALUE) {
                let _ = k.delete_value(&id);
            }
            changed = true;
        }
    }
    if changed {
        use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
}
