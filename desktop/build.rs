//! Embeds the app icon in the Windows executable (taskbar, Alt+Tab, tray,
//! and the sync root's icon in File Explorer).

fn main() {
    println!("cargo:rerun-if-changed=assets/tide.ico");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/tide.ico");
        res.set("FileDescription", "Tide");
        res.set("ProductName", "Tide");
        if let Err(e) = res.compile() {
            println!("cargo:warning=could not embed the icon: {e}");
        }
    }
}
