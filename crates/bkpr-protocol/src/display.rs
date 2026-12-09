//! Input and geometry for a Bkpr-owned display access session.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

/// Exact display identity in the owning session runtime.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DisplayTarget {
    /// Session opening that published this source; not the durable session ID.
    pub session_instance_id: String,
    /// Graphical pane to which the source belongs.
    pub pane_id: String,
    /// Backend-assigned source identity, never an address.
    pub source_id: String,
    /// Exact nonzero generation of that source.
    pub source_generation: u64,
}

impl DisplayTarget {
    /// Rejects missing or oversized identities and missing generations.
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.session_instance_id)?;
        validate_id(&self.pane_id)?;
        validate_id(&self.source_id)?;
        ensure!(
            self.source_generation != 0,
            "missing display source generation"
        );
        Ok(())
    }
}

pub(crate) fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control),
        "invalid display identity"
    );
    Ok(())
}

/// One live agent binding selected by the user or authenticated at launch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DisplayAgent {
    /// Exact authenticated launch, never a display label.
    pub launch_id: String,
    /// Nonzero native binding generation within the launch.
    pub binding_generation: u64,
}

impl DisplayAgent {
    /// Rejects invalid selectors; does not establish that the binding is live.
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.launch_id)?;
        ensure!(
            self.binding_generation != 0,
            "missing display agent binding"
        );
        Ok(())
    }
}

/// Public identity of the current controller, not an input capability.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DisplayController {
    /// An exact registered user attachment.
    Attachment {
        /// Backend-assigned attachment ID, not its secret token.
        client_id: String,
    },
    /// An exact launch and binding.
    Agent {
        /// Binding holding the controller lease.
        agent: DisplayAgent,
    },
}

/// Control state for an exact live source, independent of observer streams.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DisplayControl {
    /// Nonzero fence replaced on each controller change, including revocation.
    pub revision: u64,
    /// Sole current controller, if any.
    pub holder: Option<DisplayController>,
    /// Geometry fence of the managed input path; absent for observation-only sources.
    pub geometry: Option<DisplayGeometry>,
}

/// A typed request to the owning session, made by an authenticated principal.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayRequest {
    /// Target supplied by the owning session's graphical pane projection.
    pub target: DisplayTarget,
    /// Requested action; the caller identity comes only from the envelope.
    pub action: DisplayAction,
}

/// Display operations, with control mutations separate from observation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum DisplayAction {
    /// Opens a shared read-only RFB stream on this native connection. Close it to detach.
    Open {},
    /// Reads the current control fence without opening an observation stream.
    /// An agent inspects without starting or recovering input; geometry is absent
    /// when the managed input fence is unavailable. A user attachment may
    /// initialize the managed input connection and report errors from that path.
    Inspect {},
    /// Grants an authenticated user-selected agent the only controller lease.
    Grant {
        /// Fence observed by the user when making the grant.
        expected_revision: u64,
        /// Exact live recipient in the source's workspace.
        agent: DisplayAgent,
    },
    /// Revokes the observed controller and releases its held keys and buttons.
    Revoke {
        /// Fence observed by the user when making the decision.
        expected_revision: u64,
    },
    /// Replaces the observed controller with the requesting user attachment.
    Takeover {
        /// Fence observed by the user when making the decision.
        expected_revision: u64,
    },
    /// Acquires control for the registered writable attachment's deliberate focus.
    Focus {
        /// Exact submitted geometry, required when this focus carries an input event.
        geometry: Option<DisplayGeometry>,
        /// First event of the new gesture, applied under the acquired lease.
        input: Option<DisplayInput>,
    },
    /// Acquires attachment control and writes a modifier prefix plus the first
    /// real gesture under the same controller and geometry fence.
    ModifiedFocus {
        /// Exact geometry of the submitted image used for this gesture.
        geometry: DisplayGeometry,
        /// Nonempty native left/right modifier mask.
        modifiers: DisplayModifiers,
        /// Initial key press or one new pointer button press.
        input: DisplayInput,
    },
    /// Writes one event on the controller's ordered input path.
    Input {
        /// Exact controller revision currently held by the caller.
        control_revision: u64,
        /// Geometry of the image against which the event was formed.
        geometry: DisplayGeometry,
        /// Event in source coordinates, never raw RFB bytes.
        input: DisplayInput,
    },
    /// Releases keys/buttons held by the caller without relinquishing control.
    Release {
        /// Exact controller revision currently held by the caller.
        control_revision: u64,
    },
}

impl DisplayRequest {
    /// Validates identities, fences and input syntax before dispatch.
    pub fn validate(&self) -> Result<()> {
        self.target.validate()?;
        let revision = match &self.action {
            DisplayAction::Open {} | DisplayAction::Inspect {} => return Ok(()),
            DisplayAction::Focus { geometry, input } => {
                if let Some(geometry) = geometry {
                    geometry.validate()?;
                }
                if let Some(input) = input {
                    input
                        .validate(geometry.context("focusing input requires display geometry")?)?;
                }
                return Ok(());
            }
            DisplayAction::ModifiedFocus {
                geometry,
                modifiers,
                input,
            } => {
                ensure!(modifiers.bits() != 0, "modified focus requires modifiers");
                ensure!(
                    match *input {
                        DisplayInput::Key { keysym, down: true } => {
                            !DisplayModifiers::KEYSYMS.contains(&keysym)
                        }
                        DisplayInput::Pointer { buttons, .. } => {
                            buttons.count_ones() == 1 && buttons & 0x80 == 0
                        }
                        _ => false,
                    },
                    "modified focus requires a first press"
                );
                return input.validate(*geometry);
            }
            DisplayAction::Grant {
                expected_revision,
                agent,
            } => {
                agent.validate()?;
                *expected_revision
            }
            DisplayAction::Revoke { expected_revision }
            | DisplayAction::Takeover { expected_revision } => *expected_revision,
            DisplayAction::Input {
                control_revision,
                geometry,
                input,
            } => {
                input.validate(*geometry)?;
                *control_revision
            }
            DisplayAction::Release { control_revision } => *control_revision,
        };
        ensure!(revision != 0, "missing display control revision");
        Ok(())
    }
}

/// Typed result of a display request; errors are native request failures.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum DisplayResponse {
    /// RFB bytes follow the native admission receipt.
    Opened {
        /// A fence sampled before opening this stream. It may stamp only the
        /// initial geometry and must be discarded on any observed resize.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        geometry: Option<DisplayGeometry>,
    },
    /// Observed or newly committed controller state.
    Control {
        /// Current controller and fence.
        control: DisplayControl,
    },
    /// The ordered input path accepted the event or completed the release.
    /// Redundant releases may require no source write. This is not a native
    /// application or displayed-frame acknowledgement.
    Applied {},
}

/// The exact source geometry used to interpret input or an observed image.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DisplayGeometry {
    /// A runtime-local revision, replaced on each observed resize, including an A–B–A resize.
    pub revision: u64,
    /// Pixel width of the source, not the viewer rectangle.
    pub width: u16,
    /// Pixel height of the source, not the viewer rectangle.
    pub height: u16,
}

impl DisplayGeometry {
    /// Rejects uninitialized revisions and empty source dimensions.
    pub fn validate(self) -> Result<()> {
        ensure!(self.revision != 0, "display geometry revision is missing");
        ensure!(
            self.width != 0 && self.height != 0,
            "empty display geometry"
        );
        Ok(())
    }
}

/// Native modifier prefix. Bits 0–7 are left/right Shift, Control, Alt and
/// Super, in that order. No other key or release can appear in the prefix.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DisplayModifiers(u8);

impl DisplayModifiers {
    /// X11 keysyms in wire-bit order.
    pub const KEYSYMS: [u32; 8] = [
        0xffe1, 0xffe2, 0xffe3, 0xffe4, 0xffe9, 0xffea, 0xffeb, 0xffec,
    ];

    /// Create a prefix from the exact left/right modifier bits.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Return the compact wire representation.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Iterate the requested key presses in wire-bit order.
    pub fn presses(self) -> impl Iterator<Item = DisplayInput> {
        Self::KEYSYMS
            .into_iter()
            .enumerate()
            .filter(move |(bit, _)| self.0 & (1 << bit) != 0)
            .map(|(_, keysym)| DisplayInput::Key { keysym, down: true })
    }
}

/// One ordered input event in source pixels or X11 keysym space.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum DisplayInput {
    /// Changes the state of one key. Repeated presses are allowed.
    Key {
        /// X11 keysym, not a physical keycode or terminal escape.
        keysym: u32,
        /// `true` for press; `false` for release.
        down: bool,
    },
    /// Moves the pointer and replaces all eight standard RFB button states.
    Pointer {
        /// Horizontal pixel coordinate, measured from the source's left edge.
        x: u16,
        /// Vertical pixel coordinate, measured from the source's top edge.
        y: u16,
        /// Button bit mask: bit zero is button one; zero releases all buttons.
        buttons: u8,
    },
}

impl DisplayInput {
    /// Rejects invalid keysyms or pointer coordinates outside the supplied geometry.
    /// The caller still has to verify that this is the current geometry revision.
    pub fn validate(self, geometry: DisplayGeometry) -> Result<()> {
        geometry.validate()?;
        match self {
            Self::Key { keysym, .. } => {
                ensure!((1..=0x1fff_ffff).contains(&keysym), "invalid X11 keysym")
            }
            Self::Pointer { x, y, .. } => ensure!(
                x < geometry.width && y < geometry.height,
                "pointer is outside the source pixels"
            ),
        }
        Ok(())
    }
}
