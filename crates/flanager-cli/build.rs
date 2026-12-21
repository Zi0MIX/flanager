//! Windows resources: version information (shown by Explorer and compared by
//! Windows Installer), the icon, and the application manifest.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/flanager.ico");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        windows();
    }
}

#[cfg(windows)]
fn windows() {
    let gui = std::env::var("CARGO_FEATURE_GUI").is_ok();
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/flanager.ico")
        .set("ProductName", "flanager")
        .set(
            "FileDescription",
            if gui { "flanager" } else { "flanager agent" },
        )
        .set("LegalCopyright", "AGPL-3.0-only");
    if gui {
        // Opened from the Start menu, a console program gets a console
        // window. "detached" (Windows 11 24H2 and newer) prevents that and
        // still uses the terminal when started from one.
        res.set_manifest(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security><requestedPrivileges>
      <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
    </requestedPrivileges></security>
  </trustInfo>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <consoleAllocationPolicy xmlns="http://schemas.microsoft.com/SMI/2024/WindowsSettings">detached</consoleAllocationPolicy>
    </windowsSettings>
  </application>
</assembly>
"#,
        );
    }
    res.compile().expect("compile Windows resources");
}
