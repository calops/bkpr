//! A headless RFB viewer over an already connected, caller-authorized stream.

mod frame;

pub use frame::{Frame, Rect, Size};
pub use vnc::TightPrefix;

use frame::{Damage, Framebuffer};
use tokio::io::{AsyncRead, AsyncWrite};
use vnc::{PixelFormat, VncClient, VncConnector, VncEncoding, VncEvent, X11Event};

/// A failed connection, update, or input submission.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Negotiation, transport or decoding failed. The detail is not an authenticated peer identity.
    #[error("RFB: {0}")]
    Protocol(String),
    /// The connection has closed. Input and updates require a new connection.
    #[error("RFB connection closed")]
    Disconnected,
    /// Pointer coordinates were outside the last committed source size.
    #[error("pointer is outside the desktop")]
    PointerOutsideDesktop,
    /// An overlapping observation encountered DesktopSize. Open a new stream for a full baseline.
    #[error("RFB desktop changed; a new observation is required")]
    RebaselineRequired,
}

impl From<vnc::VncError> for Error {
    fn from(error: vnc::VncError) -> Self {
        match error {
            vnc::VncError::ClientNotRunning => Self::Disconnected,
            error => Self::Protocol(error.to_string()),
        }
    }
}

/// Negotiate RFB security and return the same stream before sending `ClientInit`.
///
/// `Some(password)` requires legacy VNC authentication; `None` requires the
/// unauthenticated security type. Existing stream buffers stay intact. The caller
/// must authenticate the endpoint, protect the transport, set any deadline, and
/// continue with `ClientInit`. Error or cancellation drops the stream.
pub async fn authenticate_stream<S>(stream: S, password: Option<String>) -> Result<S, Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
{
    Ok(connector(stream, password)
        .into_authenticated_stream()
        .await?)
}

fn connector<S>(
    stream: S,
    password: Option<String>,
) -> VncConnector<S, std::future::Ready<Result<String, vnc::VncError>>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
{
    let connector = VncConnector::new(stream);
    match password {
        Some(password) => connector.set_auth_method(std::future::ready(Ok(password))),
        None => connector,
    }
}

/// One ordered input event. Clipboard and desktop resizing are not supported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Input {
    /// An X11 keysym press or release (not a physical keycode).
    Key {
        /// The keysym value to send verbatim.
        keysym: u32,
        /// `true` for press, `false` for release.
        pressed: bool,
    },
    /// Pointer position and the complete RFB button state.
    Pointer {
        /// Horizontal position in source pixels.
        x: u16,
        /// Vertical position in source pixels.
        y: u16,
        /// RFB button mask (bit 0 is button 1; zero releases all buttons).
        buttons: u8,
    },
}

/// The latest server-provided cursor shape, not a cursor position.
#[derive(Clone, Copy, Debug)]
pub struct Cursor<'a> {
    /// Dimensions of the cursor image in pixels.
    pub size: Size,
    /// Hotspot column relative to the shape's left edge.
    pub hotspot_x: u16,
    /// Hotspot row relative to the shape's top edge.
    pub hotspot_y: u16,
    /// Tightly packed, row-major RGBA8 with alpha from the server's cursor mask.
    pub rgba: &'a [u8],
}

/// A complete RFB update. Pixels reflect all of its rectangles in wire order.
#[derive(Debug)]
pub struct Update<'a> {
    /// Outer desktop size at the end of the update.
    pub size: Size,
    /// The desktop changed dimensions during this update (also true for the initial update).
    pub size_changed: bool,
    /// The server sent DesktopSize in this update, even if the final dimensions match.
    pub resized: bool,
    /// Whether this update supplied a cursor shape or hid the cursor.
    pub cursor_changed: bool,
    /// Current server-provided cursor shape, if any.
    pub cursor: Option<Cursor<'a>>,
    /// Pixels are absent until there is a complete baseline for this size.
    pub frame: Option<Frame<'a>>,
    /// Regions to repaint with `frame.rows()`. May include unchanged pixels or overlap.
    /// Empty when no frame is available. The first complete frame at a size marks it all dirty.
    pub regions: &'a [Rect],
}

/// Who paints the remote pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorMode {
    /// Ask the server for cursor shapes. The viewer must draw them itself.
    Shape,
    /// Leave the cursor in server-rendered framebuffer updates.
    ServerPainted,
}

enum Demand {
    Needed,
    Waiting,
    AheadPending,
    AheadQueued,
    Preissued,
}

/// Owns one RFB connection. Dropping it stops its workers and releases the stream.
pub struct Client {
    connection: Option<VncClient>,
    framebuffer: Framebuffer,
    size: Size,
    cursor: Option<(Rect, Vec<u8>)>,
    damage: Damage,
    demand: Demand,
    overlap: bool,
    applying: bool,
    size_changed: bool,
    resized: bool,
    cursor_changed: bool,
    baseline: bool,
}

impl Client {
    /// Negotiate on a connected stream and request the initial frame.
    ///
    /// Use a Tokio runtime. The caller owns endpoints, transport protection and timeouts;
    /// RFB None and legacy VNC authentication do not encrypt or authenticate the server.
    /// `Some(password)` requires legacy VNC authentication; `None` requires no authentication.
    /// The source is always opened shared, with lossless pixels and no clipboard or resize requests.
    /// Dropping the negotiation future drops the stream. Negotiation or I/O errors are returned.
    pub async fn connect<S>(stream: S, password: Option<String>) -> Result<Self, Error>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
    {
        Self::connect_with_cursor(stream, password, CursorMode::Shape).await
    }

    /// Connect as a shared viewer with explicit pointer presentation.
    ///
    /// Negotiation requires VNC authentication when a password is supplied and
    /// None otherwise. Connection, protocol and I/O errors are returned.
    pub async fn connect_with_cursor<S>(
        stream: S,
        password: Option<String>,
        cursor: CursorMode,
    ) -> Result<Self, Error>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
    {
        Self::connect_inner(stream, password, cursor, false).await
    }

    /// Open a streaming observation that can stage one incremental request ahead.
    ///
    /// Only use for sources known to keep requests received after an update has
    /// started for a later response. Authentication and the initial full request
    /// are the same as in [`Self::connect`]. On DesktopSize the connection
    /// closes with [`Error::RebaselineRequired`]; open a fresh observation.
    pub async fn connect_with_overlap<S>(
        stream: S,
        password: Option<String>,
        cursor: CursorMode,
    ) -> Result<Self, Error>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
    {
        Self::connect_inner(stream, password, cursor, true).await
    }

    async fn connect_inner<S>(
        stream: S,
        password: Option<String>,
        cursor: CursorMode,
        overlap: bool,
    ) -> Result<Self, Error>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
    {
        let connection = connector(stream, password)
            .allow_shared(true)
            .set_pixel_format(PixelFormat::rgba())
            .add_encoding(VncEncoding::Tight)
            .add_encoding(VncEncoding::Zrle)
            .add_encoding(VncEncoding::CopyRect)
            .add_encoding(VncEncoding::Raw)
            .add_encoding(VncEncoding::DesktopSizePseudo)
            .add_encoding(VncEncoding::LastRectPseudo);
        let connection = if cursor == CursorMode::Shape {
            connection.add_encoding(VncEncoding::CursorPseudo)
        } else {
            connection
        }
        .start_required()
        .await?;
        let VncEvent::SetResolution(initial) = connection.recv_event().await? else {
            return Err(Error::Protocol("initial desktop size missing".into()));
        };
        let size = Size {
            width: initial.width,
            height: initial.height,
        };
        Ok(Self {
            connection: Some(connection),
            framebuffer: Framebuffer::new(size),
            size,
            cursor: None,
            damage: Damage::default(),
            demand: Demand::Waiting,
            overlap,
            applying: false,
            size_changed: true,
            resized: false,
            cursor_changed: false,
            baseline: false,
        })
    }

    /// The last committed source size, initially the size from the handshake.
    pub fn size(&self) -> Size {
        self.size
    }

    /// The current complete image, if available. A canceled wait that applied part of an
    /// update temporarily makes the image unavailable until `next_update()` completes.
    pub fn frame(&self) -> Option<Frame<'_>> {
        if self.connection.is_some() && !self.applying {
            self.framebuffer.frame()
        } else {
            None
        }
    }

    /// Wait for one complete update, requesting it if none is outstanding. Dropping the
    /// wait future preserves the request and unapplied remainder for the next call.
    /// Closes on disconnect, decode failure, or required rebaseline in overlapping mode.
    pub async fn next_update(&mut self) -> Result<Update<'_>, Error> {
        if let Err(error) = self.advance().await {
            self.connection.take();
            return Err(error);
        }
        let size_changed = std::mem::take(&mut self.size_changed);
        let resized = std::mem::take(&mut self.resized);
        let cursor_changed = std::mem::take(&mut self.cursor_changed);
        let frame = self.frame();
        Ok(Update {
            size: self.size,
            size_changed,
            resized,
            cursor_changed,
            cursor: self.cursor.as_ref().map(|(rect, rgba)| Cursor {
                size: Size {
                    width: rect.width,
                    height: rect.height,
                },
                hotspot_x: rect.x,
                hotspot_y: rect.y,
                rgba,
            }),
            frame,
            regions: if frame.is_some() {
                self.damage.regions()
            } else {
                &[]
            },
        })
    }

    /// Queue a typed input event in order. Success means queued, not delivered or applied.
    /// The queue backpressures the caller. Canceling a pending submission does not enqueue it.
    /// Rejects pointer coordinates outside the last committed source size.
    pub async fn send_input(&self, input: Input) -> Result<(), Error> {
        let connection = self.connection.as_ref().ok_or(Error::Disconnected)?;
        let event = match input {
            Input::Key { keysym, pressed } => X11Event::KeyEvent((keysym, pressed).into()),
            Input::Pointer { x, y, buttons } => {
                if x >= self.size.width || y >= self.size.height {
                    return Err(Error::PointerOutsideDesktop);
                }
                X11Event::PointerEvent((x, y, buttons).into())
            }
        };
        connection.input(event).await?;
        Ok(())
    }

    async fn advance(&mut self) -> Result<(), Error> {
        let connection = self.connection.as_ref().ok_or(Error::Disconnected)?;
        match self.demand {
            Demand::Needed => {
                self.damage.clear();
                let request = if self.baseline {
                    X11Event::Refresh
                } else {
                    X11Event::FullRefresh
                };
                connection.input(request).await?;
                self.demand = Demand::Waiting;
            }
            Demand::Preissued => {
                self.damage.clear();
                self.demand = Demand::Waiting;
            }
            _ => {}
        }
        loop {
            if matches!(self.demand, Demand::AheadPending) {
                // Queue acceptance and the state change must survive a canceled wait.
                connection.input(X11Event::Refresh).await?;
                self.demand = Demand::AheadQueued;
            }
            let damage = match connection.recv_event().await? {
                VncEvent::RawImage(rect, pixels) => {
                    self.applying = true;
                    let rect = rect.into();
                    self.framebuffer.draw(rect, &pixels);
                    Some(rect)
                }
                VncEvent::Fill(rect, pixel) => {
                    self.applying = true;
                    let rect = rect.into();
                    self.framebuffer.fill(rect, pixel);
                    if self.baseline {
                        self.damage.add(rect, self.framebuffer.size);
                    }
                }
                VncEvent::Copy(dst, src) => {
                    self.applying = true;
                    let dst = dst.into();
                    if !self.framebuffer.copy(dst, src.into()) {
                        return Err(Error::Protocol(
                            "CopyRect references unwritten pixels".into(),
                        ));
                    }
                    Some(dst)
                }
                VncEvent::SetResolution(screen) => {
                    if self.overlap {
                        return Err(Error::RebaselineRequired);
                    }
                    self.resized = true;
                    let size = Size {
                        width: screen.width,
                        height: screen.height,
                    };
                    if size != self.framebuffer.size {
                        self.applying = true;
                        self.size_changed = true;
                        self.baseline = false;
                        self.framebuffer.reset(size);
                    }
                    None
                }
                VncEvent::SetCursor(rect, pixels) => {
                    self.cursor = (!pixels.is_empty()).then_some((rect.into(), pixels));
                    self.cursor_changed = true;
                    None
                }
                VncEvent::FramebufferUpdateComplete => {
                    self.size = self.framebuffer.size;
                    if !self.baseline && self.framebuffer.frame().is_some() {
                        self.baseline = true;
                        self.damage.full(self.size);
                    }
                    self.applying = false;
                    self.demand = match self.demand {
                        Demand::AheadQueued => Demand::Preissued,
                        _ => Demand::Needed,
                    };
                    return Ok(());
                }
                VncEvent::Bell | VncEvent::Text(_) => None,
                VncEvent::Error(message) => return Err(Error::Protocol(message)),
                _ => return Err(Error::Protocol("unexpected decoder event".into())),
            };
            if let Some(rect) = damage.filter(|_| self.baseline) {
                self.damage.add(rect, self.framebuffer.size);
                if self.overlap && matches!(self.demand, Demand::Waiting) {
                    self.demand = Demand::AheadPending;
                }
            }
        }
    }
}
