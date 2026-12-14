//! Bkpr-specific terminal identities for harnesses and usage providers.
use bkpr_protocol::{ColorSource, HarnessKind};
use bkpr_tui_framework::{Role, metric_card::Icon};

fn icon(glyph: &'static str, role: Role) -> Icon<'static> {
    Icon {
        glyph,
        role,
        color: None,
    }
}

/// Default glyph and palette role for a recognized harness.
pub(crate) fn harness(kind: HarnessKind) -> Icon<'static> {
    let (glyph, role) = match kind {
        HarnessKind::Omp => ("\u{f03ff}", Role::Secondary),
        HarnessKind::Pi => ("\u{f03ff}", Role::Accent),
        HarnessKind::Claude => ("\u{ec82}", Role::Warning),
        HarnessKind::Codex => ("\u{ec81}", Role::Success),
        HarnessKind::Opencode => ("\u{f0174}", Role::Accent),
        HarnessKind::Agy => ("\u{f0463}", Role::Info),
        HarnessKind::Cursor => ("\u{f01bf}", Role::Base),
        HarnessKind::Copilot => ("\u{ec1e}", Role::BrightAccent),
        HarnessKind::Aider => ("\u{f03eb}", Role::Success),
        HarnessKind::Cline => ("\u{f06a9}", Role::BrightInfo),
        HarnessKind::Goose => ("\u{f01e5}", Role::Warning),
    };
    icon(glyph, role)
}

/// Display name and icon for a native usage provider; unfamiliar IDs retain a generic icon.
pub(crate) fn provider<'a>(id: &str, name: &'a str) -> (&'a str, Icon<'static>) {
    let brand = match id {
        "anthropic" => Icon {
            color: Some(ColorSource::Rgb([217, 119, 87])),
            ..harness(HarnessKind::Claude)
        },
        "openai" | "openai-codex" => harness(HarnessKind::Codex),
        "google" | "google-gemini-cli" | "google-antigravity" => icon("\u{f1a0}", Role::Info),
        "github-copilot" | "github" => harness(HarnessKind::Copilot),
        "opencode" | "opencode-go" => harness(HarnessKind::Opencode),
        "amazon-bedrock" | "amazon" => icon("\u{f270}", Role::Accent),
        "azure" | "azure-openai" => icon("\u{ebd8}", Role::Accent),
        _ => icon("◇", Role::Accent),
    };
    let label = match (id, name) {
        ("opencode-go", "opencode-go") => "OpenCode Go",
        _ => name,
    };
    (label, brand)
}
