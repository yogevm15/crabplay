//! Puts the icon and the version into the program, and the Windows App
//! Runtime next to it, so that users have nothing to install.

fn main() {
    println!("cargo:rerun-if-changed=crabplay.ico");
    let target = |key: &str| std::env::var(format!("CARGO_CFG_TARGET_{key}")).unwrap_or_default();
    if target("OS") != "windows" {
        return;
    }
    winresource::WindowsResource::new()
        .set_icon("crabplay.ico")
        .set("ProductName", "CrabPlay")
        .set("FileDescription", "CrabPlay")
        .set("LegalCopyright", "Apache-2.0")
        .compile()
        .expect("embed the icon");
    // Its tools run on Windows only; a cross build is good for type checking.
    if target("ENV") == "msvc" {
        windows_reactor_setup::as_self_contained();
    }
}
