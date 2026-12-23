// Copyright 2026 Matt Franklin
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! KEY jack input, for bench testing a keying interface: the tip on the
//! CTS line, or the tip and ring from a key probe. What the radio makes of
//! the contacts is in [`crate::jack`].
//!
//! The real radio has a KEY jack; a USB-serial adapter has no such thing,
//! but its CTS input makes a convenient stand-in. Wire the keying circuit
//! (contact closure, open-collector or optocoupler output) between the
//! adapter's CTS pin and GND: pulling CTS low is reported by the driver as
//! "CTS asserted", which this module treats as key down.
//!
//! Only available with a physical port (`--port <device>`); a PTY has no
//! modem-control input lines. Disable with `--no-key-cts`.
//!
//! CTS changes reach the host only as fast as the adapter reports them
//! (every 16 ms by default on FTDI parts), which is too coarse to judge CW
//! timing. For exact timing use a key probe instead (`--key-port <device>`,
//! see `tools/key-probe`): a microcontroller that timestamps each edge of
//! both the tip and the ring in hardware and sends the times over USB
//! serial. The emulator then uses the probe's timestamps, so USB and host
//! latency drop out of the durations. The CTS input has no ring; it is
//! reported as open.

use std::io::{BufRead, BufReader, ErrorKind};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serialport::SerialPort;

pub use crate::jack::Contact;

/// How often the CTS line is sampled.
pub const POLL_INTERVAL: Duration = Duration::from_millis(1);

/// One change of a jack contact.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyEdge {
    /// Which contact moved.
    pub contact: Contact,
    /// `true` for closed to the sleeve (key down), `false` for open.
    pub down: bool,
    /// Monotonic time of the edge, in ms since sampling started.
    pub at_ms: f64,
    /// How long the line was in the previous state, in ms. `None` for the
    /// first edge, whose previous state began before sampling did.
    pub prev_ms: Option<f64>,
}

impl KeyEdge {
    /// One-line human-readable description, e.g.
    /// `KEY tip  down t=1234.5ms (up 60.2ms)`.
    pub fn describe(&self) -> String {
        let state = if self.down { "down" } else { "up  " };
        let prev = if self.down { "up" } else { "down" };
        let c = match self.contact {
            Contact::Tip => "tip ",
            Contact::Ring => "ring",
        };
        match self.prev_ms {
            Some(d) => format!("KEY {c} {state} t={:.1}ms ({prev} {d:.1}ms)", self.at_ms),
            None => format!("KEY {c} {state} t={:.1}ms", self.at_ms),
        }
    }
}

/// Turns a stream of samples of one contact into edges. Pure logic, no I/O.
#[derive(Debug)]
pub struct KeyEdgeTracker {
    contact: Contact,
    state: Option<bool>,
    last_edge: Option<Duration>,
}

impl Default for KeyEdgeTracker {
    fn default() -> Self {
        Self::for_contact(Contact::Tip)
    }
}

impl KeyEdgeTracker {
    /// A tracker for the tip.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn for_contact(contact: Contact) -> Self {
        Self {
            contact,
            state: None,
            last_edge: None,
        }
    }

    /// Feed one sample taken at `now` (time since sampling started).
    ///
    /// The first sample only sets the initial state and returns `None`.
    /// Later samples return an edge when the state changes.
    pub fn update(&mut self, down: bool, now: Duration) -> Option<KeyEdge> {
        match self.state {
            None => {
                self.state = Some(down);
                None
            }
            Some(s) if s == down => None,
            Some(_) => {
                let prev_ms = self.last_edge.map(|t| ms(now.saturating_sub(t)));
                self.state = Some(down);
                self.last_edge = Some(now);
                Some(KeyEdge {
                    contact: self.contact,
                    down,
                    at_ms: ms(now),
                    prev_ms,
                })
            }
        }
    }

    /// Current state, if at least one sample has been seen.
    pub fn state(&self) -> Option<bool> {
        self.state
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// The jack's contacts at one moment (`true` = closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JackContacts {
    pub tip: bool,
    pub ring: bool,
}

/// Start sampling `port`'s CTS line (the tip) on its own thread.
///
/// Returns the initial contacts (ring always open) and a receiver of edges.
/// `port` should be a `try_clone()` of the port the emulator talks CAT on;
/// reading modem lines does not disturb the data stream. The thread ends
/// when the receiver is dropped or the line can no longer be read.
pub fn spawn_cts_monitor(
    mut port: Box<dyn SerialPort>,
) -> Result<(JackContacts, Receiver<KeyEdge>), serialport::Error> {
    let start = Instant::now();
    let mut tracker = KeyEdgeTracker::new();
    let initial = port.read_clear_to_send()?;
    tracker.update(initial, start.elapsed());

    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("key-cts".into())
        .spawn(move || loop {
            thread::sleep(POLL_INTERVAL);
            let down = match port.read_clear_to_send() {
                Ok(v) => v,
                Err(_) => break,
            };
            if let Some(edge) = tracker.update(down, start.elapsed()) {
                if tx.send(edge).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| serialport::Error::new(serialport::ErrorKind::Unknown, e.to_string()))?;
    Ok((
        JackContacts {
            tip: initial,
            ring: false,
        },
        rx,
    ))
}

/// One line from a key probe (`tools/key-probe`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProbeLine {
    /// `H key-probe <version> D|U [D|U]`: sent on each connect, with the
    /// tip and ring now. A probe with no ring input sends only the tip.
    Hello {
        version: u32,
        contacts: JackContacts,
    },
    /// `D <us>`: tip closed at `<us>` microseconds since the probe started.
    Down(u64),
    /// `U <us>`: tip opened.
    Up(u64),
    /// `RD <us>`: ring closed.
    RingDown(u64),
    /// `RU <us>`: ring opened.
    RingUp(u64),
    /// `G <n>`: total pulses shorter than the probe's glitch limit so far.
    Glitches(u32),
}

/// Parse one probe line (without or with its line ending). `None` for
/// anything else.
pub fn parse_probe_line(line: &str) -> Option<ProbeLine> {
    let mut parts = line.split_ascii_whitespace();
    let tag = parts.next()?;
    let line = match tag {
        "H" => {
            if parts.next()? != "key-probe" {
                return None;
            }
            let version = parts.next()?.parse().ok()?;
            let state = |s: &str| match s {
                "D" => Some(true),
                "U" => Some(false),
                _ => None,
            };
            let tip = state(parts.next()?)?;
            let ring = match parts.next() {
                Some(s) => state(s)?,
                None => false,
            };
            ProbeLine::Hello {
                version,
                contacts: JackContacts { tip, ring },
            }
        }
        "D" => ProbeLine::Down(parts.next()?.parse().ok()?),
        "U" => ProbeLine::Up(parts.next()?.parse().ok()?),
        "RD" => ProbeLine::RingDown(parts.next()?.parse().ok()?),
        "RU" => ProbeLine::RingUp(parts.next()?.parse().ok()?),
        "G" => ProbeLine::Glitches(parts.next()?.parse().ok()?),
        _ => return None,
    };
    match parts.next() {
        None => Some(line),
        Some(_) => None,
    }
}

/// How long to wait for the probe's `H` line after opening it.
pub const PROBE_HELLO_TIMEOUT: Duration = Duration::from_secs(3);

/// Open a key probe at `path` and read its edges on their own thread.
///
/// Returns the initial contacts and a receiver of edges, timed by the
/// probe's own clock. Glitch counts are reported on stderr. The thread ends
/// when the receiver is dropped or the probe goes away.
pub fn spawn_probe_monitor(
    path: &str,
) -> Result<(JackContacts, Receiver<KeyEdge>), serialport::Error> {
    let port = serialport::new(path, 115_200)
        .timeout(Duration::from_millis(200))
        .open()?;
    let mut reader = BufReader::new(port);
    let mut buf = String::new();
    let deadline = Instant::now() + PROBE_HELLO_TIMEOUT;
    let initial = loop {
        if Instant::now() >= deadline {
            return Err(serialport::Error::new(
                serialport::ErrorKind::Unknown,
                format!("no key-probe greeting from {path}"),
            ));
        }
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) => {}
            Ok(_) => {
                if let Some(ProbeLine::Hello { contacts, .. }) = parse_probe_line(&buf) {
                    break contacts;
                }
            }
            Err(e) if e.kind() == ErrorKind::TimedOut => {}
            Err(e) => return Err(e.into()),
        }
    };

    let start = |c: JackContacts| {
        let mut tip = KeyEdgeTracker::for_contact(Contact::Tip);
        let mut ring = KeyEdgeTracker::for_contact(Contact::Ring);
        tip.update(c.tip, Duration::ZERO);
        ring.update(c.ring, Duration::ZERO);
        (tip, ring)
    };
    let (mut tip, mut ring) = start(initial);
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("key-probe".into())
        .spawn(move || loop {
            buf.clear();
            match reader.read_line(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::TimedOut => continue,
                Err(_) => break,
            }
            let edge = match parse_probe_line(&buf) {
                Some(ProbeLine::Down(us)) => tip.update(true, Duration::from_micros(us)),
                Some(ProbeLine::Up(us)) => tip.update(false, Duration::from_micros(us)),
                Some(ProbeLine::RingDown(us)) => ring.update(true, Duration::from_micros(us)),
                Some(ProbeLine::RingUp(us)) => ring.update(false, Duration::from_micros(us)),
                Some(ProbeLine::Glitches(n)) => {
                    eprintln!("key probe: {n} glitches (pulses under 200 us) so far");
                    None
                }
                // The probe reconnected: start over from the state it reports.
                Some(ProbeLine::Hello { contacts, .. }) => {
                    (tip, ring) = start(contacts);
                    None
                }
                None => None,
            };
            if let Some(edge) = edge {
                if tx.send(edge).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| serialport::Error::new(serialport::ErrorKind::Unknown, e.to_string()))?;
    Ok((initial, rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_lines_parse() {
        assert_eq!(
            parse_probe_line("H key-probe 0 U\n"),
            Some(ProbeLine::Hello {
                version: 0,
                contacts: JackContacts {
                    tip: false,
                    ring: false
                }
            })
        );
        assert_eq!(
            parse_probe_line("H key-probe 3 D U"),
            Some(ProbeLine::Hello {
                version: 3,
                contacts: JackContacts {
                    tip: true,
                    ring: false
                }
            })
        );
        assert_eq!(
            parse_probe_line("H key-probe 0 U D\n"),
            Some(ProbeLine::Hello {
                version: 0,
                contacts: JackContacts {
                    tip: false,
                    ring: true
                }
            })
        );
        assert_eq!(parse_probe_line("RD 42\n"), Some(ProbeLine::RingDown(42)));
        assert_eq!(parse_probe_line("RU 43"), Some(ProbeLine::RingUp(43)));
        assert_eq!(
            parse_probe_line("D 1234567\n"),
            Some(ProbeLine::Down(1_234_567))
        );
        assert_eq!(
            parse_probe_line("U 18446744073709551615\r\n"),
            Some(ProbeLine::Up(u64::MAX))
        );
        assert_eq!(parse_probe_line("G 7\n"), Some(ProbeLine::Glitches(7)));
    }

    #[test]
    fn probe_junk_is_ignored() {
        for s in [
            "",
            "\n",
            "X 1",
            "D",
            "D -1",
            "D 12x",
            "U 1 2",
            "H other 0 D",
            "H key-probe 0 X",
            "H key-probe 0 D X",
            "H key-probe 0 D U U",
            "RD",
            "RX 1",
            "G",
        ] {
            assert_eq!(parse_probe_line(s), None, "{s:?}");
        }
    }

    #[test]
    fn probe_timestamps_give_exact_durations() {
        let mut k = KeyEdgeTracker::new();
        k.update(false, Duration::ZERO);
        let lines = ["D 1000000", "U 1048000", "D 1096000", "U 1240000"];
        let edges: Vec<KeyEdge> = lines
            .iter()
            .filter_map(|l| match parse_probe_line(l)? {
                ProbeLine::Down(us) => k.update(true, Duration::from_micros(us)),
                ProbeLine::Up(us) => k.update(false, Duration::from_micros(us)),
                _ => None,
            })
            .collect();
        assert_eq!(edges.len(), 4);
        assert_eq!(edges[1].prev_ms, Some(48.0)); // 25 WPM dit
        assert_eq!(edges[2].prev_ms, Some(48.0));
        assert_eq!(edges[3].prev_ms, Some(144.0)); // dah
    }

    fn t(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn first_sample_sets_state_without_an_edge() {
        let mut k = KeyEdgeTracker::new();
        assert_eq!(k.update(false, t(0)), None);
        assert_eq!(k.state(), Some(false));
    }

    #[test]
    fn steady_samples_give_no_edges() {
        let mut k = KeyEdgeTracker::new();
        k.update(false, t(0));
        for i in 1..50 {
            assert_eq!(k.update(false, t(i)), None);
        }
    }

    #[test]
    fn first_edge_has_no_previous_duration() {
        let mut k = KeyEdgeTracker::new();
        k.update(false, t(0));
        let e = k.update(true, t(100)).unwrap();
        assert!(e.down);
        assert_eq!(e.at_ms, 100.0);
        assert_eq!(e.prev_ms, None);
    }

    #[test]
    fn durations_measure_the_state_just_ended() {
        let mut k = KeyEdgeTracker::new();
        k.update(false, t(0));
        k.update(true, t(100)); // down
        let up = k.update(false, t(160)).unwrap(); // dit of 60 ms
        assert!(!up.down);
        assert_eq!(up.prev_ms, Some(60.0));
        let down = k.update(true, t(220)).unwrap(); // 60 ms gap
        assert!(down.down);
        assert_eq!(down.prev_ms, Some(60.0));
        let up = k.update(false, t(400)).unwrap(); // dah of 180 ms
        assert_eq!(up.prev_ms, Some(180.0));
    }

    #[test]
    fn describe_reads_well() {
        let e = KeyEdge {
            contact: Contact::Tip,
            down: false,
            at_ms: 160.0,
            prev_ms: Some(60.0),
        };
        assert_eq!(e.describe(), "KEY tip  up   t=160.0ms (down 60.0ms)");
        let e = KeyEdge {
            contact: Contact::Ring,
            down: true,
            at_ms: 100.0,
            prev_ms: None,
        };
        assert_eq!(e.describe(), "KEY ring down t=100.0ms");
    }
}
