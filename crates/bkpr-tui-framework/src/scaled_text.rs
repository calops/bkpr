use std::{
    io::{self, Write},
    time::{Duration, Instant},
};

pub(super) const REPLY_PREFIX: &[u8] = b"scaled-text-cpr;";
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) enum Probe {
    #[default]
    Unavailable,
    Pending {
        origin: (u16, u16),
        received: u8,
        deadline: Instant,
    },
    Supported,
}

impl Probe {
    pub(super) fn begin(
        out: &mut impl Write,
        cols: u16,
        rows: u16,
        seed: u32,
        now: Instant,
    ) -> io::Result<Self> {
        // Both samples together advance four columns without wrapping; the
        // scaled sample also occupies the row below the cursor.
        if cols < 5 || rows < 2 {
            return Ok(Self::Unavailable);
        }
        // Use the scratch position to correlate this attempt's reports.
        let row = 1 + (seed >> 16) as u16 % (rows - 1);
        let col = 1 + seed as u16 % (cols - 4);
        // The freshly entered alternate screen is still empty. Use private
        // CPR (DECXCPR), since ordinary CPR is ambiguous with modified F3.
        // Clear the samples and restore the cursor in the same output batch.
        write!(
            out,
            "\x1b7\x1b[{row};{col}H\x1b[?6n\x1b]66;w=2; \x07\x1b[?6n\x1b]66;s=2; \x07\x1b[?6n\x1b[{row};{col}H\x1b[4X\x1b8"
        )?;
        Ok(Self::Pending {
            origin: (row, col),
            received: 0,
            deadline: now + QUERY_TIMEOUT,
        })
    }

    pub(super) fn pending(&self) -> bool {
        matches!(self, Self::Pending { .. })
    }

    pub(super) fn supported(&self) -> bool {
        matches!(self, Self::Supported)
    }

    pub(super) fn consume(&mut self, packet: &[u8], now: Instant) -> bool {
        let Some(params) = packet.strip_prefix(REPLY_PREFIX) else {
            return false;
        };
        let Self::Pending {
            origin: (row, col),
            received,
            deadline,
        } = self
        else {
            return true;
        };
        if now >= *deadline {
            *self = Self::Unavailable;
            return true;
        }
        let Some(position) = parse_private_position(params) else {
            return true;
        };
        if position == (*row, *col + 2 * u16::from(*received)) {
            *received += 1;
            if *received == 3 {
                *self = Self::Supported;
            }
        } else if *received != 0 {
            *self = Self::Unavailable;
        }
        true
    }

    #[cfg(test)]
    pub(super) fn confirmed() -> Self {
        Self::Supported
    }
}

pub(super) fn parse_private_position(params: &[u8]) -> Option<(u16, u16)> {
    let mut fields = std::str::from_utf8(params).ok()?.split(';');
    let row: u16 = fields.next()?.parse().ok()?;
    let col: u16 = fields.next()?.parse().ok()?;
    // Kitty and xterm omit the page; accept the DEC default page explicitly too.
    if row == 0 || col == 0 || !matches!(fields.next(), None | Some("1")) || fields.next().is_some()
    {
        return None;
    }
    Some((row, col))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{ClientEvent, InputPart, ReplyDemux, decode_input, key_event, kitty_key};
    use termwiz::input::{InputEvent, InputParser};

    fn started(now: Instant) -> Probe {
        Probe::begin(&mut io::sink(), 80, 24, (2 << 16) | 3, now).unwrap()
    }

    fn observe(probe: &mut Probe, wire: &[u8], now: Instant) {
        let parts = ReplyDemux::default().feed(wire);
        assert!(!parts.is_empty());
        for part in parts {
            let InputPart::Reply(packet) = part else {
                panic!("private CPR reached key input");
            };
            assert!(probe.consume(&packet, now));
        }
    }

    #[test]
    fn full_scaling_requires_both_observed_advances() {
        let now = Instant::now();
        for (middle, end, supported) in [(6, 8, true), (6, 6, false), (6, 7, false), (4, 4, false)]
        {
            let mut probe = started(now);
            observe(&mut probe, b"\x1b[?9;9R\x1b[?3;4R", now);
            assert!(!probe.supported());
            observe(&mut probe, format!("\x1b[?3;{middle}R").as_bytes(), now);
            assert!(!probe.supported());
            observe(&mut probe, format!("\x1b[?3;{end}R").as_bytes(), now);
            assert_eq!(probe.supported(), supported);
        }
    }

    #[test]
    fn startup_probe_fits_grid_and_cleans_the_sample() {
        let mut out = Vec::new();
        let now = Instant::now();
        for (cols, rows) in [(0, 0), (4, 2), (5, 1)] {
            let probe = Probe::begin(&mut out, cols, rows, u32::MAX, now).unwrap();
            assert!(!probe.supported());
            assert!(out.is_empty());
        }
        let mut probe = Probe::begin(&mut out, 5, 2, u32::MAX, now).unwrap();
        assert_eq!(
            out,
            b"\x1b7\x1b[1;1H\x1b[?6n\x1b]66;w=2; \x07\x1b[?6n\x1b]66;s=2; \x07\x1b[?6n\x1b[1;1H\x1b[4X\x1b8"
        );
        observe(&mut probe, b"\x1b[?1;1R\x1b[?1;3R\x1b[?1;5R", now);
        assert!(probe.supported());
    }

    #[test]
    fn expired_duplicate_and_out_of_order_reports_cannot_enable_scaling() {
        let now = Instant::now();
        let valid = b"\x1b[?3;4R\x1b[?3;6R\x1b[?3;8R";
        let mut probe = started(now);
        observe(&mut probe, b"\x1b[?3;4R\x1b[?3;6R", now);
        observe(&mut probe, b"\x1b[?3;8R", now + QUERY_TIMEOUT);
        observe(&mut probe, valid, now + QUERY_TIMEOUT);
        assert!(!probe.supported());

        let mut probe = started(now);
        observe(&mut probe, b"\x1b[?3;4R\x1b[?3;8R\x1b[?3;6R", now);
        observe(&mut probe, valid, now);
        assert!(!probe.supported());

        let mut probe = started(now);
        observe(&mut probe, b"\x1b[?3;4R\x1b[?3;4R\x1b[?3;6R\x1b[?3;8R", now);
        assert!(!probe.supported());
    }

    #[test]
    fn fragmented_reports_do_not_consume_function_keys_or_paste() {
        let now = Instant::now();
        let wire =
            b"a\x1b[?3;4R\x1b[1;2R\x1b[200~literal\x1b[?3;8R\x1b[201~\x1b[?3;6R\x1b[?3;8;1Rz";
        for split in 0..=wire.len() {
            let mut demux = ReplyDemux::default();
            let mut parser = InputParser::new();
            let mut probe = started(now);
            let mut input = Vec::new();
            for (chunk, more) in [(&wire[..split], true), (&wire[split..], false)] {
                for event in decode_input(&mut parser, demux.feed(chunk), more) {
                    match event {
                        ClientEvent::Reply(reply) if probe.consume(&reply, now) => {}
                        ClientEvent::Reply(reply) => {
                            let key = kitty_key(reply.strip_prefix(b"key;").unwrap()).unwrap();
                            assert_eq!(key.modifiers, 1); // Shift
                            input.push(key.key);
                        }
                        ClientEvent::Legacy(InputEvent::Key(key)) => {
                            input.push(key_event(key).text);
                        }
                        ClientEvent::Legacy(InputEvent::Paste(text)) => input.push(text),
                        _ => panic!("unexpected input"),
                    }
                }
            }
            assert_eq!(
                input,
                ["a", "F3", "literal\x1b[?3;8R", "z"],
                "split {split}"
            );
            assert!(probe.supported(), "split {split}");
        }
    }

    #[test]
    fn control_strings_cannot_forge_private_cpr_route() {
        let now = Instant::now();
        let mut probe = started(now);
        let mut demux = ReplyDemux::default();
        let wire =
            b"\x1b]scaled-text-cpr;3;4\x07\x1bPscaled-text-cpr;3;6\x1b\\\x1b_scaled-text-cpr;3;8\x1b\\";
        for part in demux.feed(wire) {
            let InputPart::Reply(reply) = part else {
                panic!("control string reached key input");
            };
            assert!(!probe.consume(&reply, now));
        }
        observe(&mut probe, b"\x1b[?3;6R\x1b[?3;8R", now);
        assert!(!probe.supported());
    }
}
