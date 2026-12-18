fn main() {
    println!("cargo::rustc-check-cfg=cfg(desktop_os)");
    println!("cargo::rustc-check-cfg=cfg(mobile_os)");
    match std::env::var("CARGO_CFG_TARGET_OS")
        .unwrap_or_default()
        .as_str()
    {
        "linux" | "macos" | "windows" => println!("cargo:rustc-cfg=desktop_os"),
        "android" | "ios" => println!("cargo:rustc-cfg=mobile_os"),
        _ => {}
    }
}
