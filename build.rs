//! Windows executable resources.
//!
//! The window icon is uploaded at run time from the PNG in `assets/icon/`
//! (see `main.rs`), but Explorer, a taskbar pin and a shortcut look at the
//! icon resource in the PE file. Without this resource a Windows build shows
//! the generic executable icon even though the running window has the right
//! one.
//!
//! `winresource` is a Windows-only build dependency, so this block is skipped
//! on macOS and Linux, where the icon comes from the bundle or the window
//! manager.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon/siliconboard.ico");

    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon/siliconboard.ico");
        resource.set("ProductName", "SiliconBoard");
        resource.set("FileDescription", "SiliconBoard - UCI chess GUI");
        resource.set("OriginalFilename", "siliconboard.exe");
        resource.set("LegalCopyright", "SiliconBoard Contributors");
        resource
            .compile()
            .expect("failed to compile the Windows icon resource");
    }
}
