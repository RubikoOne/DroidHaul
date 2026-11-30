//! Embeds the icon and version information into the Windows executables.
//! Both binaries get the same resource; Explorer shows it for the CLI too.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon.ico")
        .set("ProductName", "DroidHaul")
        .set("FileDescription", "DroidHaul - Android file transfer over MTP or ADB")
        .set("LegalCopyright", "Copyright (c) 2026 RubikoOne. MIT License.");
    if let Err(e) = res.compile() {
        // Building without the Windows SDK's rc.exe still works, just without an icon.
        println!("cargo:warning=could not embed Windows resources: {e}");
    }
}
