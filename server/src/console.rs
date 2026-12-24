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

//! This radio, as the console protocol sees it.
//!
//! The seam `cat_rigctl::run_with_native` asks for: read the radio's whole
//! state in one go, and apply a command the capability set has already
//! accepted. Everything above it — the handshake, validation, spectrum and
//! audio pumps, framing — is `cat-native`'s and is not restated per radio.
//!
//! # One read, not five
//!
//! `IF;` carries the dial, the mode, TX state, the clarifier and the
//! memory channel together, and that is the whole reason to prefer it: a
//! console assembling those from five separate reads would be describing
//! five different moments as though they were one.

use cat_native::{Command, MeterKind, MeterSample, RadioState};
use cat_rigctl::native_bridge::NativeRadio;
use cat_transport_core::{CatSession, TransportError};
use radio::capabilities::{from_mode, to_mode};
use radio::{Frequency, Ft991a};

/// This radio, as the console protocol sees it.
pub struct ConsoleFt991a<S: CatSession>(pub Ft991a<S>);

#[async_trait::async_trait(?Send)]
impl<S> NativeRadio for ConsoleFt991a<S>
where
    S: CatSession<Error = TransportError>,
{
    async fn state(&mut self) -> Option<RadioState> {
        let info = self.0.get_information().await.ok()?;
        let mode = radio::Mode::try_from(info.mode).ok()?;

        // The S-meter is its own command, and the one field that moves
        // fast enough to be worth a second round trip. A failed read drops
        // the meter rather than the whole state: a console can draw a dash
        // for one meter, and can do nothing useful with a frequency it did
        // not get.
        let meters = match self.0.get_smeter().await {
            Ok(raw) => vec![MeterSample {
                kind: MeterKind::S,
                raw: u16::from(raw),
            }],
            Err(_) => Vec::new(),
        };

        // `IF` does not carry TX state on this radio -- `TX;` does, and it
        // distinguishes *this session* keying from the front panel or a
        // footswitch keying. Both are transmitting as far as a console is
        // concerned, and a console that showed RX while the operator held
        // the mic would be worse than one that showed nothing.
        //
        // Only a clean `TX0` is "receiving". A read that fails or comes
        // back garbled says nothing about the key, and a client that
        // refuses changes while the radio transmits must not be told it is
        // safe to make one: unknown is reported as transmitting.
        let transmitting = !matches!(self.0.get_tx_state().await, Ok(radio::TxState::Off));

        // `select` 0-1 are the VFOs; 2 and up are memory and QMB. A
        // channel number is only meaningful in the first case, and
        // reporting one in VFO mode would have a console highlight a
        // memory the radio is not on.
        let memory_channel = (info.select >= 2).then_some(u16::from(info.channel));

        Some(RadioState {
            vfo_a_hz: info.frequency_hz,
            // `IF` carries one frequency: whichever VFO is active.
            // Reporting it as B as well would be inventing a reading, so B
            // mirrors A until there is a real read for it.
            vfo_b_hz: info.frequency_hz,
            mode: from_mode(mode),
            // Split on this radio is which VFO transmits, which `IF` does
            // not report. Read separately rather than guessed.
            split: self.0.get_tx_vfo().await.map(|v| v != 0).unwrap_or(false),
            transmitting,
            memory_channel,
            // The clarifier is not IF shift: it offsets the receive
            // frequency, where IF shift moves the passband. Reporting one
            // as the other would put a number in a cell that means
            // something else.
            if_shift_hz: None,
            filter_width_hz: None,
            meters,
            // This radio's console does not read the occasional-settings
            // block. `None` says so; a console draws dashes rather than
            // its own struct defaults.
            levels: None,
            // No CW over CAT on this radio (capabilities declare `cw: None`).
            cw: None,
        })
    }

    async fn apply(&mut self, command: &Command) -> Result<(), String> {
        let result = match command {
            Command::SetFrequency { vfo: 0, hz } | Command::Retune { hz } => {
                match Frequency::new(*hz) {
                    Ok(f) => self.0.set_vfo_a(f).await,
                    Err(e) => return Err(e.to_string()),
                }
            }
            Command::SetFrequency { hz, .. } => match Frequency::new(*hz) {
                Ok(f) => self.0.set_vfo_b(f).await,
                Err(e) => return Err(e.to_string()),
            },
            Command::SetMode { mode } => match to_mode(*mode) {
                Some(m) => self.0.set_mode(m).await,
                None => return Err("this radio has no such mode".to_string()),
            },
            // Split is which VFO transmits: `FT1` puts TX on VFO B, `FT0`
            // returns it to A.
            Command::SetSplit { enabled } => self.0.set_tx_vfo(u8::from(*enabled)).await,
            Command::SetMemoryChannel { channel } => match u8::try_from(*channel) {
                Ok(c) => self.0.set_memory_channel(c).await,
                Err(_) => return Err("memory channel out of range".to_string()),
            },
            // Reads are answered from the published state, never sent.
            Command::ReadMeter { .. } | Command::ReadState | Command::ReadDevices => return Ok(()),
            // Never reaches here: `NativeShared::apply` handles an attach
            // against its device directory and does not queue it. Kept
            // explicit rather than swept into a `_` arm, so the next
            // command added to the protocol fails to compile here instead
            // of being silently accepted and ignored.
            Command::AttachDevice { .. } => {
                return Err("a device attach is not a CAT command".to_string())
            }
            Command::SetIfShift { .. } | Command::SetFilterWidth { .. } => {
                return Err("not wired to CAT on this radio yet".to_string())
            }
            // CW control (radio-cat-rs ADR 0023) is not offered: this radio
            // declares `cw: None`, so `cat_rigctl` refuses these before they
            // reach the queue. Listed rather than swept into a `_` arm for
            // the same reason as `AttachDevice`.
            Command::SetKeyerSpeed { .. }
            | Command::ArmCwTransmit { .. }
            | Command::SendCwText { .. }
            | Command::AbortCw
            | Command::DisarmCw => return Err("no CW control on this radio yet".to_string()),
        };
        result.map_err(|e| e.to_string())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use cat_transport_core::test_support::{Exchange, ScriptedCatSession};

    /// `state()` with the `TX;` answer given; every other read answers as
    /// a radio on 20 m USB, VFO-A transmitting (`IF` laid out as in
    /// `rigctl_radio`'s tests, CAT reference p.16).
    async fn transmitting_with(tx_answer: &str) -> bool {
        let session = ScriptedCatSession::with_script(vec![
            Exchange::new("IF;", "IF000014074000+000000200000;"),
            Exchange::new("SM0;", "SM0050;"),
            Exchange::new("TX;", tx_answer),
            Exchange::new("FT;", "FT0;"),
        ]);
        let mut radio = ConsoleFt991a(radio::Ft991a::new(session));
        radio
            .state()
            .await
            .expect("the rest of the state reads")
            .transmitting
    }

    #[monoio::test(driver = "legacy")]
    async fn only_a_clean_tx0_reads_as_receiving() {
        assert!(!transmitting_with("TX0;").await);
        assert!(transmitting_with("TX1;").await);
        assert!(transmitting_with("TX2;").await);
        // A byte lost on the line, or an answer that never came.
        assert!(transmitting_with("T0;").await);
        assert!(transmitting_with("TX9;").await);
        assert!(transmitting_with("").await);
    }
}
