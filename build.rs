//! Gives the Windows executables their icon and file details.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") && std::path::Path::new("assets/icon.ico").exists() {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico");
        resource.set("ProductName", "HEIC Converter");
        resource.set("FileDescription", "HEIC Converter");
        // A missing resource compiler should cost the icon, not the build.
        if let Err(e) = resource.compile() {
            println!("cargo:warning=could not embed the icon: {e}");
        }
    }
}
