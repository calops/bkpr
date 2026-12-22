use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
};

fn slint_path(path: &Path) -> String {
    let mut result = String::from("\"");
    for character in path.to_string_lossy().chars() {
        match character {
            '\\' => result.push_str("\\\\"),
            '"' => result.push_str("\\\""),
            _ => result.push(character),
        }
    }
    result.push('"');
    result
}

fn main() {
    let fonts: HashMap<String, PathBuf> = [
        ("fonts", "BKPR_GUI_FONTS"),
        ("terminal_fonts", "BKPR_GUI_TERMINAL_FONTS"),
    ]
    .map(|(library, variable)| {
        println!("cargo:rerun-if-env-changed={variable}");
        let path = env::var_os(variable)
            .unwrap_or_else(|| panic!("{variable} is unset; use nix develop .#mobile"));
        (library.into(), path.into())
    })
    .into();
    let config = slint_build::CompilerConfiguration::new()
        .with_library_paths(fonts)
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("../ui/mobile.slint", config)
        .expect("compile the shared mobile UI");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        let fonts = env::var_os("BKPR_GUI_FONTS").expect("BKPR_GUI_FONTS is set");
        let terminal_fonts =
            env::var_os("BKPR_GUI_TERMINAL_FONTS").expect("BKPR_GUI_TERMINAL_FONTS is set");
        for (fixture_name, output_name, exports) in [
            (
                "markdown-table-fixture.slint",
                "markdown-table-fixture.rs",
                "MarkdownTableFixture, ChatTableRow, ChatTableCell, ChatTableAlignment",
            ),
            (
                "chat-link-fixture.slint",
                "chat-link-fixture.rs",
                "ChatLinkFixture, ChatPage, ChatRow, ChatBlock, ChatBlockKind, ChatAttachment, ChatPreview, ChannelChoice, ChatIntent, ChatTableRow, ChatTableCell, ChatTableAlignment",
            ),
            (
                "composer-fixture.slint",
                "composer-fixture.rs",
                "ComposerFixture, DraftEdit, DraftFileRow",
            ),
            (
                "usage-fixture.slint",
                "usage-fixture.rs",
                "UsageFixture, Appearance, UsageAccountRow, UsageRequirementRow, UsageWindowRow, UsageLevel, UsageLimitState, UsageBrand",
            ),
            (
                "glass-fixture.slint",
                "glass-fixture.rs",
                "GlassFixture, Appearance",
            ),
        ] {
            let fixture = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
                .join("tests")
                .join(fixture_name);
            let output = PathBuf::from(env::var("OUT_DIR").unwrap()).join(output_name);
            let wrapper = format!(
                "slint::slint! {{\n    #[edition = \"1.19\"]\n    #[library_path(fonts) = {}]\n    #[library_path(terminal_fonts) = {}]\n    export {{ {exports} }} from {};\n}}\n",
                slint_path(Path::new(&fonts)),
                slint_path(Path::new(&terminal_fonts)),
                slint_path(&fixture),
            );
            fs::write(output, wrapper).expect("write the Slint regression wrapper");
        }
    }
}
