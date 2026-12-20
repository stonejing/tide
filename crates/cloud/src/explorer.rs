//! Open File Explorer windows.
//!
//! Explorer decides whether a folder gets its Status column when a window
//! opens it: one already showing a folder that just became a sync root has
//! none until it is refreshed.

use std::path::{Path, PathBuf};

use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, IDispatch,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{Folder2, IShellFolderViewDual, IShellWindows, IWebBrowser2, ShellWindows};
use windows::core::Interface;

use crate::plain;

/// Refreshes the windows (and tabs) showing `folder` or a folder in it, in
/// the background: a busy Explorer holds nothing up.
pub fn refresh(folder: &Path) {
    let folder = plain(folder);
    std::thread::spawn(move || unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
            return;
        }
        if let Err(e) = refresh_windows(&folder) {
            tracing::debug!("refreshing Explorer: {e}");
        }
        CoUninitialize();
    });
}

unsafe fn refresh_windows(folder: &Path) -> windows::core::Result<()> {
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
        for i in 0..windows.Count()? {
            // Windows close, and some show no folder: pass those over.
            let Ok(window) = windows.Item(&VARIANT::from(i)) else { continue };
            if shown(&window).is_ok_and(|p| within(&p, folder)) {
                let _ = window.cast::<IWebBrowser2>().and_then(|w| w.Refresh());
            }
        }
        Ok(())
    }
}

/// The folder a window shows.
unsafe fn shown(window: &IDispatch) -> windows::core::Result<PathBuf> {
    unsafe {
        let view: IShellFolderViewDual = window.cast::<IWebBrowser2>()?.Document()?.cast()?;
        let path = view.Folder()?.cast::<Folder2>()?.Self_()?.Path()?;
        Ok(PathBuf::from(path.to_string()))
    }
}

/// Is `path` `folder` or in it, as Windows compares paths?
fn within(path: &Path, folder: &Path) -> bool {
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    lower(path).starts_with(lower(folder))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_in_the_folder_only() {
        let folder = Path::new(r"D:\Movies");
        assert!(within(Path::new(r"d:\movies"), folder));
        assert!(within(Path::new(r"D:\Movies\a\b"), folder));
        assert!(!within(Path::new(r"D:\Movies 2"), folder));
        assert!(!within(Path::new(r"D:\"), folder));
        assert!(!within(Path::new("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"), folder));
    }
}
