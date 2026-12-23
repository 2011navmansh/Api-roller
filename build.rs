fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_resource::compile("assets/icon.ico", embed_resource::NONE)
            .manifest_optional()
            .unwrap();
    }
}
