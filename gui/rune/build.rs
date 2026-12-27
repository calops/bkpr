use std::{env, fs, path::PathBuf};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    for (variable, files) in [
        (
            "BKPR_GUI_FONTS",
            &[
                "DejaVuSansMono.ttf",
                "DejaVuSansMono-Bold.ttf",
                "DejaVuSans.ttf",
                "DejaVuSans-Bold.ttf",
            ][..],
        ),
        (
            "BKPR_GUI_TERMINAL_FONTS",
            &[
                "JetBrainsMonoNerdFontMono-Regular.ttf",
                "JetBrainsMonoNerdFontMono-Bold.ttf",
            ][..],
        ),
    ] {
        println!("cargo:rerun-if-env-changed={variable}");
        let directory = PathBuf::from(
            env::var_os(variable)
                .unwrap_or_else(|| panic!("{variable} is unset; use nix develop .#mobile-rune")),
        );
        for file in files {
            let source = directory.join(file);
            println!("cargo:rerun-if-changed={}", source.display());
            let bytes = fs::read(&source)
                .unwrap_or_else(|error| panic!("reading {}: {error}", source.display()));
            fs::write(out.join(file), bytes).expect("writing font into OUT_DIR");
        }
    }
    // Rune draws a shape without a fill in black instead of the element's colour.
    let source = PathBuf::from("../../crates/bkpr-client/assets/bee.svg");
    println!("cargo:rerun-if-changed={}", source.display());
    let bee = fs::read_to_string(&source).expect("reading bee.svg");
    let tinted = bee.replace(
        r#"mask="url(#bee)""#,
        r#"mask="url(#bee)" fill="currentColor""#,
    );
    assert_ne!(bee, tinted, "bee.svg no longer paints through its mask");
    fs::write(out.join("bee.svg"), tinted).expect("writing bee.svg into OUT_DIR");
}
