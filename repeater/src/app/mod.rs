pub(crate) mod acl;
pub(crate) mod battery;
pub mod cli;
pub mod config;
mod crypto;
pub mod discovery;
pub mod identity;

#[cfg(feature = "mqtt")]
pub mod mqtt;

mod neighbours;
pub mod periodic;
mod protocol_log;
pub mod radio_metrics;
pub mod regions;
mod remote;
pub mod telnet;
pub(crate) mod ui;

use alloc::{string::String, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    fmt,
    future::{Future, poll_fn},
    pin::pin,
    sync::atomic::{AtomicI16, AtomicU8, AtomicU16, AtomicU32, Ordering},
    task::Poll,
};
use defmt::{debug, error, info, warn};
use embassy_futures::select::{Either, select};
use embassy_sync::{
    blocking_mutex::{Mutex as BlockingMutex, raw::CriticalSectionRawMutex},
    channel::Channel,
    mutex::Mutex,
    signal::Signal,
};
use embedded_hal_async::delay::DelayNs;
use mcrs_protocol::{
    AckPayload, HashSize, MultipartPayload, Packet, Path, Payload, PayloadKind, RoutePath,
    RouteType, SeenPacketCache,
};

#[cfg(feature = "mqtt")]
use crate::app::mqtt::MqttContext;
use crate::platform::{ChannelStatus, FemGainSupport, Platform, Storage};
use crate::watchdog::Health;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoopDetection {
    Off,
    #[default]
    Minimal,
    Moderate,
    Strict,
}

impl LoopDetection {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "minimal" => Some(Self::Minimal),
            "moderate" => Some(Self::Moderate),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Moderate => "moderate",
            Self::Strict => "strict",
        }
    }

    pub fn detects_loop(self, path: &Path, node_hash: &[u8]) -> bool {
        // Match upstream's own-prefix occurrence thresholds. Shorter prefixes
        // allow more matches in minimal/moderate mode to tolerate collisions.
        let threshold = match (self, path.hash_size()) {
            (Self::Off, _) => return false,
            (Self::Minimal, HashSize::One) => 4,
            (Self::Minimal, HashSize::Two) => 2,
            (Self::Moderate, HashSize::One) => 2,
            _ => 1,
        };
        path.hashes()
            .filter(|hash| node_hash.starts_with(hash))
            .count()
            >= threshold
    }
}

#[cfg(mcrs_profile)]
const PROFILE_CONFIG: &str = include_str!(env!("MCRS_PROFILE_PATH"));
#[cfg(not(mcrs_profile))]
const PROFILE_CONFIG: &str = "";

const RECEIVE_BUFFER_LEN: usize = 255;
const FORWARD_BUFFER_LEN: usize = 255;
const INBOUND_QUEUE_CAPACITY: usize = 8;
const OUTBOUND_QUEUE_CAPACITY: usize = 16;
const SEEN_PACKET_TTL_MS: u64 = 15_000;
const FORWARD_DELAY_JITTER_MS: u32 = 120;
const MULTI_ACK_SPACING_MS: u32 = 300;
const OUTBOUND_MAX_ATTEMPTS: u8 = 5;
const OUTBOUND_RETRY_DELAY_MIN_MS: u32 = 50;
const OUTBOUND_RETRY_DELAY_MAX_MS: u32 = 500;
const CAD_MAX_ATTEMPTS: usize = 16;
const CAD_BUSY_BACKOFF_BASE_MS: u32 = 10;
const OUTBOUND_MAX_QUEUE_AGE_MS: u64 = 120_000;
const CAD_BUSY_BACKOFF_SYMBOLS: u32 = 4;
const DUTY_CYCLE_WINDOW_MS: u64 = 3_600_000;
const BATTERY_LEVEL_UNKNOWN: u8 = u8::MAX;
const BATTERY_MILLIVOLTS_UNKNOWN: u16 = u16::MAX;

type AppMutex<T> = Mutex<CriticalSectionRawMutex, T>;

pub struct AppContext<P, S> {
    pub platform: P,
    config: AppMutex<config::AppConfig>,
    storage: AppMutex<S>,
    memory: crate::memory::MemoryProfile,
    neighbours: AppMutex<neighbours::NeighbourTable>,
    remote_logins: AppMutex<remote::RemoteLoginTable>,
    inbound: Channel<CriticalSectionRawMutex, RxEvent, INBOUND_QUEUE_CAPACITY>,
    outbound: SortedOutboundChannel,

    #[cfg(feature = "mqtt")]
    pub mqtt: mqtt::MqttContext,

    remote_reply_action: Cell<Option<cli::PostReplyAction>>,
    sleep_requested: Signal<CriticalSectionRawMutex, crate::SleepRequest>,
    periodic_changed: Signal<CriticalSectionRawMutex, ()>,
    lowvoltage_changed: Signal<CriticalSectionRawMutex, ()>,
    seen_packets: RefCell<SeenPacketCache>,
    pending_forwards: RefCell<Vec<[u8; 8]>>,
    pending_discover: RefCell<Option<PendingDiscover>>,
    started_at_ms: u64,
    sent_direct: AtomicU32,
    sent_flood: AtomicU32,
    received_direct: AtomicU32,
    received_flood: AtomicU32,
    duplicates_direct: AtomicU32,
    duplicates_flood: AtomicU32,
    packets_received: AtomicU32,
    packets_sent: AtomicU32,
    tx_airtime_ms: AtomicU32,
    rx_airtime_ms: AtomicU32,
    packet_errors: AtomicU32,
    battery_level_percent: AtomicU8,
    battery_millivolts: AtomicU16,
    sensor_readings: RefCell<crate::platform::sensors::SensorReadings>,
    last_rssi: AtomicI16,
    noise_floor_dbm: Cell<Option<i16>>,
    pub(crate) fem_gain_support: FemGainSupport,
    last_snr_quarters: AtomicI16,
}

impl<P: Platform, S: Storage> AppContext<P, S> {
    pub(crate) fn new(platform: P, config: config::AppConfig, storage: S) -> Self {
        let started_at_ms = platform.now_millis();
        let memory = platform.memory_profile();

        Self {
            platform,
            config: Mutex::new(config),
            storage: Mutex::new(storage),
            memory,
            neighbours: Mutex::new(neighbours::NeighbourTable::new(memory.max_neighbours)),
            remote_logins: Mutex::new(remote::RemoteLoginTable::new()),
            inbound: Channel::new(),
            outbound: SortedOutboundChannel::new(memory.outbound_queue_len),

            #[cfg(feature = "mqtt")]
            mqtt: MqttContext::new(),

            remote_reply_action: Cell::new(None),
            sleep_requested: Signal::new(),
            periodic_changed: Signal::new(),
            lowvoltage_changed: Signal::new(),
            seen_packets: RefCell::new(SeenPacketCache::new_with_capacity(
                SEEN_PACKET_TTL_MS,
                memory.seen_packet_cache_len,
            )),
            pending_forwards: RefCell::new(Vec::with_capacity(
                memory.outbound_queue_len.min(OUTBOUND_QUEUE_CAPACITY),
            )),
            pending_discover: RefCell::new(None),
            started_at_ms,
            sent_direct: AtomicU32::new(0),
            sent_flood: AtomicU32::new(0),
            received_direct: AtomicU32::new(0),
            received_flood: AtomicU32::new(0),
            duplicates_direct: AtomicU32::new(0),
            duplicates_flood: AtomicU32::new(0),
            packets_received: AtomicU32::new(0),
            packets_sent: AtomicU32::new(0),
            tx_airtime_ms: AtomicU32::new(0),
            rx_airtime_ms: AtomicU32::new(0),
            packet_errors: AtomicU32::new(0),
            battery_level_percent: AtomicU8::new(BATTERY_LEVEL_UNKNOWN),
            battery_millivolts: AtomicU16::new(BATTERY_MILLIVOLTS_UNKNOWN),
            sensor_readings: RefCell::new(Default::default()),
            last_rssi: AtomicI16::new(0),
            noise_floor_dbm: Cell::new(None),
            fem_gain_support: FemGainSupport::default(),
            last_snr_quarters: AtomicI16::new(0),
        }
    }

    pub async fn with_config<R>(&self, read: impl FnOnce(&config::AppConfig) -> R) -> R {
        let config = self.config.lock().await;
        read(&config)
    }

    pub async fn with_identity<R>(&self, read: impl FnOnce(&identity::Identity) -> R) -> R {
        let config = self.config.lock().await;
        read(config.identity())
    }

    pub async fn public_key(&self) -> [u8; mcrs_protocol::PUB_KEY_SIZE] {
        self.with_identity(|identity| *identity.public_key()).await
    }

    pub async fn public_key_prefix<const N: usize>(&self) -> [u8; N] {
        let public_key = self.public_key().await;
        let mut prefix = [0; N];
        prefix.copy_from_slice(&public_key[..N]);
        prefix
    }

    pub async fn update_config<F>(&self, update: F) -> Result<(), ConfigUpdateError>
    where
        F: FnOnce(&mut config::AppConfig) -> Result<(), config::ConfigError>,
    {
        self.update_config_preserving_remote_session(update, None)
            .await
    }

    pub(crate) async fn update_config_preserving_remote_session<F>(
        &self,
        update: F,
        preserved_public_key: Option<[u8; mcrs_protocol::PUB_KEY_SIZE]>,
    ) -> Result<(), ConfigUpdateError>
    where
        F: FnOnce(&mut config::AppConfig) -> Result<(), config::ConfigError>,
    {
        let mut config = self.config.lock().await;
        let previous_acl = config.acl().clone();
        let previous_password = String::from(config.remote_cli_password());
        let previous_intervals = periodic::intervals(&config);
        let previous_lowvoltage = config.lowvoltage();
        update(&mut config)?;
        let lowvoltage = config.lowvoltage();
        if lowvoltage.enabled != previous_lowvoltage.enabled
            || lowvoltage.sleep_mv != previous_lowvoltage.sleep_mv
            || lowvoltage.wake_mv != previous_lowvoltage.wake_mv
        {
            self.lowvoltage_changed.signal(());
        }
        if periodic::intervals(&config) != previous_intervals {
            self.periodic_changed.signal(());
        }
        let mut logins = self.remote_logins.lock().await;
        if config.remote_cli_password() != previous_password {
            logins.clear_except(preserved_public_key.as_ref());
        } else {
            for key in previous_acl.changed_keys(config.acl()) {
                logins.remove(key);
            }
        }
        drop(logins);
        let mut storage = self.storage.lock().await;
        Ok(config.save(&mut *storage)?)
    }

    pub async fn reset_config(&self) -> Result<(), crate::platform::storage::Error> {
        let mut storage = self.storage.lock().await;
        config::AppConfig::save_unprovisioned(&mut *storage)
    }

    pub async fn observe_neighbour_packet(
        &self,
        packet: &Packet,
        rssi: i16,
        snr_quarters: i16,
        now_ms: u64,
    ) {
        let node_hash = self.node_hash().await;
        self.neighbours
            .lock()
            .await
            .observe_packet(packet, rssi, snr_quarters, now_ms, &node_hash);
    }

    pub async fn observe_neighbour_public_key(
        &self,
        public_key: [u8; mcrs_protocol::PUB_KEY_SIZE],
        rssi: i16,
        snr_quarters: i16,
        now_ms: u64,
    ) {
        let node_hash = self.node_hash().await;
        self.neighbours.lock().await.observe_public_key(
            public_key,
            rssi,
            snr_quarters,
            now_ms,
            &node_hash,
        );
    }

    pub async fn encode_neighbours_binary_response(
        &self,
        request: &[u8],
        now_ms: u64,
        out: &mut Vec<u8>,
    ) -> bool {
        self.neighbours
            .lock()
            .await
            .encode_binary_response(request, now_ms, out)
    }

    pub async fn write_neighbours_summary(&self, output: &mut impl fmt::Write) {
        self.neighbours.lock().await.write_summary(output);
    }

    pub async fn authenticate_remote_login(
        &self,
        public_key: &[u8; mcrs_protocol::PUB_KEY_SIZE],
        shared_secret: &[u8; 32],
        privilege: remote::RemotePrivilege,
        last_timestamp: u32,
        now_ms: u64,
        reply_route: &remote::ReplyRoute,
    ) -> bool {
        self.remote_logins.lock().await.authenticate(
            public_key,
            shared_secret,
            privilege,
            last_timestamp,
            now_ms,
            reply_route,
        )
    }

    pub async fn remote_reply_route_for(
        &self,
        public_key: &[u8; mcrs_protocol::PUB_KEY_SIZE],
        now_ms: u64,
    ) -> Option<remote::ReplyRoute> {
        self.remote_logins
            .lock()
            .await
            .reply_route_for(public_key, now_ms)
    }

    pub async fn learn_remote_reply_path(
        &self,
        public_key: &[u8; mcrs_protocol::PUB_KEY_SIZE],
        path: &mcrs_protocol::Path,
        now_ms: u64,
    ) -> bool {
        self.remote_logins
            .lock()
            .await
            .learn_reply_path(public_key, path, now_ms)
    }

    pub async fn remote_privilege_for(
        &self,
        public_key: &[u8; mcrs_protocol::PUB_KEY_SIZE],
        now_ms: u64,
    ) -> Option<remote::RemotePrivilege> {
        self.remote_logins
            .lock()
            .await
            .privilege_for(public_key, now_ms)
    }

    pub async fn remote_sessions_matching_source_hash(
        &self,
        source_hash: u8,
        now_ms: u64,
    ) -> [Option<remote::RemoteSession>; remote::MAX_REMOTE_SESSIONS] {
        self.remote_logins
            .lock()
            .await
            .sessions_matching_source_hash(source_hash, now_ms)
    }

    pub async fn accept_newer_remote_timestamp(
        &self,
        public_key: &[u8; mcrs_protocol::PUB_KEY_SIZE],
        privilege: remote::RemotePrivilege,
        timestamp: u32,
        now_ms: u64,
    ) -> bool {
        self.remote_logins
            .lock()
            .await
            .accept_newer_timestamp(public_key, privilege, timestamp, now_ms)
    }

    pub async fn node_hash(&self) -> [u8; identity::NODE_HASH_SIZE] {
        self.with_identity(|identity| *identity.node_hash()).await
    }

    pub fn status(&self) -> Status {
        let uptime_millis = self
            .platform
            .now_millis()
            .saturating_sub(self.started_at_ms);
        Status {
            uptime_seconds: uptime_millis / 1000,
            uptime_millis,
            sent_direct: self.sent_direct.load(Ordering::Relaxed),
            sent_flood: self.sent_flood.load(Ordering::Relaxed),
            received_direct: self.received_direct.load(Ordering::Relaxed),
            received_flood: self.received_flood.load(Ordering::Relaxed),
            duplicates_direct: self.duplicates_direct.load(Ordering::Relaxed),
            duplicates_flood: self.duplicates_flood.load(Ordering::Relaxed),
            packets_received: self.packets_received.load(Ordering::Relaxed),
            packets_sent: self.packets_sent.load(Ordering::Relaxed),
            tx_airtime_ms: self.tx_airtime_ms.load(Ordering::Relaxed),
            rx_airtime_ms: self.rx_airtime_ms.load(Ordering::Relaxed),
            packet_errors: self.packet_errors.load(Ordering::Relaxed),
            outbound_queue_len: self.outbound.len().min(u16::MAX as usize) as u16,
            battery_level_percent: optional_battery_level(
                self.battery_level_percent.load(Ordering::Relaxed),
            ),
            battery_millivolts: optional_battery_millivolts(
                self.battery_millivolts.load(Ordering::Relaxed),
            ),
            last_rssi: self.last_rssi.load(Ordering::Relaxed),
            noise_floor_dbm: self.noise_floor_dbm.get(),
            last_snr_quarters: self.last_snr_quarters.load(Ordering::Relaxed),
        }
    }

    pub async fn outbound_region_label(&self, packet: &[u8]) -> Option<String> {
        let packet = Packet::decode(packet).ok()?;
        self.packet_region_label(&packet).await
    }

    async fn packet_region_label(&self, packet: &Packet) -> Option<String> {
        match packet.route_type {
            RouteType::TransportFlood => {
                self.with_config(|config| {
                    config
                        .regions()
                        .match_flood_region(packet)
                        .map(|region| String::from(region.display_name()))
                })
                .await
            }
            RouteType::Flood => Some(String::from("*")),
            _ => None,
        }
    }

    pub fn set_battery_millivolts(&self, battery_millivolts: Option<u16>) {
        self.battery_millivolts.store(
            battery_millivolts.unwrap_or(BATTERY_MILLIVOLTS_UNKNOWN),
            Ordering::Relaxed,
        );
    }

    pub fn set_battery_level_percent(&self, battery_level_percent: Option<u8>) {
        self.battery_level_percent.store(
            battery_level_percent
                .map(|level| level.min(100))
                .unwrap_or(BATTERY_LEVEL_UNKNOWN),
            Ordering::Relaxed,
        );
    }

    fn record_packet_received(&self, rssi: i16, snr_quarters: i16) {
        self.packets_received
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_add(1))
            })
            .ok();
        self.last_rssi.store(rssi, Ordering::Relaxed);
        self.last_snr_quarters
            .store(snr_quarters, Ordering::Relaxed);
    }

    fn record_packet_sent(&self) {
        self.packets_sent
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_add(1))
            })
            .ok();
    }

    fn record_tx_airtime(&self, airtime_ms: u32) {
        self.tx_airtime_ms
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
                Some(total.saturating_add(airtime_ms))
            })
            .ok();
    }

    fn record_rx_airtime(&self, airtime_ms: u32) {
        self.rx_airtime_ms
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
                Some(total.saturating_add(airtime_ms))
            })
            .ok();
    }

    fn record_packet_error(&self) {
        self.packet_errors
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_add(1))
            })
            .ok();
    }

    fn enqueue_inbound(
        &self,
        payload: &[u8],
        rssi: i16,
        snr_quarters: i16,
    ) -> Result<(), InboundError> {
        if self.inbound.len() >= self.memory.inbound_queue_len {
            return Err(InboundError::QueueFull);
        }

        let mut packet = Vec::new();
        packet.extend_from_slice(payload);
        self.inbound
            .try_send(RxEvent {
                payload: packet,
                rssi,
                snr_quarters,
                received_at_ms: self.platform.now_millis(),
            })
            .map_err(|_| InboundError::QueueFull)
    }

    async fn receive_inbound(&self) -> RxEvent {
        self.inbound.receive().await
    }

    pub fn enqueue_outbound(&self, packet: Vec<u8>) -> Result<(), OutboundError> {
        self.enqueue_outbound_after(packet, 0)
    }

    pub fn enqueue_outbound_after(
        &self,
        packet: Vec<u8>,
        delay_ms: u32,
    ) -> Result<(), OutboundError> {
        self.enqueue_outbound_item(packet, delay_ms, None, None)
    }

    fn enqueue_outbound_reply(
        &self,
        packet: Vec<u8>,
        action: Option<cli::PostReplyAction>,
    ) -> Result<(), OutboundError> {
        self.enqueue_outbound_item(packet, 0, action, None)
    }

    fn enqueue_forward(
        &self,
        packet: Vec<u8>,
        delay_ms: u32,
        signature: [u8; 8],
    ) -> Result<bool, OutboundError> {
        if !self.reserve_forward(signature)? {
            return Ok(false);
        }
        if let Err(error) = self.enqueue_outbound_item(packet, delay_ms, None, Some(signature)) {
            self.release_forward(signature, false);
            return Err(error);
        }
        Ok(true)
    }

    fn enqueue_ack_forward(
        &self,
        packet: Packet,
        signature: [u8; 8],
        delay_ms: u32,
        multi_acks: bool,
    ) -> Result<bool, OutboundError> {
        // Preserve space for the ordinary ACK. Both enqueues are synchronous:
        // no task can consume the reserved queue capacity between them.
        let extra = multi_acks && self.outbound.capacity.saturating_sub(self.outbound.len()) >= 2;
        let Ok(encoded) = packet.encode() else {
            return Ok(false);
        };
        let Payload::Ack(ack) = packet.payload else {
            return Ok(false);
        };
        let final_delay = delay_ms.saturating_add(if extra { MULTI_ACK_SPACING_MS } else { 0 });
        if !self.enqueue_forward(encoded, final_delay, signature)? {
            return Ok(false);
        }
        if extra {
            let multipart = Packet {
                payload: Payload::Multipart(MultipartPayload {
                    remaining: 1,
                    sub_type: PayloadKind::Ack,
                    sub_payload: ack.ack_hash,
                }),
                ..packet
            };
            if let Ok(packet) = multipart.encode() {
                // Only the final ACK owns the logical duplicate reservation.
                let queued = QueuedTransmit {
                    expires_at_ms: self
                        .platform
                        .now_millis()
                        .saturating_add(OUTBOUND_MAX_QUEUE_AGE_MS),
                    packet,
                    eligible_at_ms: self
                        .platform
                        .now_millis()
                        .saturating_add(u64::from(delay_ms)),
                    tx_attempts: 0,
                    cad_attempts: 0,
                    dedup_signature: None,
                    post_tx_action: None,
                    is_forward: true,
                };
                if self.outbound.try_send(queued).is_err() {
                    warn!("Multi-ACK: extra copy could not be queued");
                }
            }
        }
        Ok(true)
    }

    fn enqueue_outbound_item(
        &self,
        packet: Vec<u8>,
        delay_ms: u32,
        post_tx_action: Option<cli::PostReplyAction>,
        dedup_signature: Option<[u8; 8]>,
    ) -> Result<(), OutboundError> {
        let queued = QueuedTransmit {
            expires_at_ms: self
                .platform
                .now_millis()
                .saturating_add(OUTBOUND_MAX_QUEUE_AGE_MS),
            eligible_at_ms: self.platform.now_millis().saturating_add(delay_ms as u64),
            tx_attempts: 0,
            cad_attempts: 0,
            packet,
            dedup_signature,
            post_tx_action,
            is_forward: dedup_signature.is_some(),
        };
        self.outbound.try_send(queued)
    }

    pub(crate) fn set_remote_reply_action(&self, action: Option<cli::PostReplyAction>) {
        self.remote_reply_action.set(action);
    }

    pub(crate) fn request_sleep(&self, request: crate::SleepRequest) {
        self.sleep_requested.signal(request);
    }

    pub(crate) async fn wait_for_sleep(&self) -> crate::SleepRequest {
        self.sleep_requested.wait().await
    }

    fn is_seen_or_pending(&self, signature: [u8; 8]) -> bool {
        if self.pending_forwards.borrow().contains(&signature) {
            return true;
        }
        self.seen_packets
            .borrow_mut()
            .contains(signature, self.platform.now_millis())
    }

    fn reserve_forward(&self, signature: [u8; 8]) -> Result<bool, OutboundError> {
        if self.is_seen_or_pending(signature) {
            return Ok(false);
        }
        let mut pending = self.pending_forwards.borrow_mut();
        if pending.len() >= self.memory.outbound_queue_len.min(OUTBOUND_QUEUE_CAPACITY) {
            return Err(OutboundError::QueueFull);
        }
        pending.push(signature);
        Ok(true)
    }

    fn release_forward(&self, signature: [u8; 8], transmitted: bool) {
        let index = self
            .pending_forwards
            .borrow()
            .iter()
            .position(|pending| *pending == signature);
        if let Some(index) = index {
            self.pending_forwards.borrow_mut().remove(index);
        }
        if transmitted {
            self.seen_packets
                .borrow_mut()
                .touch(signature, self.platform.now_millis());
        }
    }

    fn finish_forward(&self, signature: Option<[u8; 8]>, transmitted: bool) {
        if let Some(signature) = signature {
            self.release_forward(signature, transmitted);
        }
    }

    pub fn start_discover_neighbours(&self, tag: u32, now_ms: u64) {
        *self.pending_discover.borrow_mut() = Some(PendingDiscover {
            tag,
            expires_at_ms: now_ms.saturating_add(discovery::DISCOVER_NEIGHBOURS_TTL_MS),
        });
    }

    fn accept_discover_response(&self, tag: u32, now_ms: u64) -> bool {
        let mut pending = self.pending_discover.borrow_mut();
        let Some(discover) = *pending else {
            return false;
        };
        if now_ms > discover.expires_at_ms {
            *pending = None;
            return false;
        }
        discover.tag == tag
    }
}

#[derive(Debug)]
pub enum ConfigUpdateError {
    Invalid(config::ConfigError),
    Storage(crate::platform::storage::Error),
}

impl fmt::Display for ConfigUpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigUpdateError::Invalid(error) => write!(f, "{}", error),
            ConfigUpdateError::Storage(error) => write!(f, "Storage write failed: {:?}", error),
        }
    }
}

impl From<config::ConfigError> for ConfigUpdateError {
    fn from(error: config::ConfigError) -> Self {
        Self::Invalid(error)
    }
}

impl From<crate::platform::storage::Error> for ConfigUpdateError {
    fn from(error: crate::platform::storage::Error) -> Self {
        Self::Storage(error)
    }
}

fn optional_battery_level(level: u8) -> Option<u8> {
    (level != BATTERY_LEVEL_UNKNOWN).then_some(level)
}

fn optional_battery_millivolts(millivolts: u16) -> Option<u16> {
    (millivolts != BATTERY_MILLIVOLTS_UNKNOWN).then_some(millivolts)
}

#[derive(Debug)]
pub enum InboundError {
    QueueFull,
}

#[derive(Debug)]
pub enum OutboundError {
    QueueFull,
}

fn increment_route_counter(route: RouteType, direct: &AtomicU32, flood: &AtomicU32) {
    // Transport routes belong to the same categories as their unscoped forms.
    let counter = if route.is_flood() { flood } else { direct };
    counter.fetch_add(1, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub uptime_seconds: u64,
    pub uptime_millis: u64,
    pub sent_direct: u32,
    pub sent_flood: u32,
    pub received_direct: u32,
    pub received_flood: u32,
    pub duplicates_direct: u32,
    pub duplicates_flood: u32,
    pub packets_received: u32,
    pub packets_sent: u32,
    pub tx_airtime_ms: u32,
    pub rx_airtime_ms: u32,
    pub packet_errors: u32,
    pub outbound_queue_len: u16,
    pub battery_level_percent: Option<u8>,
    pub battery_millivolts: Option<u16>,
    pub last_rssi: i16,
    pub noise_floor_dbm: Option<i16>,
    pub last_snr_quarters: i16,
}

#[derive(Clone, Copy)]
struct PendingDiscover {
    tag: u32,
    expires_at_ms: u64,
}

struct QueuedTransmit {
    expires_at_ms: u64,
    eligible_at_ms: u64,
    tx_attempts: u8,
    cad_attempts: usize,
    packet: Vec<u8>,
    dedup_signature: Option<[u8; 8]>,
    post_tx_action: Option<cli::PostReplyAction>,
    is_forward: bool,
}

#[derive(Clone, Copy)]
struct NextOutbound {
    expires_at_ms: u64,
    is_forward: bool,
    eligible_at_ms: u64,
    packet_len: usize,
}

struct SortedOutboundChannel {
    queue: BlockingMutex<CriticalSectionRawMutex, RefCell<Vec<QueuedTransmit>>>,
    changed: Signal<CriticalSectionRawMutex, ()>,
    capacity: usize,
    active: AtomicU8,
}

impl SortedOutboundChannel {
    fn new(configured_capacity: usize) -> Self {
        let capacity = configured_capacity.min(OUTBOUND_QUEUE_CAPACITY);
        Self {
            queue: BlockingMutex::new(RefCell::new(Vec::with_capacity(capacity))),
            changed: Signal::new(),
            capacity,
            active: AtomicU8::new(0),
        }
    }

    fn try_send(&self, queued: QueuedTransmit) -> Result<(), OutboundError> {
        self.queue.lock(|queue| {
            let mut queue = queue.borrow_mut();
            let total = queue
                .len()
                .saturating_add(self.active.load(Ordering::Relaxed) as usize);
            if total >= self.capacity {
                return Err(OutboundError::QueueFull);
            }
            let index = queue
                .iter()
                .position(|pending| queued.eligible_at_ms < pending.eligible_at_ms)
                .unwrap_or(queue.len());
            queue.insert(index, queued);
            Ok(())
        })?;
        self.changed.signal(());
        Ok(())
    }

    fn len(&self) -> usize {
        self.queue.lock(|queue| {
            queue
                .borrow()
                .len()
                .saturating_add(self.active.load(Ordering::Relaxed) as usize)
        })
    }

    fn next(&self) -> Option<NextOutbound> {
        self.queue.lock(|queue| {
            queue.borrow().first().map(|queued| NextOutbound {
                expires_at_ms: queued.expires_at_ms,
                is_forward: queued.is_forward,
                eligible_at_ms: queued.eligible_at_ms,
                packet_len: queued.packet.len(),
            })
        })
    }

    fn next_after_reset(&self) -> Option<NextOutbound> {
        self.changed.reset();
        self.next()
    }

    fn take_first(&self) -> Option<QueuedTransmit> {
        self.queue.lock(|queue| {
            let mut queue = queue.borrow_mut();
            if queue.is_empty() {
                None
            } else {
                self.active.store(1, Ordering::Relaxed);
                Some(queue.remove(0))
            }
        })
    }

    fn retry_current<P: Platform, S: Storage>(
        &self,
        context: &AppContext<P, S>,
        mut queued: QueuedTransmit,
        retry_delay_ms: u32,
    ) -> Option<u32> {
        queued.tx_attempts = queued.tx_attempts.saturating_add(1);
        if queued.tx_attempts >= OUTBOUND_MAX_ATTEMPTS {
            return None;
        }
        queued.cad_attempts = 0;
        self.defer_current(
            queued,
            context
                .platform
                .now_millis()
                .saturating_add(u64::from(retry_delay_ms)),
        );
        Some(retry_delay_ms)
    }

    // Transfer the active slot back into the queue without releasing its
    // duplicate reservation or consuming a transmit retry.
    fn defer_current(&self, mut queued: QueuedTransmit, eligible_at_ms: u64) {
        self.queue.lock(|queue| {
            let mut queue = queue.borrow_mut();
            queued.eligible_at_ms = eligible_at_ms;
            let insert_at = queue
                .iter()
                .position(|pending| queued.eligible_at_ms < pending.eligible_at_ms)
                .unwrap_or(queue.len());
            queue.insert(insert_at, queued);
            self.active.store(0, Ordering::Relaxed);
        });
        self.changed.signal(());
    }

    fn complete_current(&self) {
        let previous = self.active.swap(0, Ordering::Relaxed);
        debug_assert_eq!(previous, 1, "completed without an active outbound packet");
    }

    fn wait_changed(&self) -> impl Future<Output = ()> + '_ {
        self.changed.wait()
    }
}

struct AirtimeBudget {
    available_ms: i64,
    last_update_ms: u64,
}

impl AirtimeBudget {
    fn new(now_ms: u64, duty_cycle_percent: u8) -> Self {
        Self {
            available_ms: duty_cycle_max_budget_ms(duty_cycle_percent) as i64,
            last_update_ms: now_ms,
        }
    }

    fn update(&mut self, now_ms: u64, duty_cycle_percent: u8) {
        if duty_cycle_percent >= 100 {
            self.available_ms = DUTY_CYCLE_WINDOW_MS as i64;
            self.last_update_ms = now_ms;
            return;
        }
        let max_budget_ms = duty_cycle_max_budget_ms(duty_cycle_percent) as i64;
        self.available_ms = self.available_ms.min(max_budget_ms);
        let elapsed_ms = now_ms.saturating_sub(self.last_update_ms);
        let refill_ms = elapsed_ms.saturating_mul(duty_cycle_percent.clamp(1, 100) as u64) / 100;
        if refill_ms > 0 {
            self.available_ms = self
                .available_ms
                .saturating_add(refill_ms.min(i64::MAX as u64) as i64)
                .min(max_budget_ms);
            self.last_update_ms = now_ms;
        }
    }

    fn ready_at_ms(
        &mut self,
        now_ms: u64,
        required_ms: u32,
        duty_cycle_percent: u8,
    ) -> Option<u64> {
        if duty_cycle_percent >= 100 {
            return Some(now_ms);
        }
        if u64::from(required_ms) > duty_cycle_max_budget_ms(duty_cycle_percent) {
            return None;
        }
        self.update(now_ms, duty_cycle_percent);
        let required_ms = i64::from(required_ms);
        if self.available_ms >= required_ms {
            Some(now_ms)
        } else {
            let needed_ms = required_ms.saturating_sub(self.available_ms) as u64;
            Some(now_ms.saturating_add(div_ceil_u64(
                needed_ms.saturating_mul(100),
                duty_cycle_percent.clamp(1, 100) as u64,
            )))
        }
    }

    fn record_transmit(&mut self, now_ms: u64, airtime_ms: u32, duty_cycle_percent: u8) {
        if duty_cycle_percent >= 100 {
            return;
        }
        self.update(now_ms, duty_cycle_percent);
        self.available_ms = self.available_ms.saturating_sub(i64::from(airtime_ms));
    }
}

fn duty_cycle_max_budget_ms(duty_cycle_percent: u8) -> u64 {
    DUTY_CYCLE_WINDOW_MS * duty_cycle_percent.clamp(1, 100) as u64 / 100
}

struct RxEvent {
    payload: Vec<u8>,
    rssi: i16,
    snr_quarters: i16,
    received_at_ms: u64,
}

enum RadioWait {
    Irq(Result<(), ()>),
    OutboundChanged,
    OutboundDue,
    NoiseFloorDue,
}

/// Retry outside the handler and CLI tasks. A hard stall during reset must
/// still trip the hardware watchdog. A completed attempt counts as progress,
/// even if the device is unavailable or the saved settings need correction.
pub(crate) async fn start_radio(
    mut start: impl AsyncFnMut() -> Result<(), ()>,
    delay: &mut impl DelayNs,
    health: &Health,
) {
    let mut retry_ms = 1_000u32;
    while start().await.is_err() {
        error!("Radio: start failed, retrying in {} ms", retry_ms);
        health.radio_progress();
        delay.delay_ms(retry_ms).await;
        retry_ms = (retry_ms * 2).min(60_000);
    }
}

pub(crate) async fn radio_loop<P: Platform, S: Storage, R, D>(
    radio: &mut R,
    context: &AppContext<P, S>,
    radio_config: config::RadioConfig,
    delay: &mut D,
    health: &Health,
) -> !
where
    R: crate::platform::Radio,
    D: DelayNs,
{
    let mut receive_buffer = [0u8; RECEIVE_BUFFER_LEN];
    let duty_cycle_percent = context
        .with_config(|config| config.duty_cycle_percent())
        .await;
    let mut airtime_budget = AirtimeBudget::new(context.platform.now_millis(), duty_cycle_percent);
    let mut rx_errors = 0;
    let mut noise_floor = radio_metrics::NoiseFloor::new(context.platform.now_millis());

    loop {
        health.radio_progress();
        // Use the settings passed to Radio::start, even if saved settings
        // change before the next reboot.
        let wait = if let Some(until_ms) =
            transmit_eligible_outbound(radio, context, radio_config, &mut airtime_budget).await
        {
            // Leave the radio in RX. Other eligible packets must also wait
            // until the current reception ends or its deadline expires.
            let wait_ms = until_ms
                .saturating_sub(context.platform.now_millis())
                .min(u64::from(u32::MAX)) as u32;
            if wait_ms == 0 {
                RadioWait::Irq(Ok(()))
            } else {
                match select(radio.wait_for_irq(), delay.delay_ms(wait_ms)).await {
                    Either::First(result) => RadioWait::Irq(result),
                    Either::Second(()) => RadioWait::OutboundDue,
                }
            }
        } else {
            wait_for_irq_or_eligible_outbound(
                radio,
                context,
                radio_config,
                delay,
                &mut airtime_budget,
                noise_floor.next_sample_at_ms(),
            )
            .await
        };
        let received = match wait {
            RadioWait::OutboundDue => continue,
            RadioWait::OutboundChanged => continue,
            RadioWait::NoiseFloorDue => {
                // Allow RX to settle if a transmission just restarted it.
                delay.delay_ms(10).await;
                let sample = radio.sample_noise_floor().await;
                if sample.is_some() {
                    rx_errors = 0;
                }
                context
                    .noise_floor_dbm
                    .set(noise_floor.complete(context.platform.now_millis(), sample));
                continue;
            }
            RadioWait::Irq(Ok(())) => {
                radio
                    .read_received(&mut receive_buffer, context.platform.now_millis())
                    .await
            }
            RadioWait::Irq(Err(())) => Err(()),
        };
        if received.is_ok() {
            rx_errors = 0;
        }
        match received {
            Ok(None) => continue,
            Ok(Some(packet)) => {
                context.record_packet_received(packet.rssi, packet.snr_quarters);
                if packet.len > receive_buffer.len() {
                    context.record_packet_error();
                    warn!(
                        "Radio RX: packet length {} exceeds buffer {}",
                        packet.len,
                        receive_buffer.len()
                    );
                    continue;
                }
                context.record_rx_airtime(radio_config.packet_airtime_ms(packet.len));
                let payload = &receive_buffer[..packet.len];

                debug!(
                    "Radio RX: packet {} bytes, RSSI {}, SNR {}",
                    packet.len,
                    packet.rssi,
                    radio_metrics::SnrDb(packet.snr_quarters)
                );

                #[cfg(feature = "mqtt")]
                context.mqtt.report_packet(
                    mqtt::Direction::Rx,
                    payload,
                    packet.rssi,
                    packet.snr_quarters,
                );

                if context
                    .enqueue_inbound(payload, packet.rssi, packet.snr_quarters)
                    .is_err()
                {
                    context.record_packet_error();
                    error!("Radio RX: inbound queue full");
                }
            }
            Err(()) => {
                context.record_packet_error();
                error!("Radio RX: packet error");
                delay.delay_ms(1000).await;
                // Give ordinary RX re-arming two chances before resetting
                // the chip. Preserve airtime accounting and pending work.
                rx_errors += 1;
                if rx_errors == 3 {
                    start_radio(async || radio.start(radio_config).await, delay, health).await;
                    rx_errors = 0;
                }
            }
        }
    }
}

pub(crate) async fn handler_loop<P: Platform, S: Storage>(
    context: &AppContext<P, S>,
    health: &Health,
) -> ! {
    loop {
        if let Either::Second(event) =
            select(health.answer_handler_probe(), context.receive_inbound()).await
        {
            handle_rx_event(context, event).await;
        }
    }
}

async fn handle_rx_event<P: Platform, S: Storage>(context: &AppContext<P, S>, event: RxEvent) {
    match mcrs_protocol::Packet::decode(&event.payload) {
        Ok(protocol_packet) => {
            increment_route_counter(
                protocol_packet.route_type,
                &context.received_direct,
                &context.received_flood,
            );
            let region = context.packet_region_label(&protocol_packet).await;
            protocol_log::log_packet(&protocol_packet, region.as_deref());
            let node_hash = context.node_hash().await;
            context
                .observe_neighbour_packet(
                    &protocol_packet,
                    event.rssi,
                    event.snr_quarters,
                    event.received_at_ms,
                )
                .await;
            if let Some(response) = cli::handle_remote_packet(&protocol_packet, context).await {
                debug!("Remote response: queueing {} bytes", response.len());

                let action = context.remote_reply_action.take();
                let result = context.enqueue_outbound_reply(response, action);
                if result.is_err() {
                    error!("Remote response: outbound queue full");
                }
            }
            if let Some(response) = discovery::handle_control_packet(
                &protocol_packet,
                context,
                event.rssi,
                event.snr_quarters,
                event.received_at_ms,
            )
            .await
            {
                debug!("Discovery response: queueing {} bytes", response.len());
                if context.enqueue_outbound(response).is_err() {
                    error!("Discovery response: outbound queue full");
                }
            }
            apply_repeater_rules(context, protocol_packet, event.snr_quarters, &node_hash).await;
        }
        Err(error) => {
            context.record_packet_error();
            error!("Protocol decode failed: {}", error);
        }
    }
}

// Returns the RX deadline when an active reception blocks transmission.
async fn transmit_eligible_outbound<P: Platform, S: Storage, R>(
    radio: &mut R,
    context: &AppContext<P, S>,
    radio_config: config::RadioConfig,
    airtime_budget: &mut AirtimeBudget,
) -> Option<u64>
where
    R: crate::platform::Radio,
{
    let (duty_cycle_percent, repeat_enabled) = context
        .with_config(|config| (config.duty_cycle_percent(), config.repeat_enabled()))
        .await;
    let now_ms = context.platform.now_millis();
    let next = context.outbound.next()?;
    if now_ms >= next.expires_at_ms || (next.is_forward && !repeat_enabled) {
        if now_ms >= next.expires_at_ms {
            warn!("Outbound packet: dropped, queue lifetime exceeded");
        }
        if let Some(queued) = context.outbound.take_first() {
            context.finish_forward(queued.dedup_signature, false);
            context.outbound.complete_current();
        }
        return None;
    }
    if next.eligible_at_ms > now_ms {
        return None;
    }
    let required_ms = if duty_cycle_percent >= 100 {
        0
    } else {
        radio_config.packet_airtime_ms(next.packet_len)
    };
    if airtime_budget
        .ready_at_ms(now_ms, required_ms, duty_cycle_percent)
        .is_none_or(|ready_ms| ready_ms > now_ms)
    {
        return None;
    }
    let mut queued = context.outbound.take_first()?;
    let region = context.outbound_region_label(&queued.packet).await;
    let transmit_result = match radio.channel_status(context.platform.now_millis()).await {
        Ok(ChannelStatus::Clear) => radio.transmit(&queued.packet).await,
        Ok(ChannelStatus::Receiving { until_ms }) => {
            let eligible_at_ms = queued.eligible_at_ms;
            context.outbound.defer_current(queued, eligible_at_ms);
            return Some(until_ms);
        }
        Ok(ChannelStatus::Busy) if queued.cad_attempts + 1 < CAD_MAX_ATTEMPTS => {
            let delay_ms = cad_busy_backoff_ms(
                radio_config.packet_airtime_ms(queued.packet.len()),
                radio_config.symbol_time_ms(),
                queued.cad_attempts,
                context.platform.random_u32(),
            );
            queued.cad_attempts += 1;
            context.outbound.defer_current(
                queued,
                context
                    .platform
                    .now_millis()
                    .saturating_add(u64::from(delay_ms)),
            );
            // The radio loop restarts RX and waits on both IRQs and the deadline.
            return None;
        }
        Ok(ChannelStatus::Busy) => {
            error!("CAD: channel stayed busy, dropping transmit");
            Err(())
        }
        Err(()) => {
            error!("CAD: failed");
            Err(())
        }
    };
    if transmit_result.is_err() {
        context.record_packet_error();
        warn!("Outbound packet: transmit failed");
        let dedup_signature = queued.dedup_signature;
        let retry_delay_ms = OUTBOUND_RETRY_DELAY_MIN_MS
            + context.platform.random_u32()
                % (OUTBOUND_RETRY_DELAY_MAX_MS - OUTBOUND_RETRY_DELAY_MIN_MS + 1);
        if let Some(retry_delay_ms) =
            context
                .outbound
                .retry_current(context, queued, retry_delay_ms)
        {
            info!("Outbound packet: retry scheduled in {} ms", retry_delay_ms);
        } else {
            context.finish_forward(dedup_signature, false);
            context.outbound.complete_current();
            error!(
                "Outbound packet: dropped after {} failed attempts",
                OUTBOUND_MAX_ATTEMPTS
            );
        }
        return None;
    }
    context.finish_forward(queued.dedup_signature, true);
    context.outbound.complete_current();
    context.record_packet_sent();
    if let Ok(packet) = Packet::decode(&queued.packet) {
        increment_route_counter(packet.route_type, &context.sent_direct, &context.sent_flood);
    }

    #[cfg(feature = "mqtt")]
    context
        .mqtt
        .report_packet(mqtt::Direction::Tx, &queued.packet, 0, 0);

    let airtime_ms = radio_config.packet_airtime_ms(queued.packet.len());
    context.record_tx_airtime(airtime_ms);
    airtime_budget.record_transmit(
        context.platform.now_millis(),
        airtime_ms,
        duty_cycle_percent,
    );
    if duty_cycle_percent >= 100 {
        match region {
            Some(region) => info!(
                "Outbound packet: transmitted {} bytes region={} airtime={}ms dutycycle=100% budget=unlimited",
                queued.packet.len(),
                region,
                airtime_ms
            ),
            None => info!(
                "Outbound packet: transmitted {} bytes airtime={}ms dutycycle=100% budget=unlimited",
                queued.packet.len(),
                airtime_ms
            ),
        }
    } else {
        match region {
            Some(region) => info!(
                "Outbound packet: transmitted {} bytes region={} airtime={}ms dutycycle={}% budget={}ms",
                queued.packet.len(),
                region,
                airtime_ms,
                duty_cycle_percent,
                airtime_budget.available_ms
            ),
            None => info!(
                "Outbound packet: transmitted {} bytes airtime={}ms dutycycle={}% budget={}ms",
                queued.packet.len(),
                airtime_ms,
                duty_cycle_percent,
                airtime_budget.available_ms
            ),
        }
    }
    if let Some(action) = queued.post_tx_action {
        action.execute(context);
    }
    None
}

async fn wait_for_irq_or_eligible_outbound<P: Platform, S: Storage, R, D>(
    radio: &mut R,
    context: &AppContext<P, S>,
    radio_config: config::RadioConfig,
    delay: &mut D,
    airtime_budget: &mut AirtimeBudget,
    noise_floor_at_ms: u64,
) -> RadioWait
where
    R: crate::platform::Radio,
    D: DelayNs,
{
    let duty_cycle_percent = context
        .with_config(|config| config.duty_cycle_percent())
        .await;
    let now_ms = context.platform.now_millis();
    let next = context.outbound.next_after_reset();
    let budget_ready_ms = match next {
        Some(_) if duty_cycle_percent >= 100 => Some(now_ms),
        Some(queued) => airtime_budget.ready_at_ms(
            now_ms,
            radio_config.packet_airtime_ms(queued.packet_len),
            duty_cycle_percent,
        ),
        None => Some(now_ms),
    };
    let Some(budget_ready_ms) = budget_ready_ms else {
        if let Some(queued) = context.outbound.take_first() {
            context.finish_forward(queued.dedup_signature, false);
            context.outbound.complete_current();
            context.record_packet_error();
            warn!(
                "Outbound packet: dropped, airtime exceeds the {}% duty-cycle budget",
                duty_cycle_percent
            );
        }
        return RadioWait::OutboundDue;
    };
    if next.is_some_and(|queued| {
        now_ms >= queued.expires_at_ms
            || (queued.eligible_at_ms <= now_ms && now_ms >= budget_ready_ms)
    }) {
        return RadioWait::OutboundDue;
    }

    if radio.start_receive().await.is_err() {
        return RadioWait::Irq(Err(()));
    }
    let mut receive = pin!(radio.wait_for_irq());
    let mut outbound_changed = pin!(context.outbound.wait_changed());

    let eligible_at_ms = next
        .map(|queued| {
            queued
                .eligible_at_ms
                .max(budget_ready_ms)
                .min(queued.expires_at_ms)
        })
        .unwrap_or(u64::MAX);

    let wait_ms = eligible_at_ms
        .min(noise_floor_at_ms)
        .saturating_sub(context.platform.now_millis())
        .min(u32::MAX as u64) as u32;
    let mut timer = pin!(delay.delay_ms(wait_ms));
    poll_fn(|cx| {
        if outbound_changed.as_mut().poll(cx).is_ready() {
            return Poll::Ready(RadioWait::OutboundChanged);
        }
        if let Poll::Ready(result) = receive.as_mut().poll(cx) {
            return Poll::Ready(RadioWait::Irq(result));
        }
        if timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(if noise_floor_at_ms < eligible_at_ms {
                RadioWait::NoiseFloorDue
            } else {
                RadioWait::OutboundDue
            });
        }
        Poll::Pending
    })
    .await
}

async fn apply_repeater_rules<P: Platform, S: Storage>(
    context: &AppContext<P, S>,
    packet: Packet,
    snr_quarters: i16,
    node_hash: &[u8],
) {
    match prepare_forward(context, packet, snr_quarters, node_hash).await {
        ForwardDecision::Forward { packet, signature } => {
            queue_repeater_packet(context, packet, signature, node_hash, "forward").await;
        }
        ForwardDecision::Ack {
            packet,
            signature,
            wait_ms,
        } => {
            let multi_acks = context.with_config(|config| config.multi_acks()).await;
            let Ok(encoded) = packet.encode() else {
                error!("Protocol repeater: ACK encode failed");
                return;
            };
            let airtime_ms = context
                .with_config(|config| config.radio().packet_airtime_ms(encoded.len()))
                .await;
            let delay_ms =
                forwarding_delay_ms(signature, node_hash, airtime_ms).saturating_add(wait_ms);
            match context.enqueue_ack_forward(packet, signature, delay_ms, multi_acks) {
                Ok(true) => {}
                Ok(false) => {
                    context.duplicates_direct.fetch_add(1, Ordering::Relaxed);
                }
                Err(OutboundError::QueueFull) => error!("ACK forward: outbound queue full"),
            }
        }
        ForwardDecision::Capture { packet, signature } => {
            queue_repeater_packet(context, packet, signature, node_hash, "capture").await;
        }
        ForwardDecision::Drop(reason) => {
            info!("Protocol repeater: drop: {}", reason);
        }
        ForwardDecision::DoNotForward => {}
    }
}

async fn queue_repeater_packet<P: Platform, S: Storage>(
    context: &AppContext<P, S>,
    packet: Packet,
    signature: [u8; 8],
    node_hash: &[u8],
    action: &'static str,
) {
    let Ok(encoded) = packet.encode() else {
        error!("Protocol repeater: {} encode failed", action);
        return;
    };
    if encoded.len() > FORWARD_BUFFER_LEN {
        warn!(
            "Protocol repeater: encoded {} too long: {} bytes",
            action,
            encoded.len()
        );
        return;
    }

    let encoded_len = encoded.len();
    let delay_ms = if packet.route_type.is_flood() {
        context
            .with_config(|config| {
                flood_forwarding_delay_ms(
                    signature,
                    node_hash,
                    config.radio().packet_airtime_ms(encoded_len),
                    config.tier(),
                )
            })
            .await
    } else {
        let airtime_ms = context
            .with_config(|config| config.radio().packet_airtime_ms(encoded_len))
            .await;
        forwarding_delay_ms(signature, node_hash, airtime_ms)
    };
    match context.enqueue_forward(encoded, delay_ms, signature) {
        Ok(true) => {}
        Ok(false) => {
            increment_route_counter(
                packet.route_type,
                &context.duplicates_direct,
                &context.duplicates_flood,
            );
            info!("Protocol repeater: drop: duplicate");
            return;
        }
        Err(OutboundError::QueueFull) => {
            error!("Protocol repeater: outbound queue full");
            return;
        }
    }

    info!(
        "Protocol repeater: queued {} {} bytes, eligible in {} ms",
        action, encoded_len, delay_ms
    );
}

async fn prepare_forward<P: Platform, S: Storage>(
    context: &AppContext<P, S>,
    packet: Packet,
    snr_quarters: i16,
    node_hash: &[u8],
) -> ForwardDecision {
    if !context.with_config(|config| config.repeat_enabled()).await {
        return ForwardDecision::DoNotForward;
    }
    if matches!(
        packet.payload.kind(),
        PayloadKind::Reserved(_) | PayloadKind::RawCustom
    ) {
        return ForwardDecision::Drop("unsupported payload kind");
    }

    match packet.payload.kind() {
        PayloadKind::Trace => prepare_trace_forward(packet, snr_quarters, node_hash),
        PayloadKind::Ack | PayloadKind::Multipart if packet.route_type.is_direct() => {
            prepare_direct_ack_forward(packet, node_hash)
        }
        _ if packet.route_type.is_flood() => {
            prepare_flood_forward(context, packet, node_hash).await
        }
        _ if packet.route_type.is_direct() => prepare_direct_forward(packet, node_hash),
        _ => ForwardDecision::Drop("unknown route"),
    }
}

async fn prepare_flood_forward<P: Platform, S: Storage>(
    context: &AppContext<P, S>,
    mut packet: Packet,
    node_hash: &[u8],
) -> ForwardDecision {
    if !matches!(
        packet.route_type,
        RouteType::Flood | RouteType::TransportFlood
    ) {
        return ForwardDecision::Drop("not flood routed");
    }

    let captured = if packet.route_type == RouteType::Flood {
        match context
            .with_config(|config| {
                if !config.region_capture() {
                    return Ok(false);
                }
                if packet
                    .normal_path()
                    .is_none_or(|path| path.hop_count() != 0)
                {
                    return Ok(false);
                }
                config.regions().apply_default_scope(&mut packet)
            })
            .await
        {
            Ok(captured) => captured,
            Err(_) => return ForwardDecision::Drop("default region scope failed"),
        }
    } else {
        false
    };

    let Some((unscoped, max_unscoped_hops, max_advert_hops, loop_detection)) = context
        .with_config(|config| {
            config.regions().match_flood_region(&packet).map(|region| {
                (
                    region.is_wildcard(),
                    config.flood_max_unscoped_hops(),
                    config.flood_max_advert_hops(),
                    config.loop_detection(),
                )
            })
        })
        .await
    else {
        return ForwardDecision::Drop("unknown or denied flood region");
    };

    let Some(path) = packet.normal_path() else {
        return ForwardDecision::Drop("flood packet without normal path");
    };
    let hop_count = path.hop_count();
    if loop_detection.detects_loop(path, node_hash) {
        return ForwardDecision::Drop("loop detected");
    }
    if packet.payload.kind() == PayloadKind::Advert && hop_count >= max_advert_hops as usize {
        return ForwardDecision::DoNotForward;
    }
    if unscoped && hop_count >= max_unscoped_hops as usize {
        return ForwardDecision::DoNotForward;
    }

    // Capture changes the flood routing namespace. Derive the signature only after
    // that transformation so scoped and unscoped copies deduplicate independently.
    let signature = match packet.dedup_signature() {
        Ok(signature) => signature,
        Err(_) => return ForwardDecision::Drop("dedup signature failed"),
    };
    if packet.append_flood_hop(node_hash).is_err() {
        return ForwardDecision::DoNotForward;
    }

    if captured {
        ForwardDecision::Capture { packet, signature }
    } else {
        ForwardDecision::Forward { packet, signature }
    }
}

fn prepare_direct_ack_forward(mut packet: Packet, node_hash: &[u8]) -> ForwardDecision {
    let (ack, wait_ms) = match &mut packet.payload {
        Payload::Ack(_) => (None, 0),
        Payload::Multipart(payload) if payload.sub_type == PayloadKind::Ack => {
            let ack = match AckPayload::decode(&payload.sub_payload) {
                Ok(ack) => ack,
                Err(_) => return ForwardDecision::Drop("invalid multipart ACK"),
            };
            let wait_ms = (u32::from(payload.remaining) + 1) * MULTI_ACK_SPACING_MS;
            // Ignore the count in duplicate detection, retaining the multipart
            // namespace until prepare_direct_forward has computed the signature.
            payload.remaining = 0;
            (Some(ack), wait_ms)
        }
        _ => return ForwardDecision::Drop("unsupported multipart subtype"),
    };
    match prepare_direct_forward(packet, node_hash) {
        ForwardDecision::Forward {
            mut packet,
            signature,
        } => {
            if let Some(ack) = ack {
                packet.payload = Payload::Ack(ack);
            }
            ForwardDecision::Ack {
                packet,
                signature,
                wait_ms,
            }
        }
        other => other,
    }
}

fn prepare_direct_forward(mut packet: Packet, node_hash: &[u8]) -> ForwardDecision {
    if !matches!(
        packet.route_type,
        RouteType::Direct | RouteType::TransportDirect
    ) {
        return ForwardDecision::Drop("not direct routed");
    }

    let Some(path) = packet.normal_path() else {
        return ForwardDecision::Drop("direct packet without normal path");
    };
    if path.hop_count() == 0 {
        return ForwardDecision::DoNotForward;
    }

    let signature = match packet.dedup_signature() {
        Ok(signature) => signature,
        Err(_) => return ForwardDecision::Drop("dedup signature failed"),
    };
    match packet.consume_direct_hop(node_hash) {
        Ok(true) => ForwardDecision::Forward { packet, signature },
        Ok(false) => ForwardDecision::DoNotForward,
        Err(_) => ForwardDecision::Drop("direct path mutation failed"),
    }
}

fn prepare_trace_forward(
    mut packet: Packet,
    snr_quarters: i16,
    node_hash: &[u8],
) -> ForwardDecision {
    if packet.route_type != RouteType::Direct {
        return ForwardDecision::Drop("trace is not direct routed");
    }
    if !matches!(&packet.path, RoutePath::Trace(_)) {
        return ForwardDecision::Drop("trace packet without trace path");
    }
    match packet.trace_is_complete() {
        Ok(true) => return ForwardDecision::DoNotForward,
        Ok(false) => {}
        Err(_) => return ForwardDecision::Drop("trace completion check failed"),
    }
    match packet.trace_next_hop_matches(node_hash) {
        Ok(true) => {}
        Ok(false) => return ForwardDecision::DoNotForward,
        Err(_) => return ForwardDecision::Drop("trace next-hop check failed"),
    }

    let signature = match packet.dedup_signature() {
        Ok(signature) => signature,
        Err(_) => return ForwardDecision::Drop("dedup signature failed"),
    };
    if packet
        .append_trace_snr(snr_quarters.clamp(i8::MIN as i16, i8::MAX as i16) as i8)
        .is_err()
    {
        return ForwardDecision::DoNotForward;
    }

    ForwardDecision::Forward { packet, signature }
}

fn forwarding_delay_ms(signature: [u8; 8], node_hash: &[u8], airtime_ms: u32) -> u32 {
    let window_ms = (airtime_ms / 4).max(FORWARD_DELAY_JITTER_MS);
    forwarding_jitter_seed(signature, node_hash) % (window_ms + 1)
}

fn flood_forwarding_delay_ms(
    signature: [u8; 8],
    node_hash: &[u8],
    airtime_ms: u32,
    tier: u8,
) -> u32 {
    let tier = u64::from(tier.min(10));
    let base_window_ms = u64::from((airtime_ms / 4).max(FORWARD_DELAY_JITTER_MS));
    let minimum_ms = base_window_ms * (10 - tier) / 10;
    let window_ms = base_window_ms * (20 - tier) / 10;
    let jitter_ms = u64::from(forwarding_jitter_seed(signature, node_hash)) % (window_ms + 1);
    minimum_ms
        .saturating_add(jitter_ms)
        .min(u64::from(u32::MAX)) as u32
}

fn forwarding_jitter_seed(signature: [u8; 8], node_hash: &[u8]) -> u32 {
    let mut seed = 0x811c_9dc5u32;
    for byte in signature.iter().chain(node_hash.iter()) {
        seed ^= u32::from(*byte);
        seed = seed.wrapping_mul(0x0100_0193);
    }
    seed
}

fn cad_busy_backoff_ms(airtime_ms: u32, symbol_time_ms: u32, attempt: usize, random: u32) -> u32 {
    let minimum_ms =
        CAD_BUSY_BACKOFF_BASE_MS.max(symbol_time_ms.saturating_mul(CAD_BUSY_BACKOFF_SYMBOLS));
    let lower_ms = minimum_ms.max(airtime_ms / 2);
    let window_ms = airtime_ms
        .max(minimum_ms)
        .saturating_mul(1 << attempt.min(2));
    let jitter_ms = ((u64::from(random) * (u64::from(window_ms) + 1)) >> 32) as u32;
    lower_ms.saturating_add(jitter_ms)
}

fn div_ceil_u64(numerator: u64, denominator: u64) -> u64 {
    numerator / denominator + u64::from(!numerator.is_multiple_of(denominator))
}

enum ForwardDecision {
    Forward {
        packet: Packet,
        signature: [u8; 8],
    },
    Capture {
        packet: Packet,
        signature: [u8; 8],
    },
    Ack {
        packet: Packet,
        signature: [u8; 8],
        wait_ms: u32,
    },
    DoNotForward,
    Drop(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_retries_with_a_cap_and_stops_on_success() {
        struct Delay(Vec<u32>);
        impl DelayNs for Delay {
            async fn delay_ns(&mut self, _: u32) {
                unreachable!()
            }
            async fn delay_ms(&mut self, ms: u32) {
                self.0.push(ms);
            }
        }
        let mut attempts = 0;
        let mut delay = Delay(Vec::new());
        embassy_futures::block_on(start_radio(
            async || {
                attempts += 1;
                if attempts < 9 { Err(()) } else { Ok(()) }
            },
            &mut delay,
            &Health::default(),
        ));
        assert_eq!(attempts, 9);
        assert_eq!(
            delay.0,
            [1000, 2000, 4000, 8000, 16000, 32000, 60000, 60000]
        );
    }

    fn ack_packet(size: usize, len: usize, remaining: Option<u8>) -> Packet {
        let hash = alloc::vec![0x42; len];
        Packet {
            route_type: RouteType::Direct,
            transport_codes: None,
            path: RoutePath::Normal(
                Path::new(
                    HashSize::new(size).unwrap(),
                    [alloc::vec![0x11; size], alloc::vec![0x22; size]].concat(),
                )
                .unwrap(),
            ),
            payload: match remaining {
                None => Payload::Ack(AckPayload { ack_hash: hash }),
                Some(remaining) => Payload::Multipart(MultipartPayload {
                    remaining,
                    sub_type: PayloadKind::Ack,
                    sub_payload: hash,
                }),
            },
        }
    }

    #[test]
    fn direct_acks_preserve_extended_hashes_and_consume_one_hop() {
        for size in 1..=3 {
            for len in 4..=6 {
                for remaining in [None, Some(0), Some(1), Some(15)] {
                    let input = ack_packet(size, len, remaining);
                    let input = Packet::decode(&input.encode().unwrap()).unwrap();
                    let ForwardDecision::Ack {
                        packet, wait_ms, ..
                    } = prepare_direct_ack_forward(input, &[0x11; 3])
                    else {
                        panic!("ACK not forwarded")
                    };
                    assert_eq!(
                        packet.normal_path().unwrap().bytes(),
                        alloc::vec![0x22; size]
                    );
                    assert_eq!(
                        packet.payload,
                        Payload::Ack(AckPayload {
                            ack_hash: alloc::vec![0x42; len]
                        })
                    );
                    assert_eq!(wait_ms, remaining.map_or(0, |n| (u32::from(n) + 1) * 300));
                    assert_eq!(Packet::decode(&packet.encode().unwrap()).unwrap(), packet);
                }
            }
        }
    }

    #[test]
    fn multipart_ack_dedup_ignores_remaining_but_keeps_ordinary_namespace() {
        let signature = |remaining| {
            let ForwardDecision::Ack { signature, .. } =
                prepare_direct_ack_forward(ack_packet(1, 4, remaining), &[0x11])
            else {
                panic!("ACK not forwarded")
            };
            signature
        };
        assert_eq!(signature(Some(0)), signature(Some(15)));
        assert_ne!(signature(None), signature(Some(0)));
    }

    #[test]
    fn rejects_invalid_multipart_acks_and_wrong_next_hop() {
        for len in [0, 3, 7] {
            assert!(matches!(
                prepare_direct_ack_forward(ack_packet(1, len, Some(1)), &[0x11]),
                ForwardDecision::Drop(_)
            ));
        }
        assert!(!matches!(
            prepare_direct_ack_forward(ack_packet(1, 4, None), &[0x33]),
            ForwardDecision::Ack { .. }
        ));
        let mut packet = ack_packet(1, 4, Some(1));
        if let Payload::Multipart(payload) = &mut packet.payload {
            payload.sub_type = PayloadKind::Advert;
        }
        assert!(matches!(
            prepare_direct_ack_forward(packet, &[0x11]),
            ForwardDecision::Drop(_)
        ));
    }

    #[test]
    fn mode_names_and_default() {
        assert_eq!(LoopDetection::default(), LoopDetection::Minimal);
        for (name, mode) in [
            ("off", LoopDetection::Off),
            ("minimal", LoopDetection::Minimal),
            ("moderate", LoopDetection::Moderate),
            ("strict", LoopDetection::Strict),
        ] {
            assert_eq!(LoopDetection::parse(name), Some(mode));
            assert_eq!(mode.as_str(), name);
        }
        assert_eq!(LoopDetection::parse("unknown"), None);
    }

    #[test]
    fn matches_upstream_thresholds_for_every_mode_and_hash_size() {
        let node_hash = [0xf5, 0xa2, 0x19, 0x88];
        for (mode, thresholds) in [
            (LoopDetection::Off, [None, None, None]),
            (LoopDetection::Minimal, [Some(4), Some(2), Some(1)]),
            (LoopDetection::Moderate, [Some(2), Some(1), Some(1)]),
            (LoopDetection::Strict, [Some(1), Some(1), Some(1)]),
        ] {
            for (index, threshold) in thresholds.into_iter().enumerate() {
                let size = index + 1;
                for matches in 0..=5 {
                    let mut bytes = Vec::new();
                    for _ in 0..matches {
                        bytes.extend_from_slice(&node_hash[..size]);
                        bytes.extend_from_slice(&[0x42; 3][..size]);
                    }
                    let path = Path::new(HashSize::new(size).unwrap(), bytes).unwrap();
                    assert_eq!(
                        mode.detects_loop(&path, &node_hash),
                        threshold.is_some_and(|limit| matches >= limit),
                        "{mode:?}, {size}-byte IDs, {matches} matches",
                    );
                }
            }
        }
    }

    #[test]
    fn wider_hashes_distinguish_collisions_and_other_nodes_loops_are_ignored() {
        let node_hash = [0xf5, 0xa2, 0x19, 0x88];
        let path = Path::new(HashSize::Two, alloc::vec![0xf5, 0x19, 0xf5, 0x19]).unwrap();
        assert!(!LoopDetection::Strict.detects_loop(&path, &node_hash));
        let path = Path::new(HashSize::One, alloc::vec![0xf5, 0x42, 0x43]).unwrap();
        assert!(!LoopDetection::Minimal.detects_loop(&path, &node_hash));
        assert!(LoopDetection::Strict.detects_loop(&path, &node_hash));
    }

    #[test]
    fn categorizes_transport_routes() {
        let direct = AtomicU32::new(0);
        let flood = AtomicU32::new(0);
        for route in [RouteType::Direct, RouteType::TransportDirect] {
            increment_route_counter(route, &direct, &flood);
        }
        assert_eq!(direct.load(Ordering::Relaxed), 2);
        assert_eq!(flood.load(Ordering::Relaxed), 0);
        for route in [RouteType::Flood, RouteType::TransportFlood] {
            increment_route_counter(route, &direct, &flood);
        }
        assert_eq!(direct.load(Ordering::Relaxed), 2);
        assert_eq!(flood.load(Ordering::Relaxed), 2);
    }

    fn queued(eligible_at_ms: u64) -> QueuedTransmit {
        QueuedTransmit {
            expires_at_ms: OUTBOUND_MAX_QUEUE_AGE_MS,
            eligible_at_ms,
            tx_attempts: 0,
            cad_attempts: 0,
            packet: Vec::new(),
            dedup_signature: None,
            post_tx_action: None,
            is_forward: false,
        }
    }

    #[test]
    fn cad_backoff_uses_full_windows_and_caps_growth() {
        for (attempt, upper_ms) in [
            (0, 1200),
            (1, 2000),
            (2, 3600),
            (15, 3600),
            (usize::MAX, 3600),
        ] {
            assert_eq!(cad_busy_backoff_ms(800, 5, attempt, 0), 400);
            assert_eq!(cad_busy_backoff_ms(800, 5, attempt, u32::MAX), upper_ms);
            let midpoint = cad_busy_backoff_ms(800, 5, attempt, u32::MAX / 2);
            assert!(
                midpoint > 655,
                "randomness must extend beyond a payload byte"
            );
            assert!(midpoint < upper_ms);
        }
        assert_eq!(cad_busy_backoff_ms(0, 5, 0, 0), 20);
        assert_eq!(cad_busy_backoff_ms(0, 5, 0, u32::MAX), 40);
    }

    #[test]
    fn flood_windows_are_bounded_and_node_specific() {
        for airtime in [0u32, 1, 400, 480, 484, 801, u32::MAX] {
            for tier in 0..=10 {
                let window = u64::from((airtime / 4).max(120));
                let minimum = (window * (10 - u64::from(tier)) / 10) as u32;
                let maximum = minimum + (window * (20 - u64::from(tier)) / 10) as u32;
                for node in 0..100u8 {
                    let delay = flood_forwarding_delay_ms([7; 8], &[node], airtime, tier);
                    assert!((minimum..=maximum).contains(&delay));
                }
            }
        }
        for node in 0..100u8 {
            let hilltop = flood_forwarding_delay_ms([7; 8], &[node], 800, 10);
            let valley = flood_forwarding_delay_ms([7; 8], &[node], 800, 0);
            assert!((0..=200).contains(&hilltop));
            assert!((200..=600).contains(&valley));
            assert!(hilltop <= valley);
        }
        assert_ne!(
            flood_forwarding_delay_ms([7; 8], &[1], 400, 0),
            flood_forwarding_delay_ms([7; 8], &[2], 400, 0)
        );
        assert_eq!(
            flood_forwarding_delay_ms([7; 8], &[1], 400, 255),
            flood_forwarding_delay_ms([7; 8], &[1], 400, 10)
        );
        let _ = flood_forwarding_delay_ms([7; 8], &[1], u32::MAX, 0);
    }

    #[test]
    fn direct_forwarding_jitter_scales_with_airtime() {
        for airtime in [0, 1, 400, 801, u32::MAX] {
            for node in 0..100u8 {
                let delay = forwarding_delay_ms([7; 8], &[node], airtime);
                assert!((0..=(airtime / 4).max(120)).contains(&delay));
                assert_eq!(
                    delay,
                    flood_forwarding_delay_ms([7; 8], &[node], airtime, 10)
                );
                if airtime <= 480 {
                    assert_eq!(delay, forwarding_delay_ms([7; 8], &[node], 480));
                }
                assert_eq!(delay, forwarding_delay_ms([7; 8], &[node], airtime));
            }
        }
        assert_ne!(
            forwarding_delay_ms([7; 8], &[1], 800),
            forwarding_delay_ms([7; 8], &[2], 800)
        );
    }

    #[test]
    fn airtime_budget_distinguishes_packets_that_can_refill_from_those_that_never_fit() {
        let mut budget = AirtimeBudget::new(0, 10);
        assert_eq!(budget.ready_at_ms(0, 36_001, 10), Some(0));
        assert_eq!(budget.ready_at_ms(0, 36_001, 1), None);
        budget.record_transmit(0, 2_000, 1);
        assert_eq!(budget.ready_at_ms(0, 36_000, 1), Some(200_000));
        assert_eq!(budget.ready_at_ms(200_000, 36_001, 1), None);
        assert_eq!(budget.ready_at_ms(200_000, 36_000, 1), Some(200_000));
        assert_eq!(budget.ready_at_ms(200_000, 36_001, 100), Some(200_000));
    }

    #[test]
    fn cad_deferral_preserves_packet_and_capacity_and_allows_other_traffic() {
        let channel = SortedOutboundChannel::new(2);
        let mut packet = queued(100);
        packet.packet = alloc::vec![1, 2, 3];
        packet.dedup_signature = Some([7; 8]);
        packet.is_forward = true;
        packet.tx_attempts = 1;
        packet.cad_attempts = 3;
        channel.try_send(packet).unwrap();
        let current = channel.take_first().unwrap();
        // Another producer may fill the remaining slot while CAD is running.
        channel.try_send(queued(200)).unwrap();
        channel.defer_current(current, 300);
        assert_eq!(channel.len(), 2);
        assert!(channel.try_send(queued(150)).is_err());
        assert_eq!(channel.next().unwrap().eligible_at_ms, 200);
        channel.take_first().unwrap();
        channel.complete_current();
        let deferred = channel.take_first().unwrap();
        assert_eq!(deferred.eligible_at_ms, 300);
        assert_eq!(deferred.packet, alloc::vec![1, 2, 3]);
        assert_eq!(deferred.dedup_signature, Some([7; 8]));
        assert!(deferred.is_forward);
        assert_eq!(deferred.tx_attempts, 1);
        assert_eq!(deferred.expires_at_ms, OUTBOUND_MAX_QUEUE_AGE_MS);
        assert_eq!(deferred.cad_attempts, 3);
        channel.complete_current();
        assert_eq!(channel.len(), 0);
    }

    #[test]
    fn sorted_outbound_channel_orders_and_bounds_all_retained_packets() {
        let channel = SortedOutboundChannel::new(2);
        assert!(channel.try_send(queued(200)).is_ok());
        assert!(channel.try_send(queued(100)).is_ok());
        assert_eq!(channel.len(), 2);
        assert_eq!(channel.next().map(|next| next.eligible_at_ms), Some(100));
        assert!(channel.try_send(queued(50)).is_err());

        let current = channel.take_first().expect("earliest packet");
        assert_eq!(current.eligible_at_ms, 100);
        assert_eq!(channel.len(), 2);
        assert!(channel.try_send(queued(50)).is_err());

        channel.complete_current();
        assert_eq!(channel.len(), 1);
        assert!(channel.try_send(queued(50)).is_ok());
        assert_eq!(channel.next().map(|next| next.eligible_at_ms), Some(50));
    }
}
