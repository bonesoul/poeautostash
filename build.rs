//! Puts the program's icon into the executable: Explorer shows it, and the tray icon is loaded from there.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // The icon gets the resource id 1, which `tray.rs` asks for.
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .compile()
            .expect("the icon could not be compiled into the program's resources");
    }
}
