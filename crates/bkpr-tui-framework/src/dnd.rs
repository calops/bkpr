//! Kitty OSC 72 drop receiver. Target geometry and file authority belong to the caller.

use base64::{
    Engine, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use hmac::{Hmac, Mac};
use std::{
    io::{self, Write},
    num::NonZeroU32,
};

pub(crate) const REPLY_PREFIX: &[u8] = b"drop;";
pub(crate) const DA_PREFIX: &[u8] = b"primary-da;";
pub(crate) const MAX_FRAME: usize = 4096 + 256;
const MAX_PAYLOAD: usize = 4096;
const MAX_LIST: usize = 64 * 1024;
const MAX_ENCODED_LIST: usize = MAX_LIST.div_ceil(3) * 4;
const URI_LIST: &[u8] = b"text/uri-list";
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Protocol-specific salted fingerprint of the client host, never its raw machine ID.
pub struct MachineId(String);

impl MachineId {
    /// Look up this host's fingerprint outside the input/render loop. Without one,
    /// a terminal-host file URI cannot safely be treated as a client-local path.
    pub fn local() -> Option<Self> {
        #[cfg(target_os = "macos")]
        let bytes = {
            let result = std::process::Command::new("/usr/sbin/ioreg")
                .args(["-rd1", "-c", "IOPlatformExpertDevice"])
                .output()
                .ok()?;
            if !result.status.success() {
                return None;
            }
            std::str::from_utf8(&result.stdout)
                .ok()?
                .lines()
                .find_map(|line| {
                    let (_, value) = line.trim().split_once("\"IOPlatformUUID\" = ")?;
                    value.strip_prefix('"')?.strip_suffix('"')
                })?
                .as_bytes()
                .to_vec()
        };
        #[cfg(not(target_os = "macos"))]
        let bytes = std::fs::read("/etc/machine-id").ok()?;
        let id = bytes.trim_ascii_end();
        if id.is_empty() {
            return None;
        }
        let mut mac = Hmac::<sha2_010::Sha256>::new_from_slice(b"tty-dnd-protocol-machine-id")
            .expect("HMAC accepts keys of any size");
        mac.update(id);
        Some(Self(format!("1:{:x}", mac.finalize().into_bytes())))
    }
}

/// Structured OSC 72 events for the currently owned registration.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// A drag moved. `None` means it left the terminal or is outside the cell grid.
    Move {
        /// Zero-based terminal cell, if available.
        cell: Option<(u16, u16)>,
        /// Whether the source offers both a URI list and the copy operation.
        copy_uri_list: bool,
    },
    /// A drag left without dropping.
    Leave,
    /// A drag was released; re-check geometry and authority before requesting data.
    Drop {
        /// Zero-based terminal cell, if available.
        cell: Option<(u16, u16)>,
        /// One-based index of a URI list with copy allowed, if offered.
        uri_list_index: Option<NonZeroU32>,
    },
    /// Complete URI-list data from the terminal host, which matched the client host.
    UriList(Vec<u8>),
    /// The current data request failed; the caller must reject the drop.
    Failed(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Query,
    Move,
    Drop,
    Data,
    Error,
}

#[derive(Default)]
struct Meta {
    kind: Option<Kind>,
    id: Option<NonZeroU32>,
    x: Option<i32>,
    y: Option<i32>,
    px: Option<i32>,
    py: Option<i32>,
    operation: Option<u32>,
    more: bool,
}

impl Meta {
    fn cell(&self) -> Option<(u16, u16)> {
        if self.px.unwrap_or_default() < 0 || self.py.unwrap_or_default() < 0 {
            return None;
        }
        Some((self.x?.try_into().ok()?, self.y?.try_into().ok()?))
    }

    fn copy_allowed(&self) -> bool {
        matches!(self.operation, Some(1 | 3))
    }

    fn parse(fields: &[u8]) -> Option<Self> {
        let mut meta = Self::default();
        let mut more = None;
        for pair in std::str::from_utf8(fields).ok()?.split(':') {
            let (key, value) = pair.split_once('=')?;
            macro_rules! integer {
                ($field:ident) => {{
                    if meta.$field.replace(value.parse().ok()?).is_some() {
                        return None;
                    }
                }};
            }
            match key {
                "t" if meta.kind.is_none() => {
                    meta.kind = Some(match value {
                        "q" => Kind::Query,
                        "m" => Kind::Move,
                        "M" => Kind::Drop,
                        "r" => Kind::Data,
                        "R" => Kind::Error,
                        _ => return None,
                    })
                }
                "t" => return None,
                "i" => integer!(id),
                "x" => integer!(x),
                "y" => integer!(y),
                "X" => integer!(px),
                "Y" => integer!(py),
                "o" => integer!(operation),
                "m" if more.is_none() => {
                    more = Some(match value {
                        "0" => false,
                        "1" => true,
                        _ => return None,
                    })
                }
                "m" => return None,
                _ => {}
            }
        }
        meta.more = more.unwrap_or(false);
        Some(meta)
    }
}

struct OfferChunks {
    meta: Meta,
    bytes: Vec<u8>,
}
struct Request {
    index: NonZeroU32,
    bytes: Vec<u8>,
    fragments: Vec<u8>,
    continued: bool,
}

/// The physical terminal's support, registration and single in-flight drop.
/// All writes must go through the existing terminal output owner.
#[derive(Default)]
pub struct Device {
    next_id: u32,
    awaiting: Option<NonZeroU32>,
    supported: bool,
    registered: Option<NonZeroU32>,
    hovered_uri_list: bool,
    partial_offer: Option<OfferChunks>,
    dropped: bool,
    request: Option<Request>,
}

impl Device {
    fn allocate_id(&mut self) -> NonZeroU32 {
        if self.next_id == 0 {
            self.next_id = (uuid::Uuid::new_v4().as_u128() as u32 & 0x3fff_ffff) + 1;
        }
        let id = NonZeroU32::new(self.next_id).expect("positive client ID");
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    /// Query before DA1, allowing a negative result without inferring support from TERM.
    pub(crate) fn probe(&mut self, out: &mut impl Write) -> io::Result<()> {
        let id = self.allocate_id();
        self.awaiting = Some(id);
        write!(out, "\x1b]72;t=q:i={id}\x1b\\\x1b[c")?;
        out.flush()
    }

    /// Whether a correlated physical reply confirmed OSC 72 support.
    pub fn supported(&self) -> bool {
        self.supported
    }

    /// Whether the current physical terminal owns a copy-only URI-list registration.
    pub fn registered(&self) -> bool {
        self.registered.is_some()
    }

    /// Register on a positively discovered terminal. Replies to older registrations
    /// cannot act on a replacement; no path is accepted without machine comparison.
    pub fn register(&mut self, out: &mut impl Write, machine: &MachineId) -> io::Result<()> {
        if self.supported && !self.registered() {
            let id = self.allocate_id();
            self.registered = Some(id);
            write!(
                out,
                "\x1b]72;t=a:i={id};text/uri-list\x1b\\\x1b]72;t=a:x=1:i={id};{}\x1b\\",
                machine.0
            )?;
            out.flush()?;
        }
        Ok(())
    }

    /// Cancel any received drop and unregister before withdrawing the destination.
    pub fn unregister(&mut self, out: &mut impl Write) -> io::Result<()> {
        if let Some(id) = self.registered {
            self.finish(out, false)?;
            write!(out, "\x1b]72;t=A:i={id}\x1b\\")?;
            out.flush()?;
            self.registered = None;
        }
        self.partial_offer = None;
        self.hovered_uri_list = false;
        Ok(())
    }

    /// Answer a move without requesting bytes. The only accepted operation is copy.
    pub fn status(&self, out: &mut impl Write, accept: bool) -> io::Result<()> {
        if let Some(id) = self.registered {
            let mime = if accept { ";text/uri-list" } else { "" };
            write!(out, "\x1b]72;t=m:o={}:i={id}{mime}\x1b\\", u8::from(accept))?;
            out.flush()?;
        }
        Ok(())
    }

    /// Request the one-based URI-list MIME index from a received drop, never from a move.
    pub fn request(&mut self, out: &mut impl Write, index: NonZeroU32) -> io::Result<()> {
        if let Some(id) = self.registered
            && self.dropped
            && self.request.is_none()
        {
            self.request = Some(Request {
                index,
                bytes: Vec::new(),
                fragments: Vec::new(),
                continued: false,
            });
            write!(out, "\x1b]72;t=r:x={index}:i={id}\x1b\\")?;
            out.flush()?;
        }
        Ok(())
    }

    /// Finalize a received drop (copy or canceled only). This is not an OS receipt.
    pub fn finish(&mut self, out: &mut impl Write, copied: bool) -> io::Result<()> {
        if let Some(id) = self.registered
            && self.dropped
        {
            write!(out, "\x1b]72;t=r:o={}:i={id}\x1b\\", u8::from(copied))?;
            out.flush()?;
            self.dropped = false;
        }
        self.request = None;
        Ok(())
    }

    /// Determine routing only; protected tags are issued solely by `ReplyDemux`.
    pub fn routed(packet: &[u8]) -> bool {
        packet.starts_with(REPLY_PREFIX) || packet.starts_with(DA_PREFIX)
    }

    /// Process a framed physical reply; unrelated, foreign and retired packets do nothing.
    pub fn reply(&mut self, packet: &[u8]) -> Option<Event> {
        if packet.starts_with(DA_PREFIX) {
            self.awaiting = None;
            return None;
        }
        let body = packet.strip_prefix(REPLY_PREFIX)?.strip_prefix(b"72;")?;
        let mut parts = body.splitn(2, |&b| b == b';');
        let meta = Meta::parse(parts.next()?)?;
        let payload = parts.next().unwrap_or_default();
        if meta.kind == Some(Kind::Query) {
            if self.awaiting.is_some() && self.awaiting == meta.id && !meta.more {
                self.awaiting = None;
                self.supported = true;
            }
            return None;
        }
        if self.registered.is_none() || self.registered != meta.id {
            return None;
        }
        if let Some(offer) = &mut self.partial_offer
            && (meta.kind.is_none() || meta.kind == offer.meta.kind)
        {
            if payload.len() > MAX_PAYLOAD || offer.bytes.len() + payload.len() > MAX_LIST {
                self.partial_offer = None;
                self.hovered_uri_list = false;
                return None;
            }
            offer.bytes.extend_from_slice(payload);
            return if meta.more {
                None
            } else {
                let offer = self.partial_offer.take().unwrap();
                self.pointer(offer.meta, &offer.bytes)
            };
        }
        self.partial_offer = None;
        match meta.kind {
            Some(Kind::Move | Kind::Drop) => {
                if payload.len() > MAX_PAYLOAD {
                    return None;
                }
                if meta.more {
                    self.partial_offer = Some(OfferChunks {
                        meta,
                        bytes: payload.to_vec(),
                    });
                    None
                } else {
                    self.pointer(meta, payload)
                }
            }
            Some(Kind::Data | Kind::Error) | None => self.data(meta, payload),
            Some(Kind::Query) => None,
        }
    }

    fn pointer(&mut self, meta: Meta, mimes: &[u8]) -> Option<Event> {
        let cell = meta.cell();
        let index = || {
            mimes
                .split(|b| b.is_ascii_whitespace())
                .filter(|mime| !mime.is_empty())
                .position(|mime| mime == URI_LIST)
                .and_then(|index| NonZeroU32::new(index as u32 + 1))
        };
        if meta.kind == Some(Kind::Drop) {
            self.dropped = true;
            self.hovered_uri_list = false;
            return Some(Event::Drop {
                cell,
                uri_list_index: if meta.copy_allowed() { index() } else { None },
            });
        }
        if meta.x == Some(-1) && meta.y == Some(-1) {
            self.hovered_uri_list = false;
            return Some(Event::Leave);
        }
        if !mimes.is_empty() {
            self.hovered_uri_list = index().is_some();
        }
        Some(Event::Move {
            cell,
            copy_uri_list: cell.is_some() && meta.copy_allowed() && self.hovered_uri_list,
        })
    }

    fn data(&mut self, meta: Meta, payload: &[u8]) -> Option<Event> {
        let request = self.request.as_mut()?;
        if meta.y.unwrap_or_default() != 0
            || meta.py.unwrap_or_default() != 0
            || (meta.x.and_then(|x| u32::try_from(x).ok()) != Some(request.index.get())
                && !(meta.x.is_none() && request.continued && meta.kind != Some(Kind::Error)))
            || (meta.kind.is_none() && !request.continued)
        {
            return None;
        }
        let failure = if meta.kind == Some(Kind::Error) {
            "The terminal could not read the dropped file list."
        } else if meta.px.unwrap_or_default() != 0 {
            "The drop belongs to another machine. Use Attach files on this client."
        } else if payload.len() > MAX_PAYLOAD
            || request.fragments.len() + payload.len() > MAX_ENCODED_LIST
        {
            "The dropped file list is too large."
        } else {
            let end = payload.is_empty() && !meta.more;
            if meta.more {
                request.fragments.extend_from_slice(payload);
                request.continued = true;
                return None;
            }
            let decoded = if request.fragments.is_empty() {
                BASE64.decode_vec(payload, &mut request.bytes)
            } else {
                request.fragments.extend_from_slice(payload);
                let result = BASE64.decode_vec(&request.fragments, &mut request.bytes);
                request.fragments.clear();
                result
            };
            request.continued = false;
            if decoded.is_err() || end && request.bytes.is_empty() {
                "The terminal sent an invalid dropped file list."
            } else if request.bytes.len() > MAX_LIST {
                "The dropped file list is too large."
            } else if end {
                return Some(Event::UriList(self.request.take()?.bytes));
            } else {
                return None;
            }
        };
        self.request = None;
        Some(Event::Failed(failure))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InputPart, ReplyDemux};

    fn receive(device: &mut Device, fields: &str) -> Option<Event> {
        device.reply(format!("drop;72;{fields}").as_bytes())
    }

    fn registered() -> (Device, Vec<u8>) {
        let mut device = Device {
            next_id: 40,
            ..Device::default()
        };
        let mut out = Vec::new();
        device.probe(&mut out).unwrap();
        assert_eq!(out, b"\x1b]72;t=q:i=40\x1b\\\x1b[c");
        receive(&mut device, "t=q:i=40");
        out.clear();
        device
            .register(&mut out, &MachineId("1:fixture".into()))
            .unwrap();
        assert_eq!(
            out,
            b"\x1b]72;t=a:i=41;text/uri-list\x1b\\\x1b]72;t=a:x=1:i=41;1:fixture\x1b\\"
        );
        out.clear();
        (device, out)
    }

    fn request(device: &mut Device, out: &mut Vec<u8>) {
        let Some(Event::Drop {
            uri_list_index: Some(index),
            ..
        }) = receive(device, "t=M:x=8:y=19:o=3:i=41;text/plain text/uri-list ")
        else {
            panic!("copyable URI-list drop")
        };
        assert_eq!(index.get(), 2);
        device.request(out, index).unwrap();
        assert!(out.ends_with(b"\x1b]72;t=r:x=2:i=41\x1b\\"));
    }

    #[test]
    fn discovery_requires_current_query_before_primary_attributes() {
        let mut device = Device {
            next_id: 40,
            ..Device::default()
        };
        let mut out = Vec::new();
        device.probe(&mut out).unwrap();
        receive(&mut device, "t=q:i=39");
        device.reply(DA_PREFIX);
        receive(&mut device, "t=q:i=40");
        out.clear();
        device
            .register(&mut out, &MachineId("1:fixture".into()))
            .unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn movement_does_not_request_data_and_accepts_only_copyable_uri_lists() {
        let (mut device, mut out) = registered();
        assert_eq!(
            receive(&mut device, "t=m:x=8:y=19:o=2:i=41;text/uri-list"),
            Some(Event::Move {
                cell: Some((8, 19)),
                copy_uri_list: false
            })
        );
        assert_eq!(
            receive(&mut device, "t=m:x=8:y=19:o=3:i=41"),
            Some(Event::Move {
                cell: Some((8, 19)),
                copy_uri_list: true
            })
        );
        device.request(&mut out, NonZeroU32::MIN).unwrap();
        assert!(out.is_empty());
        device.status(&mut out, true).unwrap();
        assert_eq!(out, b"\x1b]72;t=m:o=1:i=41;text/uri-list\x1b\\");

        assert_eq!(
            receive(&mut device, "t=m:x=-1:y=-1:i=41"),
            Some(Event::Leave)
        );
        assert_eq!(
            receive(&mut device, "t=m:x=0:y=0:o=1:i=41"),
            Some(Event::Move {
                cell: Some((0, 0)),
                copy_uri_list: false
            })
        );
        assert_eq!(
            receive(&mut device, "t=M:x=8:y=19:o=1:i=41;text/plain"),
            Some(Event::Drop {
                cell: Some((8, 19)),
                uri_list_index: None
            })
        );
        device.finish(&mut out, false).unwrap();
        assert!(out.ends_with(b"\x1b]72;t=r:o=0:i=41\x1b\\"));
    }

    #[test]
    fn fragment_chain_preserves_first_offer_and_exact_uri_list_until_empty_end() {
        let (mut device, mut out) = registered();
        assert_eq!(
            receive(
                &mut device,
                "t=m:x=8:y=19:o=3:m=1:i=41;text/plain text/uri-"
            ),
            None
        );
        assert_eq!(receive(&mut device, "m=0:i=39;foreign"), None);
        assert_eq!(
            receive(&mut device, "m=0:i=41;list "),
            Some(Event::Move {
                cell: Some((8, 19)),
                copy_uri_list: true
            })
        );
        request(&mut device, &mut out);
        let uris =
            b"file:///tmp/one%20space.txt\r\nfile:///tmp/%E6%9D%B1%E4%BA%AC%20caf%C3%A9.txt\r\n";
        let encoded = BASE64.encode(uris);
        assert_eq!(
            receive(&mut device, &format!("t=r:x=2:m=1:i=41;{}", &encoded[..5])),
            None
        );
        assert_eq!(
            receive(&mut device, &format!("m=0:i=41;{}", &encoded[5..])),
            None
        );
        assert_eq!(receive(&mut device, "t=r:x=1:i=41"), None);
        assert_eq!(receive(&mut device, "t=r:x=2:i=41:y=1"), None);
        assert_eq!(
            receive(&mut device, "t=r:x=2:i=41"),
            Some(Event::UriList(uris.to_vec()))
        );
        device.finish(&mut out, true).unwrap();
        assert!(out.ends_with(b"\x1b]72;t=r:o=1:i=41\x1b\\"));
    }

    #[test]
    fn canceled_registration_rejects_stale_data_and_remote_paths() {
        let (mut device, mut out) = registered();
        request(&mut device, &mut out);
        assert_eq!(receive(&mut device, "t=r:x=2:m=1:i=41;Zm"), None);
        device.unregister(&mut out).unwrap();
        assert!(out.ends_with(b"\x1b]72;t=r:o=0:i=41\x1b\\\x1b]72;t=A:i=41\x1b\\"));
        device
            .register(&mut out, &MachineId("1:fixture".into()))
            .unwrap();
        assert_eq!(
            receive(&mut device, "t=M:x=8:y=19:o=3:i=41;text/uri-list"),
            None
        );
        assert_eq!(receive(&mut device, "t=r:x=2:i=41"), None);
        assert!(matches!(
            receive(&mut device, "t=M:x=8:y=19:o=1:i=42;text/uri-list"),
            Some(Event::Drop { .. })
        ));
        device.request(&mut out, NonZeroU32::MIN).unwrap();
        assert_eq!(
            receive(&mut device, "t=r:x=1:i=42:X=1;ZmlsZQ"),
            Some(Event::Failed(
                "The drop belongs to another machine. Use Attach files on this client."
            ))
        );
        assert_eq!(receive(&mut device, "t=r:x=1:i=42"), None);
    }

    #[test]
    fn malformed_and_oversized_data_fail_closed() {
        let (mut device, mut out) = registered();
        request(&mut device, &mut out);
        assert!(matches!(
            receive(&mut device, "t=r:x=2:i=41;not!base64"),
            Some(Event::Failed(_))
        ));
        device.finish(&mut out, false).unwrap();
        request(&mut device, &mut out);
        assert!(matches!(
            receive(&mut device, "t=r:x=2:i=41;m=invalid"),
            Some(Event::Failed(_))
        ));
        device.finish(&mut out, false).unwrap();
        request(&mut device, &mut out);
        let chunk = format!("t=r:x=2:i=41;{}", "A".repeat(MAX_PAYLOAD));
        for _ in 0..(MAX_LIST / (MAX_PAYLOAD / 4 * 3)) {
            assert_eq!(receive(&mut device, &chunk), None);
        }
        assert_eq!(
            receive(&mut device, &chunk),
            Some(Event::Failed("The dropped file list is too large."))
        );
    }

    #[test]
    fn protected_routing_is_fragment_safe_and_literal_inside_paste() {
        let wire = b"a\x1b]72;t=q:i=40\x1b\\\x1b[?62;52;c\x1bP72;t=q:i=9\x1b\\\x1b]drop;72;t=q:i=9\x1b\\\x1b[200~text \x1b]72;t=q:i=9\x1b\\\x1b[201~z";
        for split in 0..=wire.len() {
            let mut demux = ReplyDemux::default();
            let mut keys = Vec::new();
            let mut routed = Vec::new();
            for chunk in [&wire[..split], &wire[split..]] {
                for part in demux.feed(chunk) {
                    match part {
                        InputPart::Keys(bytes) => keys.extend(bytes),
                        InputPart::Reply(bytes) if Device::routed(&bytes) => routed.push(bytes),
                        _ => {}
                    }
                }
            }
            assert_eq!(keys, b"a\x1b[200~text \x1b]72;t=q:i=9\x1b\\\x1b[201~z");
            assert_eq!(routed, [b"drop;72;t=q:i=40".to_vec(), DA_PREFIX.to_vec()]);
        }

        let mut demux = ReplyDemux::default();
        let mut oversized = b"\x1b]72;t=r;".to_vec();
        oversized.resize(MAX_FRAME + 10, b'a');
        assert!(demux.feed(&oversized).is_empty());
        for part in demux.feed(b"t=q:i=40\x1b\\z") {
            assert!(matches!(part, InputPart::Keys(bytes) if bytes == b"z"));
        }
    }
}
