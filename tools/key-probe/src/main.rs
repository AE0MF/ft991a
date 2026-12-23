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

//! Key probe: timestamps the two contacts of a 3.5 mm key jack (tip and
//! ring) on an nRF52840 Pro Micro and reports each edge over USB serial
//! (CDC-ACM), for bench testing a keying interface against the emulator
//! (`emulator --key-port <dev>`).
//!
//! Inputs, each with the internal pull-up. A contact or an optocoupler
//! output pulling one to GND (the jack's sleeve) closes it:
//! - pad 017 (P0.17): tip (straight key or external keyer; dot paddle)
//! - pad 020 (P0.20): ring (dash paddle; left open by a straight key)
//!
//! Timing is done in hardware, so USB and host latency never touch it:
//! GPIOTE raises an event on every edge, and PPI routes that event to
//! TIMER0 (free-running at 1 MHz; CAPTURE[0] latches the tip's latest edge
//! time, CAPTURE[2] the ring's) and to a counter per contact (TIMER1 tip,
//! TIMER2 ring) that counts edges. The firmware only reads them back.
//!
//! Output, one ASCII line per item, `\n` terminated:
//! - `H key-probe 0 <tip> <ring>`  each time the host opens the port (DTR raised):
//!   version, then each contact now, `D` (closed) or `U` (open)
//! - `D <us>` / `U <us>`      tip closed / opened at `<us>` microseconds
//!   since boot
//! - `RD <us>` / `RU <us>`    ring closed / opened
//! - `G <n>`                  total glitches since boot on both contacts:
//!   pulses shorter than 200 us, which are not reported as edges
//!
//! Opening the port at 1200 baud and closing it restarts into the UF2
//! bootloader, so the board can be reflashed without touching RST.
#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_executor::Spawner;
use embassy_futures::select::{select, select3, Either};
use embassy_nrf::gpio::Pull;
use embassy_nrf::gpiote::{InputChannel, InputChannelPolarity};
use embassy_nrf::ppi::Ppi;
use embassy_nrf::timer::{Frequency, Timer};
use embassy_nrf::usb::vbus_detect::{self, HardwareVbusDetect};
use embassy_nrf::usb::Driver;
use embassy_nrf::{bind_interrupts, config, peripherals, usb, Peri};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::Duration;
use embassy_usb::class::cdc_acm::{CdcAcmClass, State};
use embassy_usb::UsbDevice;
use static_cell::StaticCell;

bind_interrupts!(struct Irqs {
    USBD => usb::InterruptHandler<peripherals::USBD>;
    CLOCK_POWER => vbus_detect::InterruptHandler;
});

type UsbDriver = Driver<'static, HardwareVbusDetect>;

/// Version reported in the `H` line.
const VERSION: u32 = 0;
/// Pulses shorter than this are glitches, not edges.
const GLITCH_US: u64 = 200;

#[derive(Clone, Copy)]
enum Line {
    /// A contact moved: `ring` false for the tip; `down` true for closed.
    Edge {
        ring: bool,
        down: bool,
        at: u64,
    },
    Glitches(u32),
}

/// Edges for the host. Dropped while no host is listening.
static LINES: Channel<CriticalSectionRawMutex, Line, 64> = Channel::new();
/// Contact states as last reported, for the `H` line.
static TIP_DOWN: AtomicBool = AtomicBool::new(false);
static RING_DOWN: AtomicBool = AtomicBool::new(false);

/// Extends TIMER0's 32-bit microsecond count (wraps every 71 min) to u64.
/// Fed at least once a second, so it never misses a wrap.
struct Clock {
    last: u32,
    base: u64,
}

impl Clock {
    fn extend(&mut self, now: u32) -> u64 {
        self.base += u64::from(now.wrapping_sub(self.last));
        self.last = now;
        self.base
    }
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let mut cfg = config::Config::default();
    // USB needs the 64 MHz crystal; the 32 kHz clock (embassy-time) runs from
    // the internal RC, which every board has.
    cfg.hfclk_source = config::HfclkSource::ExternalXtal;
    cfg.lfclk_source = config::LfclkSource::InternalRC;
    let p = embassy_nrf::init(cfg);

    let driver = Driver::new(p.USBD, Irqs, HardwareVbusDetect::new(Irqs));
    spawner.spawn(usb_task(driver, serial(device_id())).unwrap());

    probe(
        p.TIMER0,
        p.TIMER1,
        p.TIMER2,
        p.GPIOTE_CH0,
        p.GPIOTE_CH1,
        p.PPI_CH0,
        p.PPI_CH1,
        p.P0_17,
        p.P0_20,
    )
    .await
}

/// One jack contact: its GPIOTE channel, its edge counter, which TIMER0
/// capture register latches its edge times, and its state as reported.
struct Contact<'d> {
    ring: bool,
    ch: InputChannel<'d>,
    counter: Timer<'d>,
    cc: usize,
    seen: u32,
    down: bool,
}

impl Contact<'_> {
    fn publish(&self) {
        let flag = if self.ring { &RING_DOWN } else { &TIP_DOWN };
        flag.store(self.down, Ordering::Relaxed);
    }

    fn moved(&self) -> bool {
        self.counter.cc(1).capture() != self.seen
    }

    /// After the glitch wait: compare the edge count with what was seen and
    /// report an edge, timed at `edge` (a TIMER0 capture), if the contact
    /// settled in its other state. Returns the number of glitches found.
    fn settle(&mut self, edge: u32, now: u64, now32: u32) -> u32 {
        let count = self.counter.cc(1).capture();
        let level = self.ch.pin().is_low();
        let edges = count.wrapping_sub(self.seen);
        self.seen = count;
        if level == self.down {
            // Back where it was: every edge was part of a short pulse.
            edges / 2
        } else {
            let at = now - u64::from(now32.wrapping_sub(edge));
            self.down = level;
            self.publish();
            let _ = LINES.try_send(Line::Edge {
                ring: self.ring,
                down: level,
                at,
            });
            edges.saturating_sub(1) / 2
        }
    }
}

/// Watches both contacts forever.
#[allow(clippy::too_many_arguments)]
async fn probe(
    t0: Peri<'static, peripherals::TIMER0>,
    t1: Peri<'static, peripherals::TIMER1>,
    t2: Peri<'static, peripherals::TIMER2>,
    gpiote_tip: Peri<'static, peripherals::GPIOTE_CH0>,
    gpiote_ring: Peri<'static, peripherals::GPIOTE_CH1>,
    ppi_tip: Peri<'static, peripherals::PPI_CH0>,
    ppi_ring: Peri<'static, peripherals::PPI_CH1>,
    tip_pin: Peri<'static, peripherals::P0_17>,
    ring_pin: Peri<'static, peripherals::P0_20>,
) -> ! {
    let clock_timer = Timer::new(t0);
    clock_timer.set_frequency(Frequency::F1MHz);
    clock_timer.clear();
    clock_timer.start();
    let tip_counter = Timer::new_counter(t1);
    tip_counter.clear();
    tip_counter.start();
    let ring_counter = Timer::new_counter(t2);
    ring_counter.clear();
    ring_counter.start();

    let tip_ch = InputChannel::new(gpiote_tip, tip_pin, Pull::Up, InputChannelPolarity::Toggle);
    let ring_ch = InputChannel::new(
        gpiote_ring,
        ring_pin,
        Pull::Up,
        InputChannelPolarity::Toggle,
    );
    let mut ppi_t = Ppi::new_one_to_two(
        ppi_tip,
        tip_ch.event_in(),
        clock_timer.cc(0).task_capture(),
        tip_counter.task_count(),
    );
    ppi_t.enable();
    let mut ppi_r = Ppi::new_one_to_two(
        ppi_ring,
        ring_ch.event_in(),
        clock_timer.cc(2).task_capture(),
        ring_counter.task_count(),
    );
    ppi_r.enable();

    // CC[1] of each timer is a "read now" register; CC[0] / CC[2] of TIMER0
    // hold the time of the tip's / ring's latest edge.
    let mut clock = Clock {
        last: clock_timer.cc(1).capture(),
        base: 0,
    };
    clock.base = u64::from(clock.last);

    let mut tip = Contact {
        ring: false,
        down: tip_ch.pin().is_low(),
        seen: tip_counter.cc(1).capture(),
        ch: tip_ch,
        counter: tip_counter,
        cc: 0,
    };
    let mut ring = Contact {
        ring: true,
        down: ring_ch.pin().is_low(),
        seen: ring_counter.cc(1).capture(),
        ch: ring_ch,
        counter: ring_counter,
        cc: 2,
    };
    tip.publish();
    ring.publish();
    let mut glitches: u32 = 0;

    loop {
        // The counts catch any edge the waits miss; the timeout keeps the
        // clock extension fed.
        let _ = select3(
            tip.ch.wait(),
            ring.ch.wait(),
            embassy_time::Timer::after(Duration::from_secs(1)),
        )
        .await;
        clock.extend(clock_timer.cc(1).capture());
        let tip_moved = tip.moved();
        let ring_moved = ring.moved();
        if !tip_moved && !ring_moved {
            continue;
        }
        // Times of the edges that woke us, before any later edge overwrites them.
        let tip_edge = clock_timer.cc(tip.cc).read();
        let ring_edge = clock_timer.cc(ring.cc).read();

        // Let a glitch finish, then see where each contact settled.
        embassy_time::Timer::after(Duration::from_micros(GLITCH_US)).await;
        let now32 = clock_timer.cc(1).capture();
        let now = clock.extend(now32);
        let mut extra = 0;
        if tip_moved {
            extra += tip.settle(tip_edge, now, now32);
        }
        if ring_moved {
            extra += ring.settle(ring_edge, now, now32);
        }
        if extra > 0 {
            glitches = glitches.wrapping_add(extra);
            let _ = LINES.try_send(Line::Glitches(glitches));
        }
    }
}

#[embassy_executor::task]
async fn usb_task(driver: UsbDriver, serial: &'static str) {
    // pid.codes test VID/PID, for bench use only.
    let mut config = embassy_usb::Config::new(0x1209, 0x0001);
    config.manufacturer = Some("bench");
    config.product = Some("key-probe");
    config.serial_number = Some(serial);
    config.max_power = 100;
    config.max_packet_size_0 = 64;

    static CONFIG_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static BOS_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static CONTROL_BUF: StaticCell<[u8; 64]> = StaticCell::new();
    static STATE: StaticCell<State> = StaticCell::new();
    let mut builder = embassy_usb::Builder::new(
        driver,
        config,
        CONFIG_DESC.init([0; 256]),
        BOS_DESC.init([0; 256]),
        &mut [],
        CONTROL_BUF.init([0; 64]),
    );
    let class = CdcAcmClass::new(&mut builder, STATE.init(State::new()), 64);
    let mut device: UsbDevice<'static, UsbDriver> = builder.build();

    let writer = async {
        let (mut tx, _rx, control) = class.split_with_control();
        let mut buf = [0u8; 32];
        loop {
            tx.wait_connection().await;
            // Each host session starts when the host opens the port, which
            // raises DTR; USB stays configured between sessions, so the
            // greeting is tied to DTR, not to the connection.
            'session: loop {
                while !control.dtr() {
                    control.control_changed().await;
                }
                // Drop anything queued while nobody was listening.
                while LINES.try_receive().is_ok() {}
                let n = hello(
                    &mut buf,
                    TIP_DOWN.load(Ordering::Relaxed),
                    RING_DOWN.load(Ordering::Relaxed),
                );
                if tx.write_packet(&buf[..n]).await.is_err() {
                    break 'session;
                }
                loop {
                    match select(LINES.receive(), control.control_changed()).await {
                        Either::First(line) => {
                            let n = format(&mut buf, line);
                            if tx.write_packet(&buf[..n]).await.is_err() {
                                break 'session;
                            }
                        }
                        Either::Second(()) => {
                            if !control.dtr() {
                                if tx.line_coding().data_rate() == 1200 {
                                    enter_bootloader();
                                }
                                continue 'session;
                            }
                        }
                    }
                }
            }
        }
    };
    embassy_futures::join::join(device.run(), writer).await;
}

/// `H key-probe <version> D|U D|U\n`: tip, then ring.
fn hello(buf: &mut [u8; 32], tip: bool, ring: bool) -> usize {
    let mut n = put(buf, 0, b"H key-probe ");
    n = put_u64(buf, n, u64::from(VERSION));
    n = put(buf, n, if tip { b" D" } else { b" U" });
    put(buf, n, if ring { b" D\n" } else { b" U\n" })
}

fn format(buf: &mut [u8; 32], line: Line) -> usize {
    let (tag, value): (&[u8], u64) = match line {
        Line::Edge {
            ring: false,
            down: true,
            at,
        } => (b"D ", at),
        Line::Edge {
            ring: false,
            down: false,
            at,
        } => (b"U ", at),
        Line::Edge {
            ring: true,
            down: true,
            at,
        } => (b"RD ", at),
        Line::Edge {
            ring: true,
            down: false,
            at,
        } => (b"RU ", at),
        Line::Glitches(n) => (b"G ", u64::from(n)),
    };
    let mut n = put(buf, 0, tag);
    n = put_u64(buf, n, value);
    put(buf, n, b"\n")
}

fn put(buf: &mut [u8; 32], at: usize, s: &[u8]) -> usize {
    buf[at..at + s.len()].copy_from_slice(s);
    at + s.len()
}

fn put_u64(buf: &mut [u8; 32], at: usize, mut v: u64) -> usize {
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    put(buf, at, &digits[i..])
}

/// FICR.DEVICEID, unique per chip.
fn device_id() -> u64 {
    const DEVICEID: *const u32 = 0x1000_0060 as *const u32;
    // SAFETY: read-only factory registers, always accessible.
    let (lo, hi) = unsafe { (DEVICEID.read_volatile(), DEVICEID.add(1).read_volatile()) };
    u64::from(hi) << 32 | u64::from(lo)
}

/// The device id in hex, as the USB serial number.
fn serial(id: u64) -> &'static str {
    static SERIAL: StaticCell<[u8; 16]> = StaticCell::new();
    let s = SERIAL.init([0; 16]);
    for (i, c) in s.iter_mut().enumerate() {
        *c = b"0123456789ABCDEF"[(id >> (60 - 4 * i) & 0xF) as usize];
    }
    core::str::from_utf8(s).unwrap_or("0")
}

/// Restart into the UF2 bootloader's drive (Adafruit's GPREGRET magic).
fn enter_bootloader() -> ! {
    const GPREGRET: *mut u32 = 0x4000_051C as *mut u32;
    const DFU_MAGIC_UF2_RESET: u32 = 0x57;
    // SAFETY: a valid, always-accessible register that nothing else uses.
    unsafe { GPREGRET.write_volatile(DFU_MAGIC_UF2_RESET) };
    cortex_m::peripheral::SCB::sys_reset()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    cortex_m::peripheral::SCB::sys_reset()
}
