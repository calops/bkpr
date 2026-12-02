fn main() {
    let fonts = [
        ("fonts", "BKPR_GUI_FONTS"),
        ("terminal-fonts", "BKPR_GUI_TERMINAL_FONTS"),
    ]
    .map(|(library, variable)| {
        println!("cargo:rerun-if-env-changed={variable}");
        let path = std::env::var_os(variable)
            .unwrap_or_else(|| panic!("{variable} is unset; use nix develop .#mobile"));
        (library.into(), path.into())
    });
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths(fonts.into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("../ui/mobile.slint", config)
        .expect("compile the shared mobile UI");
}
