#![no_std]

//! The repeater platform for an nRF52840. The board chooses the radio.
extern crate alloc;

use core::cell::{Cell, RefCell};
use embassy_nrf::{mode::Blocking, pac::POWER, rng::Rng};
use embassy_time::{Delay, Instant};
use mcrs_repeater::{
    memory::MemoryProfile,
    platform::{GnssDiagnostics, GnssFixMode, GnssStatus, OtaStatus, Platform},
};

pub mod battery;
pub mod gnss;

/// How long a fix stays usable after the last sentence that produced it.
const GNSS_FIX_MAX_AGE_SECONDS: u32 = 300;

/// How long a satellite visibility figure stays worth reporting.
const GNSS_VISIBLE_MAX_AGE_SECONDS: u32 = 60;

/// How long the receiver's reported fix type stays worth reporting.
const GNSS_FIX_MODE_MAX_AGE_SECONDS: u32 = 60;

/// Running totals of what the receiver has sent.
#[derive(Clone, Copy, Default)]
struct GnssTrace {
    bytes: u32,
    sentences: u32,
    bad: u32,
    gga: u32,
    last_at: Option<u32>,
    visible: u8,
    visible_at: Option<u32>,
    fix_type: Option<u8>,
    fix_type_at: Option<u32>,
    best_cno: u8,
    hdop_centi: Option<u16>,
}
mod littlefs;
pub mod sensors;
pub mod sleep;
pub mod usb_console;

pub use littlefs::NrfStorage;

/// The heap the repeater's tables and queues are allocated from.
pub const HEAP_SIZE: usize = 64 * 1024;
const MEMORY_PROFILE: MemoryProfile = MemoryProfile::new(HEAP_SIZE, 8, 16, 64, 256);

/// https://github.com/adafruit/Adafruit_nRF52_Bootloader/blob/master/src/main.c#L96
///
/// Will need changing if we ever use SoftDevice
const DFU_MAGIC_OTA_RESET: u8 = 0xA8;

/// The services the nRF52840 provides.
pub struct NrfPlatform {
    model: &'static str,
    identity_seed: [u8; 32],
    rng: RefCell<Rng<'static, Blocking>>,
    /// Added to the uptime to give Unix time. The wall clock is lost on reboot.
    wall_clock_offset: Cell<u32>,
    /// The board's GNSS task writes the latest fix here.
    gnss: Cell<Option<(GnssStatus, u32)>>,
    gnss_fix_ttl: Cell<u32>,
    /// Minutes requested for an immediate poll; zero when none is pending.
    gnss_poll_request: core::sync::atomic::AtomicU32,
    gnss_trace: Cell<GnssTrace>,
    last_gsv: Cell<([u8; mcrs_repeater::platform::GNSS_RAW_LEN], usize)>,
}

impl NrfPlatform {
    /// `model` names the board in MQTT status reports.
    pub fn new(model: &'static str, mut rng: Rng<'static, Blocking>) -> Self {
        // The seed becomes the private key, so remove any bias from the raw bits.
        rng.set_bias_correction(true);
        let mut identity_seed = [0u8; 32];
        rng.blocking_fill_bytes(&mut identity_seed);

        Self {
            model,
            identity_seed,
            rng: RefCell::new(rng),
            wall_clock_offset: Cell::new(0),
            gnss: Cell::new(None),
            gnss_fix_ttl: Cell::new(GNSS_FIX_MAX_AGE_SECONDS),
            gnss_poll_request: core::sync::atomic::AtomicU32::new(0),
            gnss_trace: Cell::new(GnssTrace::default()),
            last_gsv: Cell::new(([0u8; mcrs_repeater::platform::GNSS_RAW_LEN], 0)),
        }
    }

    /// Publishes the latest fix from the board's GNSS task.
    pub fn set_gnss_status(&self, status: Option<GnssStatus>) {
        self.gnss
            .set(status.map(|status| (status, uptime_seconds())));
    }

    /// Records that `bytes` more arrived from the receiver.
    pub fn note_gnss_bytes(&self, bytes: u32) {
        let mut trace = self.gnss_trace.get();
        trace.bytes = trace.bytes.saturating_add(bytes);
        self.gnss_trace.set(trace);
    }

    /// Sets how long a fix stays usable, in seconds.
    ///
    /// Boards that power the receiver only occasionally stretch this past their
    /// polling interval, so the position survives between polls.
    pub fn set_gnss_fix_ttl(&self, seconds: u32) {
        self.gnss_fix_ttl.set(seconds);
    }

    /// Asks the GNSS task for an immediate poll lasting `minutes`.
    pub fn request_gnss_poll(&self, minutes: u32) {
        self.gnss_poll_request
            .store(minutes, core::sync::atomic::Ordering::Relaxed);
    }

    /// Takes a pending poll request, if there is one.
    pub fn take_gnss_poll_request(&self) -> Option<u32> {
        match self
            .gnss_poll_request
            .swap(0, core::sync::atomic::Ordering::Relaxed)
        {
            0 => None,
            minutes => Some(minutes),
        }
    }

    /// Keeps the most recent GSV sentence, so its raw fields can be inspected.
    pub fn note_gnss_raw(&self, sentence: &[u8]) {
        let mut buffer = [0u8; mcrs_repeater::platform::GNSS_RAW_LEN];
        let len = sentence.len().min(buffer.len());
        buffer[..len].copy_from_slice(&sentence[..len]);
        self.last_gsv.set((buffer, len));
    }

    /// The most recent GSV sentence, as received.
    pub fn gnss_raw(&self) -> ([u8; mcrs_repeater::platform::GNSS_RAW_LEN], usize) {
        self.last_gsv.get()
    }

    /// Records how many satellites the receiver can see, across constellations,
    /// and the strongest signal among them.
    pub fn note_gnss_visible(&self, satellites: u8, best_cno: u8) {
        let mut trace = self.gnss_trace.get();
        trace.visible = satellites;
        trace.best_cno = trace.best_cno.max(best_cno);
        trace.visible_at = Some(uptime_seconds());
        self.gnss_trace.set(trace);
    }

    /// Records the raw NMEA fix type (2 for 2D, 3 for 3D) and its HDOP.
    pub fn note_gnss_fix_mode(&self, fix_type: u8, hdop_centi: Option<u16>) {
        let mut trace = self.gnss_trace.get();
        trace.fix_type = Some(fix_type);
        trace.hdop_centi = hdop_centi;
        trace.fix_type_at = Some(uptime_seconds());
        self.gnss_trace.set(trace);
    }

    /// Records a complete sentence, and whether its checksum held.
    pub fn note_gnss_sentence(&self, checksum_ok: bool, is_gga: bool) {
        let mut trace = self.gnss_trace.get();
        if checksum_ok {
            trace.sentences = trace.sentences.saturating_add(1);
            if is_gga {
                trace.gga = trace.gga.saturating_add(1);
            }
            trace.last_at = Some(uptime_seconds());
        } else {
            trace.bad = trace.bad.saturating_add(1);
        }
        self.gnss_trace.set(trace);
    }
}

impl Platform for NrfPlatform {
    type Delay = Delay;

    fn model(&self) -> &'static str {
        self.model
    }

    fn gnss_status(&self) -> Option<GnssStatus> {
        // A receiver that stops sending must not keep advertising its last
        // position as if it were current.
        let (status, captured_at) = self.gnss.get()?;
        if uptime_seconds().saturating_sub(captured_at) > self.gnss_fix_ttl.get() {
            return None;
        }
        Some(status)
    }

    fn request_gnss_poll(&self, minutes: u32) -> bool {
        NrfPlatform::request_gnss_poll(self, minutes);
        true
    }

    fn gnss_raw_sentence(&self) -> Option<([u8; mcrs_repeater::platform::GNSS_RAW_LEN], usize)> {
        let (buffer, len) = self.last_gsv.get();
        (len > 0).then_some((buffer, len))
    }

    fn gnss_diagnostics(&self) -> Option<GnssDiagnostics> {
        let trace = self.gnss_trace.get();
        Some(GnssDiagnostics {
            bytes: trace.bytes,
            sentences: trace.sentences,
            bad_checksums: trace.bad,
            gga_sentences: trace.gga,
            seconds_since_sentence: trace.last_at.map(|at| uptime_seconds().saturating_sub(at)),
            seconds_since_fix: self
                .gnss
                .get()
                .filter(|(status, _)| status.quality > 0)
                .map(|(_, captured_at)| uptime_seconds().saturating_sub(captured_at)),
            satellites_in_view: trace
                .visible_at
                .filter(|at| uptime_seconds().saturating_sub(*at) <= GNSS_VISIBLE_MAX_AGE_SECONDS)
                .map(|_| trace.visible),
            best_cno: trace
                .visible_at
                .filter(|at| uptime_seconds().saturating_sub(*at) <= GNSS_VISIBLE_MAX_AGE_SECONDS)
                .map(|_| trace.best_cno),
            hdop_centi: trace
                .fix_type_at
                .filter(|at| uptime_seconds().saturating_sub(*at) <= GNSS_FIX_MODE_MAX_AGE_SECONDS)
                .and_then(|_| trace.hdop_centi),
            fix_mode: trace
                .fix_type_at
                .filter(|at| uptime_seconds().saturating_sub(*at) <= GNSS_FIX_MODE_MAX_AGE_SECONDS)
                .and_then(|_| trace.fix_type)
                .and_then(|fix_type| match fix_type {
                    2 => Some(GnssFixMode::TwoDimensional),
                    3 => Some(GnssFixMode::ThreeDimensional),
                    _ => None,
                }),
        })
    }

    fn memory_profile(&self) -> MemoryProfile {
        MEMORY_PROFILE
    }

    fn identity_seed(&self) -> [u8; 32] {
        self.identity_seed
    }

    fn delay(&self) -> Self::Delay {
        Delay
    }

    fn now_millis(&self) -> u64 {
        Instant::now().as_millis()
    }

    fn now_seconds(&self) -> u32 {
        uptime_seconds().saturating_add(self.wall_clock_offset.get())
    }

    fn set_wall_clock_if_forward(&self, unix_seconds: u32) -> bool {
        if unix_seconds <= self.now_seconds() {
            return false;
        }

        self.wall_clock_offset
            .set(unix_seconds.saturating_sub(uptime_seconds()));
        true
    }

    fn set_wall_clock(&self, unix_seconds: u32) {
        self.wall_clock_offset
            .set(unix_seconds.saturating_sub(uptime_seconds()));
    }

    fn random_u32(&self) -> u32 {
        self.rng.borrow_mut().blocking_next_u32()
    }

    fn reboot(&self) -> ! {
        cortex_m::peripheral::SCB::sys_reset()
    }

    fn start_ota(&self) {
        // GPREGRET keeps its value through the reboot the repeater does once
        // it has replied, and the bootloader then finds the magic value and
        // starts its update mode instead of the firmware
        POWER
            .gpregret()
            .write(|w| w.set_gpregret(DFU_MAGIC_OTA_RESET));
    }

    fn stop_ota(&self) {
        POWER.gpregret().write(|w| w.set_gpregret(0));
    }

    fn ota_status(&self) -> OtaStatus {
        if POWER.gpregret().read().gpregret() == DFU_MAGIC_OTA_RESET {
            OtaStatus::PendingBootloader
        } else {
            OtaStatus::Stopped
        }
    }
}

fn uptime_seconds() -> u32 {
    Instant::now().as_secs().min(u64::from(u32::MAX)) as u32
}
