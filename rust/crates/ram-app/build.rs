fn main() {
    println!("cargo:rerun-if-changed=resources/app.rc");
    println!("cargo:rerun-if-changed=resources/AppIcon.ico");
    println!("cargo:rerun-if-env-changed=RAM_SKIP_RESOURCES");
    // App icon for the Windows EXE (gpui embeds the application manifest). Skipped for type checks.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") && std::env::var_os("RAM_SKIP_RESOURCES").is_none() {
        embed_resource::compile("resources/app.rc", embed_resource::NONE).manifest_optional().unwrap();
    }
}
