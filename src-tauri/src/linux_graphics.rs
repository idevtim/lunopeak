//! Linux: decide whether to disable WebKitGTK's DMABUF renderer.
//!
//! Up to 2.6.2 the `.desktop` entry forced `WEBKIT_DISABLE_DMABUF_RENDERER=1`
//! for everyone (v1.3.1): on NVIDIA's proprietary driver the DMABUF path left
//! the window transparent. WebKitGTK 2.54 inverted that: with the variable set,
//! only regions that repaint ever show (issue #10, AMD on Plasma Wayland). So
//! it's now set here, at startup, only where it still helps: the NVIDIA driver
//! is loaded and the WebKitGTK we linked is older than 2.54. A value the user
//! exported (including `0`) is always left alone, and launches that don't go
//! through the `.desktop` file (AppImage, terminal) get the same decision.

const VAR: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";

/// Must run before GTK/WebKit initialize and before any thread starts (it
/// writes the process environment). Returns a line for the log, which isn't
/// up yet.
pub fn configure() -> String {
    if let Some(v) = std::env::var_os(VAR) {
        return format!("{VAR}={} set by the user, left as is", v.to_string_lossy());
    }
    // Safe to call before gtk_init: they return the loaded library's version.
    let (major, minor) = unsafe {
        (
            webkit2gtk_sys::webkit_get_major_version(),
            webkit2gtk_sys::webkit_get_minor_version(),
        )
    };
    let nvidia = std::path::Path::new("/proc/driver/nvidia/version").exists();
    if disable_dmabuf(nvidia, major, minor) {
        std::env::set_var(VAR, "1");
        format!("WebKitGTK {major}.{minor} on NVIDIA: set {VAR}=1")
    } else {
        format!("WebKitGTK {major}.{minor}, nvidia={nvidia}: DMABUF renderer left on")
    }
}

fn disable_dmabuf(nvidia: bool, major: u32, minor: u32) -> bool {
    nvidia && (major, minor) < (2, 54)
}

#[cfg(test)]
mod tests {
    use super::disable_dmabuf;

    #[test]
    fn only_nvidia_below_2_54() {
        assert!(disable_dmabuf(true, 2, 52));
        assert!(disable_dmabuf(true, 2, 44));
        assert!(!disable_dmabuf(true, 2, 54));
        assert!(!disable_dmabuf(true, 2, 56));
        assert!(!disable_dmabuf(true, 3, 0));
        assert!(!disable_dmabuf(false, 2, 52));
        assert!(!disable_dmabuf(false, 2, 54));
    }
}
