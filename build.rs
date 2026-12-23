fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set");
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
        let ico_path = std::path::Path::new(&manifest_dir)
            .join("assets")
            .join("icon.ico")
            .to_string_lossy()
            .replace('\\', "\\\\");
        let rc_path = std::path::Path::new(&out_dir).join("api_roller_icon.rc");
        std::fs::write(&rc_path, format!("1 ICON \"{ico_path}\"\n")).expect("write icon rc");
        embed_resource::compile(&rc_path, embed_resource::NONE).manifest_required().unwrap();
    }
}
