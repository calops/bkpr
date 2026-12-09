use super::super::{Capture, sanitize_request_error};
use anyhow::{Context, Result, bail};
use bkpr_protocol::{
    AgentBindingGuard, AgentRequest, Operation,
    control::DisplayScreenshot,
    display::{DisplayAction, DisplayControl, DisplayRequest, DisplayResponse, DisplayTarget},
};
use std::{
    io,
    io::Write,
    time::{Duration, Instant},
};
use tokio::{
    net::UnixStream,
    sync::{Semaphore, SemaphorePermit},
};
use tokio_util::sync::CancellationToken;

const SCREENSHOT_DEADLINE: Duration = Duration::from_secs(8);
// Leave room for base64 expansion and MCP metadata under the 16 MiB MCP frame limit.
const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;
static CAPTURES: Semaphore = Semaphore::const_new(2);

pub(in crate::harness) struct Screenshot {
    pub metadata: DisplayScreenshot,
    pub png: Vec<u8>,
    pub permit: SemaphorePermit<'static>,
}

pub(super) fn screenshot(
    capture: &Capture,
    guard: &AgentBindingGuard,
    target: DisplayTarget,
    cancel: &CancellationToken,
) -> Result<Screenshot> {
    let permit = CAPTURES
        .try_acquire()
        .context("screenshot capacity reached")?;
    let deadline = Instant::now() + SCREENSHOT_DEADLINE;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("display screenshot cancelled"),
                result = tokio::time::timeout_at(deadline.into(), capture_png(capture, guard, target, deadline, cancel, permit)) => {
                    result.context("display screenshot timed out")?
                }
            }
        })
        .map_err(|error| sanitize_request_error(error, &capture.grant.token))
}

async fn inspect(
    capture: &Capture,
    guard: &AgentBindingGuard,
    target: &DisplayTarget,
) -> Result<DisplayControl> {
    let mut stream = UnixStream::connect(&capture.socket)
        .await
        .context("connect display daemon")?;
    match request(
        &mut stream,
        capture,
        guard,
        target,
        DisplayAction::Inspect {},
    )
    .await?
    {
        DisplayResponse::Control { control } => Ok(control),
        _ => bail!("display inspection omitted the control state"),
    }
}

async fn request(
    stream: &mut UnixStream,
    capture: &Capture,
    guard: &AgentBindingGuard,
    target: &DisplayTarget,
    action: DisplayAction,
) -> Result<DisplayResponse> {
    bkpr_client::transport::agent_display_request(
        stream,
        Operation::Agent {
            launch_id: capture.grant.launch_id.clone(),
            token: capture.grant.token.clone(),
            guard: Some(guard.clone()),
            request: AgentRequest::Display {
                request: Box::new(DisplayRequest {
                    target: target.clone(),
                    action,
                }),
            },
        },
    )
    .await
}

async fn capture_png(
    capture: &Capture,
    guard: &AgentBindingGuard,
    target: DisplayTarget,
    deadline: Instant,
    cancel: &CancellationToken,
    permit: SemaphorePermit<'static>,
) -> Result<Screenshot> {
    let mut stream = UnixStream::connect(&capture.socket)
        .await
        .context("connect display daemon")?;
    let DisplayResponse::Opened { geometry, .. } =
        request(&mut stream, capture, guard, &target, DisplayAction::Open {}).await?
    else {
        bail!("display observation omitted its admission receipt");
    };
    let mut reader =
        bkpr_rfb::Client::connect_with_cursor(stream, None, bkpr_rfb::CursorMode::ServerPainted)
            .await?;
    let handshake = reader.size();
    let mut geometry =
        geometry.filter(|g| g.width == handshake.width && g.height == handshake.height);
    let frame = loop {
        let update = reader.next_update().await?;
        if update.resized {
            geometry = None;
        }
        if update.frame.is_some() {
            break reader
                .frame()
                .context("display baseline was not committed")?;
        }
    };
    let size = frame.size();
    let png = encode_png(frame, deadline, cancel)?;
    drop(reader);

    // Reauthorize publication; a later inspection may invalidate the fence, never restamp pixels.
    let current = inspect(capture, guard, &target).await?;
    output_active(deadline, cancel)?;
    let geometry = geometry.filter(|g| Some(*g) == current.geometry);
    Ok(Screenshot {
        metadata: DisplayScreenshot {
            target,
            width: size.width,
            height: size.height,
            geometry,
        },
        png,
        permit,
    })
}

fn encode_png(
    frame: bkpr_rfb::Frame<'_>,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    let mut output = PngWriter {
        bytes: Vec::new(),
        deadline,
        cancel,
    };
    let size = frame.size();
    let mut encoder = png::Encoder::new(&mut output, size.width.into(), size.height.into());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    let mut raster = writer.stream_writer()?;
    let stride = usize::from(size.width) * 4;
    for row in frame.rgba().chunks_exact(stride) {
        output_active(deadline, cancel)?;
        raster.write_all(row)?;
    }
    raster.finish()?;
    writer.finish()?;
    Ok(output.bytes)
}

fn output_active(deadline: Instant, cancel: &CancellationToken) -> io::Result<()> {
    if cancel.is_cancelled() {
        return Err(io::Error::other("display screenshot cancelled"));
    }
    if Instant::now() >= deadline {
        return Err(io::Error::other("display screenshot timed out"));
    }
    Ok(())
}

struct PngWriter<'a> {
    bytes: Vec<u8>,
    deadline: Instant,
    cancel: &'a CancellationToken,
}

impl Write for PngWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        output_active(self.deadline, self.cancel)?;
        let total = self.bytes.len() + data.len();
        if total > MAX_PNG_BYTES {
            return Err(io::Error::other(
                "display screenshot exceeds the 8 MiB PNG limit",
            ));
        }
        if total > self.bytes.capacity() {
            self.bytes
                .try_reserve_exact(total.next_power_of_two() - self.bytes.len())
                .map_err(io::Error::other)?;
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        output_active(self.deadline, self.cancel)
    }
}
