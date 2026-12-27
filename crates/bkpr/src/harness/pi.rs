//! Launch-local Pi extension, shared MCP bootstrap and native communication guidance.
use super::{Capture, agent, assets, passthrough, run_managed, scrub};
use anyhow::Result;
use bkpr_protocol::HarnessKind;
use std::{
    ffi::OsString,
    fs,
    io::IsTerminal,
    path::{Path, PathBuf},
    process::Command,
};

/// Relative modules shared by installed and managed native extension loading.
pub(super) const EXTENSION_FILES: &[(&str, &[u8])] = &[
    (
        "pi/index.ts",
        include_bytes!("../../../../integration/pi/index.ts"),
    ),
    (
        "shared/native.ts",
        include_bytes!("../../../../integration/shared/native.ts"),
    ),
    (
        "shared/usage.ts",
        include_bytes!("../../../../integration/shared/usage.ts"),
    ),
];

fn interactive_arguments(arguments: &[OsString]) -> bool {
    let mut index = 0;
    while let Some(argument) = arguments.get(index) {
        let Some(argument) = argument.to_str() else {
            return false;
        };
        if argument == "--" {
            return true;
        }
        match argument {
            "--help" | "-h" | "--version" | "-v" | "--print" | "-p" | "--export"
            | "--list-models" | "--no-session" | "--no-mcp" | "--no-extensions" | "-ne" => {
                return false;
            }
            "--mode" => {
                index += 1;
                let mode = arguments.get(index).and_then(|value| value.to_str());
                if mode != Some("text") {
                    return false;
                }
            }
            "--provider"
            | "--model"
            | "--api-key"
            | "--thinking"
            | "--models"
            | "--session"
            | "--session-id"
            | "--session-dir"
            | "--fork"
            | "--name"
            | "-n"
            | "--tools"
            | "-t"
            | "--exclude-tools"
            | "-xt"
            | "--extension"
            | "-e"
            | "--skill"
            | "--prompt-template"
            | "--theme"
            | "--use-theme"
            | "--system-prompt"
            | "--append-system-prompt"
            | "--tui-mode" => {
                index += 1;
                if index >= arguments.len() {
                    return false;
                }
            }
            "--continue"
            | "-c"
            | "--resume"
            | "-r"
            | "--no-builtin-tools"
            | "-nbt"
            | "--no-tools"
            | "-nt"
            | "--no-skills"
            | "-ns"
            | "--no-prompt-templates"
            | "-np"
            | "--no-themes"
            | "--no-context-files"
            | "-nc"
            | "--verbose"
            | "--approve"
            | "-a"
            | "--no-approve"
            | "-na"
            | "--offline" => {}
            value if !value.starts_with('-') => {
                if index == 0
                    && matches!(
                        value,
                        "install"
                            | "remove"
                            | "uninstall"
                            | "update"
                            | "list"
                            | "config"
                            | "auth"
                            | "mcp"
                    )
                {
                    return false;
                }
            }
            _ => return false,
        }
        index += 1;
    }
    true
}

fn write_guide(directory: &Path, widgets: bool) -> Result<PathBuf> {
    let guide = directory.join("bkpr-instructions.md");
    assets::write_private(&guide, agent::managed_instructions(widgets).as_bytes())?;
    Ok(guide)
}

fn append_managed_arguments(
    command: &mut Command,
    extension: Option<&Path>,
    guide: &Path,
    arguments: Vec<OsString>,
) {
    if let Some(extension) = extension {
        command.arg("--extension").arg(extension);
    }
    command
        .arg("--append-system-prompt")
        .arg(guide)
        .args(arguments);
}

/// Launch an interactive Pi TUI with a private native extension and shared MCP.
/// Run supported interactive native launches with scoped capture; preserve native utility modes and exit status.
pub(super) fn launch(executable: PathBuf, arguments: Vec<OsString>) -> Result<i32> {
    if !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
        || !interactive_arguments(&arguments)
    {
        return passthrough(&executable, arguments);
    }
    let installed = super::install::runtime(HarnessKind::Pi, Default::default())?;
    let capture = Capture::begin(HarnessKind::Pi)?;
    let package = assets::private_directory("bkpr-pi-")?;
    let directory = package.path();
    let extension = if installed.is_some() {
        None
    } else {
        fs::create_dir(directory.join("pi"))?;
        fs::create_dir(directory.join("shared"))?;
        let extension = directory.join("pi/index.ts");
        for &(path, bytes) in EXTENSION_FILES {
            assets::write_private(&directory.join(path), bytes)?;
        }
        Some(extension)
    };
    // Pi leaves MCP instructions out of its prompt, so the guide carries the widget hint. Its MCP
    // starts later and must serve the same answer.
    let widgets = agent::widgets_offered(&capture);
    assets::write_launch(&capture, Some(widgets), &directory.join("capture.json"))?;
    let guide = write_guide(directory, widgets)?;
    let mut command = Command::new(executable);
    scrub(&mut command);
    command.env("BKPR_INTEGRATION_FILE", directory.join("capture.json"));
    append_managed_arguments(&mut command, extension.as_deref(), &guide, arguments);
    let result = run_managed(&mut command, &capture);
    drop(package);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_guide_reaches_native_arguments_and_carries_context() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let guide = write_guide(directory.path(), false)?;
        let extension = directory.path().join("extension.ts");
        let mut command = Command::new("pi");
        append_managed_arguments(
            &mut command,
            Some(&extension),
            &guide,
            vec![
                OsString::from("--append-system-prompt"),
                OsString::from("user prompt"),
                OsString::from("--model"),
                OsString::from("fixture"),
            ],
        );
        let arguments: Vec<OsString> = command
            .get_args()
            .map(std::ffi::OsStr::to_os_string)
            .collect();
        assert_eq!(
            &arguments[..6],
            &[
                OsString::from("--extension"),
                extension.into_os_string(),
                OsString::from("--append-system-prompt"),
                guide.clone().into_os_string(),
                OsString::from("--append-system-prompt"),
                OsString::from("user prompt"),
            ]
        );
        assert_eq!(
            &arguments[6..],
            &[OsString::from("--model"), OsString::from("fixture")]
        );
        let supplied = arguments
            .iter()
            .position(|argument| argument == "--append-system-prompt")
            .map(|index| PathBuf::from(arguments[index + 1].clone()))
            .unwrap();
        assert_eq!(supplied, guide);
        let text = std::fs::read_to_string(&supplied)?;
        assert_eq!(text, agent::managed_instructions(false));
        assert_eq!(text.matches(agent::CONTEXT_PREAMBLE).count(), 1);
        assert!(text.contains(agent::INSTRUCTIONS));
        assert!(!text.contains("bkpr://widgets/guide"));

        let capable = tempfile::tempdir()?;
        let capable = std::fs::read_to_string(write_guide(capable.path(), true)?)?;
        let hint = capable.strip_prefix(&text).unwrap();
        assert_eq!(hint.matches("bkpr://widgets/guide").count(), 1);
        Ok(())
    }

    fn interactive(arguments: &[&str]) -> bool {
        interactive_arguments(&arguments.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn utility_protocol_and_disabled_integration_modes_remain_native() {
        for arguments in [
            vec!["--help"],
            vec!["--version"],
            vec!["--print", "prompt"],
            vec!["--mode=json", "prompt"],
            vec!["--mode", "rpc"],
            vec!["--no-session"],
            vec!["--no-mcp"],
            vec!["-ne", "-e", "custom.ts"],
            vec!["--export", "session.jsonl"],
            vec!["mcp", "list"],
            vec!["auth", "login", "provider"],
            vec!["install", "npm:package"],
            vec!["--model"],
            vec!["--unknown-extension-option"],
        ] {
            assert!(!interactive(&arguments), "{arguments:?}");
        }
    }

    #[test]
    fn native_option_values_and_prompt_terminators_do_not_select_another_mode() {
        for arguments in [
            vec!["--", "--print"],
            vec!["--model", "--print"],
            vec!["--append-system-prompt", "--no-mcp"],
            vec!["--mode", "text", "prompt"],
            vec!["--session", "exact-native-id"],
            vec!["--session-id", "custom-session"],
            vec!["--resume"],
            vec!["--fork", "exact-native-id"],
            vec!["--offline", "--no-builtin-tools", "prompt"],
        ] {
            assert!(interactive(&arguments), "{arguments:?}");
        }
    }
}
