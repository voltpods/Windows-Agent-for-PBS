//! Embed the app icon and version information into the executable.

#[path = "../crates/common/src/icon.rs"]
#[allow(dead_code)]
mod icon;

fn main() {
    println!("cargo:rerun-if-changed=../crates/common/src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("app.ico");
    std::fs::write(&out, icon::ico(icon::BRAND_RGB, &[16, 24, 32, 48, 64, 256])).unwrap();

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon(out.to_str().unwrap())
            .set("ProductName", "PBS Agent")
            .set("FileDescription", "PBS Agent backup service")
            .set("LegalCopyright", "AGPL-3.0-or-later");
        res.compile().expect("embedding Windows resources failed (rc.exe from the Windows SDK is required)");
    }
}
