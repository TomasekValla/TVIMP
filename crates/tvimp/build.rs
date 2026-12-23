//! Compiles the Slint UI (in a thread with a big stack: the Slint compiler recurses deeply and Windows gives the
//! main thread only 1 MB) and sets the Windows exe icon and version details.

fn main() {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| slint_build::compile("ui/app.slint").expect("failed to compile the Slint UI"))
        .expect("spawn the Slint compiler")
        .join()
        .expect("the Slint compiler failed");

    // the target, not the host: a check for Linux on a Windows machine has no use for them
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        if std::path::Path::new("../../assets/app.ico").exists() {
            res.set_icon("../../assets/app.ico");
        }
        res.set("ProductName", "TVIMP");
        res.set("FileDescription", "TVIMP");
        res.set("LegalCopyright", "Tomas Valla, GPL-3.0-or-later");
        res.compile().expect("compile the Windows resources");
    }
    println!("cargo:rerun-if-changed=../../assets/app.ico");
    println!("cargo:rerun-if-changed=build.rs");
}
