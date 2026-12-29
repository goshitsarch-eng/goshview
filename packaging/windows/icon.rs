//! Build script of the two programs: gives them their icon on Windows.

fn main() {
    let icon = "../../packaging/icon/goshview.ico";
    println!("cargo::rerun-if-changed={icon}");
    // The resource compiler comes with the Windows SDK, so a check of the
    // Windows code from another system goes without it.
    let for_windows = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows");
    if for_windows && cfg!(windows) {
        let mut resource = winresource::WindowsResource::new();
        // Resource 1, which GPUI also shows on the window.
        resource
            .set_icon(icon)
            .set("ProductName", "goshview")
            .set("FileDescription", "goshview");
        if let Err(error) = resource.compile() {
            panic!("cannot add the icon: {error}");
        }
    }
}
