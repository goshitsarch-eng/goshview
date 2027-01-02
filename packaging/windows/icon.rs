//! Build script of the two programs: gives them their icon on Windows.

const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#;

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
        // GPUI already embeds a manifest into `goshview-viewer`; embed a
        // PerMonitorV2 manifest into `goshview-host` so display capture and
        // input run in physical pixels rather than DPI-virtualized coordinates.
        if std::env::var("CARGO_PKG_NAME").as_deref() == Ok("goshview-host") {
            resource.set_manifest(MANIFEST);
        }
        if let Err(error) = resource.compile() {
            panic!("cannot add the icon: {error}");
        }
    }
}
