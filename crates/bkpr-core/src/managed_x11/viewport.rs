use anyhow::{Result, ensure};
use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
};
use x11rb::{
    NONE,
    connection::Connection,
    properties::WmSizeHints,
    protocol::{
        Event,
        randr::{ConnectionExt as _, Mode, ModeInfo, Output, Rotation, SetConfig},
        xproto::{
            Atom, AtomEnum, ConfigureWindowAux, ConnectionExt as _, EventMask, MapState, Window,
            WindowClass,
        },
    },
    rust_connection::{DefaultStream, RustConnection},
};

use bkpr_unix::{PollFd, PollFlags, poll_until};

pub(super) fn serve(control: &UnixStream, display: u16, pid: u32, cookie: &[u8]) -> Result<()> {
    let socket = UnixStream::connect(format!("/tmp/.X11-unix/X{display}"))?;
    check_peer(&socket, pid)?;
    let (stream, _) = DefaultStream::from_unix_stream(socket)?;
    let connection = RustConnection::connect_to_stream_with_auth_info(
        stream,
        0,
        b"MIT-MAGIC-COOKIE-1".to_vec(),
        cookie.to_vec(),
    )?;
    Viewport::new(connection)?.serve(control)
}

fn check_peer(socket: &UnixStream, pid: u32) -> Result<()> {
    let mut credential: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credential as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    ensure!(
        length as usize == std::mem::size_of::<libc::ucred>()
            && u32::try_from(credential.pid)? == pid,
        "X11 socket no longer belongs to the owned Xvnc"
    );
    Ok(())
}

struct Viewport {
    x: RustConnection,
    root: Window,
    kind: Atom,
    normal: Atom,
    mode: Option<(Output, Mode)>,
    primary: Option<Window>,
    size: Option<(u16, u16)>,
}

impl Viewport {
    fn new(x: RustConnection) -> Result<Self> {
        let root = x.setup().roots[0].root;
        let kind = x.intern_atom(false, b"_NET_WM_WINDOW_TYPE")?.reply()?.atom;
        let normal = x
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE_NORMAL")?
            .reply()?
            .atom;
        x.change_window_attributes(
            root,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
        )?
        .check()?;
        Ok(Self {
            x,
            root,
            kind,
            normal,
            mode: None,
            primary: None,
            size: None,
        })
    }

    fn serve(mut self, mut control: &UnixStream) -> Result<()> {
        let mut control_ready = false;
        loop {
            if control_ready {
                let mut bytes = [0; 4];
                let count = control.read(&mut bytes)?;
                if count == 0 {
                    return Ok(());
                }
                control.read_exact(&mut bytes[count..])?;
                let width = u16::from_be_bytes([bytes[0], bytes[1]]);
                let height = u16::from_be_bytes([bytes[2], bytes[3]]);
                let result = self.resize(width, height);
                control.write_all(&[u8::from(result.is_ok())])?;
                result?;
            }
            // Replies dispatched by x11rb can queue events even when the socket
            // is no longer readable. Let ownership/lifetime win between batches.
            let mut exhausts_budget = true;
            for _ in 0..64 {
                let Some(event) = self.x.poll_for_event()? else {
                    exhausts_budget = false;
                    break;
                };
                match event {
                    Event::MapNotify(event)
                        if self.primary.is_none() && !event.override_redirect =>
                    {
                        self.fit_primary()?;
                    }
                    Event::UnmapNotify(event) if self.primary == Some(event.window) => {
                        self.primary = None;
                        self.fit_primary()?;
                    }
                    _ => {}
                }
            }
            let mut fds = [
                PollFd::new(control, PollFlags::IN),
                PollFd::new(self.x.stream(), PollFlags::IN),
            ];
            poll_until(&mut fds, exhausts_budget.then(std::time::Instant::now))?;
            control_ready = !fds[0].revents().is_empty();
        }
    }

    fn resize(&mut self, width: u16, height: u16) -> Result<()> {
        super::validate_geometry(width, height)?;
        let x = &self.x;
        let screen = x.get_geometry(self.root)?.reply()?;
        if (screen.width, screen.height) != (width, height) {
            let limits = x.randr_get_screen_size_range(self.root)?.reply()?;
            ensure!(
                (limits.min_width..=limits.max_width).contains(&width)
                    && (limits.min_height..=limits.max_height).contains(&height),
                "requested geometry is outside private Xvnc limits"
            );
            let resources = x.randr_get_screen_resources_current(self.root)?.reply()?;
            let ([crtc], [output]) = (resources.crtcs.as_slice(), resources.outputs.as_slice())
            else {
                anyhow::bail!("expected one private Xvnc output");
            };
            let (crtc, output) = (*crtc, *output);
            let owned = self.mode.and_then(|(old_output, old_mode)| {
                resources
                    .modes
                    .iter()
                    .find(|mode| mode.id == old_mode)
                    .map(|mode| (old_output, mode))
            });
            let attached = if let Some((old_output, old)) = owned
                && old_output == output
            {
                let info = x
                    .randr_get_output_info(output, resources.config_timestamp)?
                    .reply()?;
                ensure!(
                    info.status == SetConfig::SUCCESS,
                    "private RandR output changed"
                );
                info.modes.contains(&old.id)
            } else {
                false
            };
            let reuse = owned
                .filter(|(old_output, mode)| {
                    *old_output == output && (mode.width, mode.height) == (width, height)
                })
                .map(|(_, mode)| mode.id);
            let mode = if let Some(mode) = reuse {
                mode
            } else {
                self.create_mode(width, height)?
            };
            if reuse.is_none() || !attached {
                x.randr_add_output_mode(output, mode)?.check()?;
            }
            self.set_crtc(crtc, NONE, &[])?;
            // With the CRTC disabled, change both axes in one framebuffer commit.
            x.randr_set_screen_size(
                self.root,
                width,
                height,
                u32::from(width) * 254 / 960,
                u32::from(height) * 254 / 960,
            )?
            .check()?;
            self.set_crtc(crtc, mode, &[output])?;
            self.mode = Some((output, mode));
            if let Some((_, old)) = owned
                && old.id != mode
            {
                if attached {
                    x.randr_delete_output_mode(output, old.id)?.check()?;
                }
                x.randr_destroy_mode(old.id)?.check()?;
            }
        }
        self.size = Some((width, height));
        self.fit_primary()
    }

    fn create_mode(&self, width: u16, height: u16) -> Result<Mode> {
        let name = format!("bkpr-{width}x{height}");
        let horizontal = width + 160;
        let vertical = height + 24;
        Ok(self
            .x
            .randr_create_mode(
                self.root,
                ModeInfo {
                    id: NONE,
                    width,
                    height,
                    dot_clock: u32::from(horizontal) * u32::from(vertical) * 60,
                    hsync_start: width + 16,
                    hsync_end: width + 80,
                    htotal: horizontal,
                    hskew: 0,
                    vsync_start: height + 1,
                    vsync_end: height + 4,
                    vtotal: vertical,
                    name_len: name.len() as u16,
                    mode_flags: 0u32.into(),
                },
                name.as_bytes(),
            )?
            .reply()?
            .mode)
    }

    fn set_crtc(&self, crtc: u32, mode: Mode, outputs: &[Output]) -> Result<()> {
        let config = self
            .x
            .randr_get_screen_resources_current(self.root)?
            .reply()?
            .config_timestamp;
        let reply = self
            .x
            .randr_set_crtc_config(
                crtc,
                x11rb::CURRENT_TIME,
                config,
                0,
                0,
                mode,
                Rotation::ROTATE0,
                outputs,
            )?
            .reply()?;
        ensure!(
            reply.status == SetConfig::SUCCESS,
            "private RandR output configuration rejected"
        );
        Ok(())
    }

    fn fit_primary(&mut self) -> Result<()> {
        let Some(size) = self.size else { return Ok(()) };
        if let Some(window) = self.primary {
            if self.fit_window(window, size)? {
                return Ok(());
            }
            self.primary = None;
        }
        for window in self.x.query_tree(self.root)?.reply()?.children {
            if self.fit_window(window, size)? {
                self.primary = Some(window);
                break;
            }
        }
        Ok(())
    }

    fn fit_window(&self, window: Window, size: (u16, u16)) -> Result<bool> {
        use x11rb::{errors::ReplyError, protocol::ErrorKind};
        match self.configure_window(window, size) {
            Ok(found) => Ok(found),
            Err(error) if matches!(error.downcast_ref::<ReplyError>(), Some(ReplyError::X11Error(error)) if matches!(error.error_kind, ErrorKind::Window | ErrorKind::Drawable)) => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn configure_window(&self, window: Window, size: (u16, u16)) -> Result<bool> {
        let x = &self.x;
        let attributes = x.get_window_attributes(window)?.reply()?;
        if attributes.override_redirect
            || attributes.map_state != MapState::VIEWABLE
            || attributes.class != WindowClass::INPUT_OUTPUT
        {
            return Ok(false);
        }
        let transient = x.get_property(
            false,
            window,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            0,
            1,
        )?;
        let kind = x.get_property(false, window, self.kind, AtomEnum::ATOM, 0, 1)?;
        let hints = WmSizeHints::get_normal_hints(x, window)?;
        let geometry = x.get_geometry(window)?;
        if transient.reply()?.value_len != 0
            || kind
                .reply()?
                .value32()
                .and_then(|mut values| values.next())
                .is_some_and(|atom| atom != self.normal)
        {
            return Ok(false);
        }
        let hints = hints.reply()?.unwrap_or_default();
        let geometry = geometry.reply()?;
        let border = geometry.border_width.saturating_mul(2);
        if let Some((width, height)) = fit_size(
            (size.0.saturating_sub(border), size.1.saturating_sub(border)),
            hints,
        ) && (geometry.width, geometry.height, geometry.x, geometry.y) != (width, height, 0, 0)
        {
            x.configure_window(
                window,
                &ConfigureWindowAux::new()
                    .x(0)
                    .y(0)
                    .width(u32::from(width))
                    .height(u32::from(height)),
            )?
            .check()?;
        }
        Ok(true)
    }
}

fn fit_size(available: (u16, u16), hints: WmSizeHints) -> Option<(u16, u16)> {
    let (min_x, min_y) = hints.min_size.unwrap_or((1, 1));
    let (max_x, max_y) = hints.max_size.unwrap_or((i32::MAX, i32::MAX));
    if min_x == max_x && min_y == max_y {
        return None;
    }
    let (base_x, base_y) = hints.base_size.or(hints.min_size).unwrap_or_default();
    let (step_x, step_y) = hints.size_increment.unwrap_or((1, 1));
    let base_x = i64::from(base_x.max(0));
    let base_y = i64::from(base_y.max(0));
    let step_x = i64::from(step_x.max(1));
    let step_y = i64::from(step_y.max(1));
    let min_x = i64::from(min_x.max(1));
    let min_y = i64::from(min_y.max(1));
    let bound_x = i64::from(i32::from(available.0).min(max_x));
    let bound_y = i64::from(i32::from(available.1).min(max_y));
    let aspect = hints.aspect.filter(|(min, max)| {
        min.numerator > 0 && min.denominator > 0 && max.numerator > 0 && max.denominator > 0
    });
    let snap = |value: i64, base: i64, step: i64| {
        (value >= base).then(|| base + (value - base) / step * step)
    };
    let mut width = snap(bound_x, base_x, step_x)?;
    while width >= min_x {
        let (mut low, mut high) = (min_y, bound_y);
        if let Some((min, max)) = aspect {
            low = low.max(
                (width * i64::from(max.denominator) + i64::from(max.numerator) - 1)
                    / i64::from(max.numerator),
            );
            high = high.min(width * i64::from(min.denominator) / i64::from(min.numerator));
        }
        if let Some(height) = snap(high, base_y, step_y).filter(|height| *height >= low) {
            return Some((u16::try_from(width).ok()?, u16::try_from(height).ok()?));
        }
        width -= step_x;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::properties::AspectRatio;

    #[test]
    fn fitting_preserves_fixed_windows_and_leaves_impossible_hints_alone() {
        let fixed = WmSizeHints {
            min_size: Some((84, 36)),
            max_size: Some((84, 36)),
            ..WmSizeHints::default()
        };
        assert_eq!(fit_size((800, 600), fixed), None);
        assert_eq!(
            fit_size(
                (80, 600),
                WmSizeHints {
                    max_size: None,
                    ..fixed
                }
            ),
            None
        );
    }

    #[test]
    fn fitting_finds_the_largest_stepped_size_within_an_aspect_range() {
        let hints = WmSizeHints {
            base_size: Some((4, 4)),
            size_increment: Some((8, 8)),
            aspect: Some((AspectRatio::new(1, 1), AspectRatio::new(1, 1))),
            ..WmSizeHints::default()
        };
        assert_eq!(fit_size((101, 81), hints), Some((76, 76)));
    }
}
