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

//! The KEY jack: a 3.5 mm stereo jack whose tip and ring are pulled to the
//! sleeve by whatever is plugged in, and what the radio does with them.
//!
//! - Keyer off (`KR0;`, or EX 012 KEYER TYPE = OFF): a straight key or an
//!   external keyer. The tip keys the transmitter directly; the ring is not
//!   used. A ring held to the sleeve is reported, because it is what a mono
//!   plug or a wiring fault looks like, and with the keyer on it would send
//!   dashes.
//! - Keyer on (`KR1;` and KEYER TYPE not OFF): a paddle. Tip is the dot
//!   paddle and ring the dash paddle (swapped by EX 013 KEYER DOT/DASH =
//!   REVERSE), and the radio's own keyer times the elements at the `KS`
//!   speed with the EX 014 CW WEIGHT dash:dot ratio. Closures on the tip
//!   are then reported, because an external keyer or a straight key
//!   plugged into a radio with its keyer on sends dots, not its own
//!   elements.
//!
//! Keyer modes modelled: BUG (automatic dots on the dot paddle, the dash
//! paddle keys directly), ELEKEY-A (iambic, no memory: the paddles are read
//! at the end of each element space), ELEKEY-B (iambic with paddle memory:
//! a paddle closed at any time during an element or its space sends its
//! element next, which gives the extra alternate element on release of a
//! squeeze). ELEKEY-Y and ACS are treated as ELEKEY-B; ACS's automatic
//! character spacing is not modelled. That keyer-off ignores the ring, and
//! that keyer on needs both `KR1` and a KEYER TYPE other than OFF, are this
//! model's reading, not checked against a radio.
//!
//! Pure logic, no I/O: times are milliseconds on the input's own clock.

use radio::Ft991aState;

/// Which contact of the jack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contact {
    Tip,
    Ring,
}

impl Contact {
    pub fn name(self) -> &'static str {
        match self {
            Contact::Tip => "tip",
            Contact::Ring => "ring",
        }
    }
}

/// How the radio reads the jack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyerMode {
    /// Keyer off: tip keys the transmitter.
    Straight,
    Bug,
    IambicA,
    IambicB,
}

impl KeyerMode {
    pub fn name(self) -> &'static str {
        match self {
            KeyerMode::Straight => "OFF",
            KeyerMode::Bug => "BUG",
            KeyerMode::IambicA => "ELEKEY-A",
            KeyerMode::IambicB => "ELEKEY-B",
        }
    }
}

/// The radio settings the jack depends on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyerSettings {
    pub mode: KeyerMode,
    /// EX 013 REVERSE: ring is dot, tip is dash.
    pub reverse: bool,
    /// `KS`, words per minute (PARIS): a dot is 1200 / wpm ms.
    pub wpm: u8,
    /// EX 014 CW WEIGHT, dash length in tenths of a dot (25-45).
    pub weight_tenths: u8,
}

impl KeyerSettings {
    pub fn from_state(state: &Ft991aState) -> Self {
        let mode = if !state.keyer_on {
            KeyerMode::Straight
        } else {
            match state.ex_keyer_type {
                1 => KeyerMode::Bug,
                2 => KeyerMode::IambicA,
                3..=5 => KeyerMode::IambicB,
                _ => KeyerMode::Straight,
            }
        };
        Self {
            mode,
            reverse: state.ex_keyer_dot_dash == 1,
            wpm: state.key_speed.clamp(4, 60),
            weight_tenths: state.ex_cw_weight.clamp(25, 45) as u8,
        }
    }

    pub fn dot_ms(&self) -> f64 {
        1200.0 / f64::from(self.wpm.max(1))
    }

    pub fn dash_ms(&self) -> f64 {
        self.dot_ms() * f64::from(self.weight_tenths) / 10.0
    }

    /// One line, e.g. `ELEKEY-B 20 WPM weight 3.0`.
    pub fn describe(&self) -> String {
        let rev = if self.reverse { " reversed" } else { "" };
        format!(
            "{}{rev} {} WPM weight {:.1}",
            self.mode.name(),
            self.wpm,
            f64::from(self.weight_tenths) / 10.0
        )
    }
}

impl Default for KeyerSettings {
    fn default() -> Self {
        Self {
            mode: KeyerMode::Straight,
            reverse: false,
            wpm: 20,
            weight_tenths: 30,
        }
    }
}

/// A change of the transmitter's keyed state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TxEdge {
    pub down: bool,
    pub at_ms: f64,
}

/// Something about the jack worth telling the person at the bench.
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    /// Ring closed with the keyer off.
    RingClosedKeyerOff { at_ms: f64 },
    /// Tip (or the dot paddle) closed with the keyer on.
    TipClosedKeyerOn { at_ms: f64, settings: KeyerSettings },
    /// The keyer settings changed.
    SettingsChanged { settings: KeyerSettings },
}

impl Notice {
    pub fn describe(&self) -> String {
        match self {
            Notice::RingClosedKeyerOff { at_ms } => format!(
                "JACK ring closed to sleeve t={at_ms:.1}ms with the keyer off: ignored, but \
                 this is a mono plug or a ring short, and with the keyer on it sends dashes"
            ),
            Notice::TipClosedKeyerOn { at_ms, settings } => format!(
                "JACK tip keyed t={at_ms:.1}ms with the radio's keyer on ({}): the radio times \
                 the elements itself; an external keyer needs KEYER TYPE OFF (EX012) or KR0",
                settings.describe()
            ),
            Notice::SettingsChanged { settings } => {
                format!("JACK keyer now {}", settings.describe())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    Mark { dash: bool, until: f64 },
    Space { until: f64 },
}

/// The jack and the radio's keyer behind it.
#[derive(Debug)]
pub struct Jack {
    settings: KeyerSettings,
    tip: bool,
    ring: bool,
    tx: bool,
    phase: Phase,
    last_dash: bool,
    mem_dot: bool,
    mem_dash: bool,
    /// One tip notice per settings change, not one per element.
    tip_noticed: bool,
}

impl Jack {
    /// A jack whose contacts are `tip` / `ring` (true = closed) now.
    pub fn new(tip: bool, ring: bool, settings: KeyerSettings) -> Self {
        Self {
            settings,
            tip,
            ring,
            tx: false,
            phase: Phase::Idle,
            last_dash: false,
            mem_dot: false,
            mem_dash: false,
            tip_noticed: false,
        }
    }

    pub fn settings(&self) -> KeyerSettings {
        self.settings
    }

    /// Whether the transmitter is keyed.
    pub fn tx(&self) -> bool {
        self.tx
    }

    /// Notices that hold from the start (a ring already closed).
    pub fn initial_notices(&self) -> Vec<Notice> {
        if self.ring && self.settings.mode == KeyerMode::Straight {
            vec![Notice::RingClosedKeyerOff { at_ms: 0.0 }]
        } else {
            Vec::new()
        }
    }

    /// Apply the radio's current settings at `at_ms`. A change ends any
    /// element in progress and restarts from the contacts as they are.
    pub fn set_settings(
        &mut self,
        settings: KeyerSettings,
        at_ms: f64,
        tx: &mut Vec<TxEdge>,
        notices: &mut Vec<Notice>,
    ) {
        if settings == self.settings {
            return;
        }
        self.poll(at_ms, tx);
        self.settings = settings;
        self.phase = Phase::Idle;
        self.mem_dot = false;
        self.mem_dash = false;
        self.tip_noticed = false;
        notices.push(Notice::SettingsChanged { settings });
        let want = settings.mode == KeyerMode::Straight && self.tip;
        if self.tx != want {
            self.emit(want, at_ms, tx);
        }
        if settings.mode != KeyerMode::Straight {
            self.start_next(at_ms, tx);
        }
    }

    /// A contact changed at `at_ms`.
    pub fn contact(
        &mut self,
        contact: Contact,
        down: bool,
        at_ms: f64,
        tx: &mut Vec<TxEdge>,
        notices: &mut Vec<Notice>,
    ) {
        self.poll(at_ms, tx);
        match contact {
            Contact::Tip => self.tip = down,
            Contact::Ring => self.ring = down,
        }
        let s = self.settings;
        if s.mode == KeyerMode::Straight {
            match contact {
                Contact::Tip => self.emit(down, at_ms, tx),
                Contact::Ring if down => notices.push(Notice::RingClosedKeyerOff { at_ms }),
                Contact::Ring => {}
            }
            return;
        }

        if contact == Contact::Tip && down && !self.tip_noticed {
            self.tip_noticed = true;
            notices.push(Notice::TipClosedKeyerOn { at_ms, settings: s });
        }
        let is_dash = (contact == Contact::Ring) != s.reverse;

        if s.mode == KeyerMode::Bug && is_dash {
            // The dash paddle of a bug is a straight key, unless dots run.
            if self.phase == Phase::Idle && self.tx != down {
                self.emit(down, at_ms, tx);
            }
            return;
        }
        if !down {
            return;
        }
        match self.phase {
            Phase::Idle => self.start_next(at_ms, tx),
            Phase::Mark { .. } | Phase::Space { .. } => {
                if s.mode == KeyerMode::IambicB {
                    if is_dash {
                        self.mem_dash = true;
                    } else {
                        self.mem_dot = true;
                    }
                }
            }
        }
    }

    /// Run the keyer up to `now_ms`, emitting the elements it sent.
    pub fn poll(&mut self, now_ms: f64, tx: &mut Vec<TxEdge>) {
        loop {
            match self.phase {
                Phase::Mark { until, .. } if until <= now_ms => {
                    self.emit(false, until, tx);
                    self.phase = Phase::Space {
                        until: until + self.settings.dot_ms(),
                    };
                }
                Phase::Space { until } if until <= now_ms => {
                    self.phase = Phase::Idle;
                    self.start_next(until, tx);
                }
                _ => break,
            }
        }
    }

    /// When the keyer next has something to do, if anything.
    pub fn next_deadline(&self) -> Option<f64> {
        match self.phase {
            Phase::Idle => None,
            Phase::Mark { until, .. } | Phase::Space { until } => Some(until),
        }
    }

    fn paddles(&self) -> (bool, bool) {
        if self.settings.reverse {
            (self.ring, self.tip)
        } else {
            (self.tip, self.ring)
        }
    }

    /// From idle at `at`: start the next element if a paddle (or the
    /// memory) asks for one.
    fn start_next(&mut self, at: f64, tx: &mut Vec<TxEdge>) {
        let s = self.settings;
        let (dot_paddle, dash_paddle) = self.paddles();
        let dot = dot_paddle || self.mem_dot;
        let dash = s.mode != KeyerMode::Bug && (dash_paddle || self.mem_dash);
        let next_dash = match (dot, dash) {
            (true, true) => !self.last_dash,
            (true, false) => false,
            (false, true) => true,
            (false, false) => return,
        };
        if next_dash {
            self.mem_dash = false;
        } else {
            self.mem_dot = false;
        }
        // A squeeze held as the element starts queues the other one (B).
        if s.mode == KeyerMode::IambicB && dot_paddle && dash_paddle {
            if next_dash {
                self.mem_dot = true;
            } else {
                self.mem_dash = true;
            }
        }
        let len = if next_dash { s.dash_ms() } else { s.dot_ms() };
        self.last_dash = next_dash;
        self.phase = Phase::Mark {
            dash: next_dash,
            until: at + len,
        };
        self.emit(true, at, tx);
    }

    fn emit(&mut self, down: bool, at_ms: f64, tx: &mut Vec<TxEdge>) {
        if self.tx != down {
            self.tx = down;
            tx.push(TxEdge { down, at_ms });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyer(mode: KeyerMode) -> KeyerSettings {
        KeyerSettings {
            mode,
            reverse: false,
            wpm: 20, // dot 60 ms
            weight_tenths: 30,
        }
    }

    /// Feed `(contact, down, t)` events, poll to `end`, return the marks as
    /// `(start, length)` pairs.
    fn run(s: KeyerSettings, events: &[(Contact, bool, f64)], end: f64) -> Vec<(f64, f64)> {
        let mut j = Jack::new(false, false, s);
        let mut tx = Vec::new();
        let mut n = Vec::new();
        for &(c, d, t) in events {
            j.contact(c, d, t, &mut tx, &mut n);
        }
        j.poll(end, &mut tx);
        let mut marks = Vec::new();
        let mut start = None;
        for e in tx {
            if e.down {
                start = Some(e.at_ms);
            } else if let Some(s0) = start.take() {
                marks.push((s0, e.at_ms - s0));
            }
        }
        marks
    }

    use Contact::{Ring, Tip};

    #[test]
    fn straight_tip_keys_directly() {
        let marks = run(
            keyer(KeyerMode::Straight),
            &[
                (Tip, true, 100.0),
                (Tip, false, 160.0),
                (Tip, true, 220.0),
                (Tip, false, 400.0),
            ],
            1000.0,
        );
        assert_eq!(marks, vec![(100.0, 60.0), (220.0, 180.0)]);
    }

    #[test]
    fn straight_ring_is_reported_not_keyed() {
        let mut j = Jack::new(false, false, keyer(KeyerMode::Straight));
        let (mut tx, mut n) = (Vec::new(), Vec::new());
        j.contact(Ring, true, 50.0, &mut tx, &mut n);
        assert!(tx.is_empty());
        assert_eq!(n, vec![Notice::RingClosedKeyerOff { at_ms: 50.0 }]);
    }

    #[test]
    fn ring_closed_at_start_is_reported() {
        let j = Jack::new(false, true, keyer(KeyerMode::Straight));
        assert_eq!(j.initial_notices().len(), 1);
        let j = Jack::new(false, true, keyer(KeyerMode::IambicB));
        assert!(j.initial_notices().is_empty());
    }

    #[test]
    fn held_dot_paddle_sends_dots() {
        // Held 300 ms: dots at 0, 120, 240, each 60 ms; the third starts
        // while the paddle is still closed, so it completes.
        let marks = run(
            keyer(KeyerMode::IambicA),
            &[(Tip, true, 0.0), (Tip, false, 300.0)],
            1000.0,
        );
        assert_eq!(marks, vec![(0.0, 60.0), (120.0, 60.0), (240.0, 60.0)]);
    }

    #[test]
    fn external_keyer_into_keyer_on_turns_a_dash_into_dots() {
        // A 180 ms element from an external keyer becomes two dots.
        let mut j = Jack::new(false, false, keyer(KeyerMode::IambicB));
        let (mut tx, mut n) = (Vec::new(), Vec::new());
        j.contact(Tip, true, 0.0, &mut tx, &mut n);
        j.contact(Tip, false, 180.0, &mut tx, &mut n);
        j.poll(1000.0, &mut tx);
        let downs = tx.iter().filter(|e| e.down).count();
        assert_eq!(downs, 2);
        assert!(matches!(n[0], Notice::TipClosedKeyerOn { .. }));
        assert_eq!(n.len(), 1, "one notice, not one per element");
    }

    #[test]
    fn dash_paddle_sends_weighted_dashes() {
        let mut s = keyer(KeyerMode::IambicA);
        s.weight_tenths = 35;
        let marks = run(s, &[(Ring, true, 0.0), (Ring, false, 100.0)], 1000.0);
        assert_eq!(marks.len(), 1);
        assert!((marks[0].1 - 210.0).abs() < 1e-9);
    }

    #[test]
    fn squeeze_alternates() {
        // Dot paddle first, then both held until 500: dot, dash, dot ...
        let marks = run(
            keyer(KeyerMode::IambicA),
            &[
                (Tip, true, 0.0),
                (Ring, true, 10.0),
                (Tip, false, 500.0),
                (Ring, false, 500.0),
            ],
            2000.0,
        );
        let lens: Vec<f64> = marks.iter().map(|m| m.1).collect();
        // dot 0-60, dash 120-300, dot 360-420, (space ends 480) dash 480-660
        assert_eq!(lens, vec![60.0, 180.0, 60.0, 180.0]);
    }

    #[test]
    fn mode_b_adds_the_alternate_element_after_release() {
        // Squeeze during a dash, both released before it ends.
        let events = [
            (Ring, true, 0.0),
            (Tip, true, 50.0),
            (Tip, false, 100.0),
            (Ring, false, 100.0),
        ];
        let a = run(keyer(KeyerMode::IambicA), &events, 1000.0);
        let b = run(keyer(KeyerMode::IambicB), &events, 1000.0);
        assert_eq!(a.iter().map(|m| m.1).collect::<Vec<_>>(), vec![180.0]);
        assert_eq!(b.iter().map(|m| m.1).collect::<Vec<_>>(), vec![180.0, 60.0]);
    }

    #[test]
    fn reverse_swaps_the_paddles() {
        let mut s = keyer(KeyerMode::IambicA);
        s.reverse = true;
        let marks = run(s, &[(Tip, true, 0.0), (Tip, false, 50.0)], 1000.0);
        assert_eq!(marks, vec![(0.0, 180.0)]);
    }

    #[test]
    fn bug_dash_paddle_is_a_straight_key() {
        let marks = run(
            keyer(KeyerMode::Bug),
            &[(Ring, true, 0.0), (Ring, false, 250.0)],
            1000.0,
        );
        assert_eq!(marks, vec![(0.0, 250.0)]);
    }

    #[test]
    fn switching_the_keyer_off_ends_the_element() {
        let mut j = Jack::new(false, false, keyer(KeyerMode::IambicB));
        let (mut tx, mut n) = (Vec::new(), Vec::new());
        j.contact(Tip, true, 0.0, &mut tx, &mut n);
        j.set_settings(keyer(KeyerMode::Straight), 30.0, &mut tx, &mut n);
        // Still closed with the keyer off: keyed straight through.
        assert!(j.tx());
        j.contact(Tip, false, 90.0, &mut tx, &mut n);
        assert!(!j.tx());
        assert!(n
            .iter()
            .any(|x| matches!(x, Notice::SettingsChanged { .. })));
    }

    #[test]
    fn settings_from_state() {
        let mut st = radio::Ft991aRadio::new().state().clone();
        assert_eq!(KeyerSettings::from_state(&st).mode, KeyerMode::Straight);
        st.keyer_on = true;
        st.ex_keyer_type = 0;
        assert_eq!(KeyerSettings::from_state(&st).mode, KeyerMode::Straight);
        st.ex_keyer_type = 3;
        st.key_speed = 25;
        let s = KeyerSettings::from_state(&st);
        assert_eq!(s.mode, KeyerMode::IambicB);
        assert_eq!(s.dot_ms(), 48.0);
    }
}
