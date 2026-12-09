fn main() {
    println!("cargo:rerun-if-changed=resources/app.rc");
    println!("cargo:rerun-if-changed=resources/app.manifest");
    println!("cargo:rerun-if-changed=resources/AppIcon.ico");
    println!("cargo:rerun-if-env-changed=RAM_SKIP_RESOURCES");
    // Icon and application manifest for the Windows EXE. Skipped for cross-target type checks.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") && std::env::var_os("RAM_SKIP_RESOURCES").is_none() {
        embed_resource::compile("resources/app.rc", embed_resource::NONE).manifest_required().unwrap();
    }
}
