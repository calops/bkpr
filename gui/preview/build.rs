use std::{collections::HashMap, env, path::PathBuf};

fn main() {
    let fonts: HashMap<String, PathBuf> = [
        ("fonts", "BKPR_GUI_FONTS"),
        ("terminal-fonts", "BKPR_GUI_TERMINAL_FONTS"),
    ]
    .map(|(library, variable)| {
        println!("cargo:rerun-if-env-changed={variable}");
        let path = env::var_os(variable)
            .unwrap_or_else(|| panic!("{variable} is unset; use nix develop .#mobile"));
        (library.into(), path.into())
    })
    .into();
    let config = || {
        slint_build::CompilerConfiguration::new()
            .with_library_paths(fonts.clone())
            .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles)
    };
    slint_build::compile_with_config("../ui/mobile.slint", config())
        .expect("compile the shared mobile UI");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        let input = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
            .join("tests/markdown-table-fixture.slint");
        let output =
            PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("markdown-table-fixture.rs");
        for dependency in slint_build::compile_with_output_path(&input, &output, config())
            .expect("compile the Markdown table regression fixture")
        {
            println!("cargo:rerun-if-changed={}", dependency.display());
        }
        println!("cargo:rerun-if-changed={}", input.display());
    }
}
