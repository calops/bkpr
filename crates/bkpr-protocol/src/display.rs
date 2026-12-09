//! Input and geometry for a Bkpr-owned display access session.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

/// Maximum framebuffer axis for a managed display, including at launch.
pub const MANAGED_DISPLAY_MAX_AXIS: u16 = 4096;
const VIEWPORT_ACTIVATE: u16 = 1 << 15;

/// Encoded content-rectangle size on an admitted viewport-only stream.
///
/// The stream carries consecutive packets with no input or clipboard capability.
/// Closing it withdraws the view; it does not change the last size on its own.
pub type DisplayViewportPacket = [u8; 12];

/// Encode a desired content rectangle and whether a deliberate action reclaimed sizing.
pub fn encode_viewport(size: crate::Size, activate: bool) -> DisplayViewportPacket {
    let mut packet = [0; 12];
    let columns = size.cols | if activate { VIEWPORT_ACTIVATE } else { 0 };
    packet[..2].copy_from_slice(&columns.to_be_bytes());
    packet[2..4].copy_from_slice(&size.rows.to_be_bytes());
    packet[4..8].copy_from_slice(&size.cell_width.to_be_bytes());
    packet[8..].copy_from_slice(&size.cell_height.to_be_bytes());
    packet
}

/// Decode and validate one content rectangle and its sizing activation flag.
pub fn decode_viewport(bytes: DisplayViewportPacket) -> Result<(crate::Size, bool)> {
    let columns = u16::from_be_bytes([bytes[0], bytes[1]]);
    let size = crate::Size {
        cols: columns & !VIEWPORT_ACTIVATE,
        rows: u16::from_be_bytes([bytes[2], bytes[3]]),
        cell_width: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        cell_height: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
    };
    viewport_pixels(size)?;
    Ok((size, columns & VIEWPORT_ACTIVATE != 0))
}

/// Return the exact managed framebuffer extent, or reject an unsupported rectangle.
pub fn viewport_pixels(size: crate::Size) -> Result<(u16, u16)> {
    crate::valid_size(size)?;
    let (width, height) = size
        .pixel_extent()
        .context("viewport dimensions overflow")?;
    let limit = 32..=u32::from(MANAGED_DISPLAY_MAX_AXIS);
    ensure!(
        limit.contains(&width) && limit.contains(&height),
        "managed viewport is outside framebuffer limits"
    );
    Ok((width as u16, height as u16))
}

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

/// Prefix reserved for observer-capacity `RequestFailure::Busy` target IDs.
///
/// The suffix is the exact display source ID. This refusal precedes opening the source.
pub const OBSERVER_RESERVATION_PREFIX: &str = "display-observer:";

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
    /// Full observer capacity can return a source-scoped Busy receipt before opening it.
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
        /// A wheel notch must start with no held buttons.
        input: Option<DisplayInput>,
    },
    /// Acquires attachment control and writes a modifier prefix plus the first
    /// real gesture under the same controller and geometry fence.
    ModifiedFocus {
        /// Exact geometry of the submitted image used for this gesture.
        geometry: DisplayGeometry,
        /// Nonempty native left/right modifier mask.
        modifiers: DisplayModifiers,
        /// Initial key press, new pointer button press, or wheel notch with no held buttons.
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
    /// Opens a sizing-only stream for a visible foreground user attachment.
    Viewport {},
}

impl DisplayRequest {
    /// Validates identities, fences and input syntax before dispatch.
    pub fn validate(&self) -> Result<()> {
        self.target.validate()?;
        let revision = match &self.action {
            DisplayAction::Open {} | DisplayAction::Inspect {} | DisplayAction::Viewport {} => {
                return Ok(());
            }
            DisplayAction::Focus { geometry, input } => {
                if let Some(geometry) = geometry {
                    geometry.validate()?;
                }
                if let Some(input) = input {
                    input
                        .validate(geometry.context("focusing input requires display geometry")?)?;
                    ensure!(
                        !matches!(input, DisplayInput::Wheel { buttons, .. } if *buttons != 0),
                        "focusing wheel notch cannot carry held buttons"
                    );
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
                        DisplayInput::Wheel { buttons: 0, .. } => true,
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
        /// The owner supports a single ordered wheel-notch request.
        #[serde(default)]
        supports_wheel_notch: bool,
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
    /// Sizing-only stream admitted; changes are asynchronous, not presentation receipts.
    ViewportOpened {},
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

/// Direction of one graphical wheel notch.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DisplayWheelDirection {
    /// Vertical scroll up.
    Up,
    /// Vertical scroll down.
    Down,
    /// Horizontal scroll left.
    Left,
    /// Horizontal scroll right.
    Right,
}

impl DisplayWheelDirection {
    /// The momentary RFB button used to encode this direction.
    pub const fn button_mask(self) -> u8 {
        match self {
            Self::Up => 8,
            Self::Down => 16,
            Self::Left => 32,
            Self::Right => 64,
        }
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
    /// Presses and releases one wheel button as one ordered operation.
    Wheel {
        /// Horizontal source pixel coordinate.
        x: u16,
        /// Vertical source pixel coordinate.
        y: u16,
        /// Button to pulse, without changing any other button.
        direction: DisplayWheelDirection,
        /// Expected currently held buttons, excluding the pulsed button.
        buttons: u8,
    },
}

impl DisplayInput {
    /// Rejects invalid keysyms or pointer coordinates outside the supplied geometry.
    /// The caller still has to verify that this is the current geometry revision.
    pub fn validate(self, geometry: DisplayGeometry) -> Result<()> {
        geometry.validate()?;
        let (x, y) = match self {
            Self::Key { keysym, .. } => {
                ensure!((1..=0x1fff_ffff).contains(&keysym), "invalid X11 keysym");
                return Ok(());
            }
            Self::Pointer { x, y, .. } => (x, y),
            Self::Wheel {
                x,
                y,
                direction,
                buttons,
            } => {
                ensure!(
                    buttons & direction.button_mask() == 0,
                    "wheel button is already pressed"
                );
                (x, y)
            }
        };
        ensure!(
            x < geometry.width && y < geometry.height,
            "pointer is outside the source pixels"
        );
        Ok(())
    }
}
