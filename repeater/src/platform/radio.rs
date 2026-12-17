//! The LoRa transceiver and board-specific RF frontend.

use crate::app::config::RadioConfig;
use core::{fmt, future::Future};

/// A packet that [`Radio::read_received`] copied into the caller's buffer.
pub struct ReceivedPacket {
    pub len: usize,
    /// Signal strength in dBm.
    pub rssi: i16,
    /// Signal-to-noise ratio in quarters of a dB.
    pub snr_quarters: i16,
}

/// The outcome of checking the channel before transmission.
pub enum ChannelStatus {
    Clear,
    Busy,
    /// Service RX by this deadline. The current time means an IRQ is pending.
    Receiving {
        until_ms: u64,
    },
}

/// Which gain controls the board exposes for its external RF frontend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FemGainSupport {
    pub rx: bool,
    pub tx: bool,
}

/// A LoRa radio, which the repeater starts once it has loaded the radio
/// settings. Whatever the settings, packets have MeshCore's format: an
/// explicit header, a CRC, standard IQ, the private sync word and a preamble of
/// [`RadioConfig::PREAMBLE_LENGTH`] symbols.
pub trait Radio {
    fn fem_gain_support(&self) -> FemGainSupport {
        FemGainSupport::default()
    }

    /// Routes radio diagnostics to the local console.
    fn set_console_log(&mut self, _log_fmt: fn(fmt::Arguments<'_>)) {}

    /// Sets the radio up with `config`, failing if the chip can't use a
    /// setting. Must reset and reinitialize the chip on repeated calls with
    /// the same configuration, including after a failed start.
    fn start(&mut self, config: RadioConfig) -> impl Future<Output = Result<(), ()>>;

    fn start_receive(&mut self) -> impl Future<Output = Result<(), ()>>;

    fn wait_for_irq(&mut self) -> impl Future<Output = Result<(), ()>>;

    fn read_received(
        &mut self,
        buffer: &mut [u8],
        now_ms: u64,
    ) -> impl Future<Output = Result<Option<ReceivedPacket>, ()>>;

    /// Checks for active reception before running channel activity detection.
    fn channel_status(&mut self, now_ms: u64) -> impl Future<Output = Result<ChannelStatus, ()>>;

    /// Instantaneous idle-channel RSSI in dBm while receiving. Returns `None`
    /// if a packet is in progress or the measurement fails. Must leave
    /// reception and pending packet IRQs intact.
    fn sample_noise_floor(&mut self) -> impl Future<Output = Option<i16>>;

    fn transmit(&mut self, payload: &[u8]) -> impl Future<Output = Result<(), ()>>;

    fn shutdown(&mut self) -> impl Future<Output = Result<(), ()>>;
}

/// Board-specific control of external RF switches and amplifiers.
pub trait RadioFrontend {
    fn fem_gain_support(&self) -> FemGainSupport {
        FemGainSupport::default()
    }

    /// Applies the frontend settings at radio startup.
    fn configure(&mut self, _config: RadioConfig) {}

    fn set_rx_mode(&mut self);
    fn set_tx_mode(&mut self);
    fn shutdown(&mut self);
}

/// For boards whose radio needs no external control from [`BoardRadio`].
pub struct NoRadioFrontend;

impl RadioFrontend for NoRadioFrontend {
    fn set_rx_mode(&mut self) {}
    fn set_tx_mode(&mut self) {}
    fn shutdown(&mut self) {}
}

/// A radio with the board's frontend switched to match each operation.
pub struct BoardRadio<R, F> {
    radio: R,
    frontend: F,
}

impl<R, F> BoardRadio<R, F> {
    pub fn new(radio: R, frontend: F) -> Self {
        Self { radio, frontend }
    }

    /// Returns both devices so the board can release the radio while keeping
    /// the frontend's GPIOs driven during sleep.
    pub fn into_parts(self) -> (R, F) {
        (self.radio, self.frontend)
    }
}

impl<R: Radio, F: RadioFrontend> Radio for BoardRadio<R, F> {
    fn set_console_log(&mut self, log_fmt: fn(fmt::Arguments<'_>)) {
        self.radio.set_console_log(log_fmt);
    }

    fn fem_gain_support(&self) -> FemGainSupport {
        self.frontend.fem_gain_support()
    }

    async fn start(&mut self, config: RadioConfig) -> Result<(), ()> {
        self.frontend.configure(config);
        self.radio.start(config).await
    }

    async fn start_receive(&mut self) -> Result<(), ()> {
        self.frontend.set_rx_mode();
        self.radio.start_receive().await
    }

    async fn wait_for_irq(&mut self) -> Result<(), ()> {
        self.radio.wait_for_irq().await
    }

    async fn read_received(
        &mut self,
        buffer: &mut [u8],
        now_ms: u64,
    ) -> Result<Option<ReceivedPacket>, ()> {
        self.radio.read_received(buffer, now_ms).await
    }

    async fn channel_status(&mut self, now_ms: u64) -> Result<ChannelStatus, ()> {
        self.frontend.set_rx_mode();
        self.radio.channel_status(now_ms).await
    }

    async fn sample_noise_floor(&mut self) -> Option<i16> {
        self.radio.sample_noise_floor().await
    }

    async fn transmit(&mut self, payload: &[u8]) -> Result<(), ()> {
        self.frontend.set_tx_mode();
        let result = self.radio.transmit(payload).await;
        self.frontend.set_rx_mode();
        result
    }

    async fn shutdown(&mut self) -> Result<(), ()> {
        // Disable the frontend even if the transceiver sleep command fails
        // or stalls. No normal radio operations may run after this point.
        self.frontend.shutdown();
        self.radio.shutdown().await
    }
}
