fn main() {
    println!("cargo:rerun-if-env-changed=BKPR_GUI_FONTS");
    let fonts = std::env::var_os("BKPR_GUI_FONTS").expect("use nix develop .#mobile");
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths([("fonts".into(), fonts.into())].into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("../ui/mobile.slint", config)
        .expect("compile the shared mobile UI");
}
