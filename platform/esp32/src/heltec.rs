use crate::{EspPlatform, EspStorage, RadioDelay};
use alloc::{format, string::String};
use core::{
    future::{Future, poll_fn},
    pin::pin,
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};
use defmt::{debug, error, info, warn};
use embedded_hal_async::delay::DelayNs as _;
use esp_hal::{
    Blocking,
    analog::adc::{Adc, AdcCalCurve, AdcConfig, AdcPin, Attenuation},
    gpio::{Flex, Input, InputConfig, Level, Output, OutputConfig},
    peripherals::{ADC1, GPIO1, GPIO37, RNG, WIFI},
    rng::{Trng, TrngSource},
};
use esp_radio::wifi::{AuthenticationMethod, Config, ap::AccessPointConfig, sta::StationConfig};
use mcrs_repeater::{
    app::{AppContext, config::RadioConfig},
    memory::MemoryProfile,
    platform::{Battery, Platform, Radio, ReceivedPacket, Storage},
};
use static_cell::StaticCell;

pub type RadioOutput = Output<'static>;
pub type RadioInput = Input<'static>;

pub type BatteryAdc<'d> = Adc<'d, ADC1<'d>, Blocking>;
pub type BatterySensePin<'d> = AdcPin<GPIO1<'d>, ADC1<'d>, AdcCalCurve<ADC1<'d>>>;

const OTA_AP_IP: embassy_net::Ipv4Address = embassy_net::Ipv4Address::new(192, 168, 4, 1);
const OTA_AP_PREFIX: u8 = 24;
const OTA_HTTP_PORT: u16 = 80;
const NTP_PORT: u16 = 123;
const NTP_UNIX_EPOCH_OFFSET: u32 = 2_208_988_800;
const NTP_RETRY_SECONDS: u64 = 60;
const NTP_REFRESH_SECONDS: u64 = 60 * 60;
const NTP_MAX_BACKWARD_STEP_SECONDS: u32 = 60;
static NTP_SYNCED_AFTER_BOOT: AtomicBool = AtomicBool::new(false);
const OTA_DHCP_SERVER_PORT: u16 = 67;
const OTA_DHCP_CLIENT_PORT: u16 = 68;
const OTA_CLIENT_IP: embassy_net::Ipv4Address = embassy_net::Ipv4Address::new(192, 168, 4, 2);
const DHCP_PACKET_LEN: usize = 300;
const DHCP_COOKIE: [u8; 4] = [99, 130, 83, 99];
const BATTERY_STABILIZE_MS: u32 = 10;
const BATTERY_ADC_DISCARD_SAMPLES: u32 = 8;
const BATTERY_ADC_SAMPLES: u32 = 8;
// Heltec v3/v4 upstream firmware uses ADC_MULTIPLIER 5.42. The esp-hal
// calibrated result here matches the raw 10-bit ADC voltage term used by
// upstream, so the same board multiplier is still required.
const BATTERY_DIVIDER_SCALE_MILLI: u32 = 5420;
pub(crate) const MEMORY_PROFILE: MemoryProfile = MemoryProfile::new(160 * 1024, 8, 16, 64, 256);
pub(crate) const STORAGE_LAYOUT: mcrs_repeater::platform::storage::Layout =
    mcrs_repeater::platform::storage::Layout {
        partition_label: "meshcore",
        partition_size: 256 * 1024,
        max_file_size: 4096,
    };

pub struct WifiResources {
    pub wifi: WIFI<'static>,
}

pub struct BatteryMonitor<'d> {
    pub adc: BatteryAdc<'d>,
    pub sense: BatterySensePin<'d>,
    pub ctrl: Flex<'d>,
    pub ctrl_active_level: Level,
    pub ctrl_inactive_level: Level,
}

pub trait RadioFrontend {
    fn set_rx_mode(&mut self);
    fn set_tx_mode(&mut self);
    fn shutdown(&mut self);
}

#[allow(dead_code)]
pub struct NoRadioFrontend;

impl RadioFrontend for NoRadioFrontend {
    fn set_rx_mode(&mut self) {}
    fn set_tx_mode(&mut self) {}
    fn shutdown(&mut self) {}
}

pub fn generate_identity_seed(rng: RNG<'_>, adc: ADC1<'_>) -> [u8; 32] {
    // Enable entropy only while creating the identity, before ADC1 is used by
    // the battery monitor. Drop the TRNG before disabling its source.
    let _entropy = TrngSource::new(rng, adc);
    let rng = Trng::try_new().expect("identity entropy source enabled");
    let mut seed = [0u8; 32];
    rng.read(&mut seed);

    while seed == [0u8; 32] {
        rng.read(&mut seed);
    }

    seed
}

pub async fn wifi_task(
    wifi: &mut WifiResources,
    context: &AppContext<EspPlatform, EspStorage>,
) -> ! {
    if context
        .with_config(|config| config.wifi().ssid().is_empty())
        .await
    {
        run_ota_ap_mode(wifi, context).await
    }

    let (controller, interfaces) =
        match esp_radio::wifi::new(wifi.wifi.reborrow(), Default::default()) {
            Ok(wifi) => wifi,
            Err(error) => {
                error!("Wi-Fi: device init failed: {}", error);
                core::future::pending::<()>().await;
                unreachable!()
            }
        };
    run_ota_station_mode(controller, interfaces.station, context).await
}

async fn run_ota_ap_mode(
    wifi: &mut WifiResources,
    context: &AppContext<EspPlatform, EspStorage>,
) -> ! {
    let mut stack_resources = embassy_net::StackResources::<4>::new();
    context
        .platform
        .set_ota_address(Some(core::net::SocketAddrV4::new(OTA_AP_IP, OTA_HTTP_PORT)));
    loop {
        wait_for_ota_requested_idle(context, true).await;

        {
            let (controller, interfaces) =
                match esp_radio::wifi::new(wifi.wifi.reborrow(), Default::default()) {
                    Ok(wifi) => wifi,
                    Err(error) => {
                        error!("Wi-Fi: device init failed: {}", error);
                        context.platform.stop_ota();
                        continue;
                    }
                };

            run_ota_ap_session(
                controller,
                interfaces.access_point,
                &mut stack_resources,
                context,
            )
            .await;
            // The network runner and controller are dropped before the next
            // session. Controller drop stops and deinitializes the Wi-Fi radio.
        }
        info!("OTA: Wi-Fi adapter shut down");
    }
}

async fn run_ota_ap_session<'a>(
    mut controller: esp_radio::wifi::WifiController<'a>,
    device: esp_radio::wifi::Interface<'a>,
    stack_resources: &mut embassy_net::StackResources<4>,
    context: &AppContext<EspPlatform, EspStorage>,
) {
    let net_config = embassy_net::Config::ipv4_static(embassy_net::StaticConfigV4 {
        address: embassy_net::Ipv4Cidr::new(OTA_AP_IP, OTA_AP_PREFIX),
        gateway: None,
        dns_servers: Default::default(),
    });
    let (stack, mut runner) = embassy_net::new(
        device,
        net_config,
        stack_resources,
        context.platform.now_millis(),
    );
    let mut runner = pin!(runner.run());
    let mut dhcp_rx_meta = [embassy_net::udp::PacketMetadata::EMPTY; 1];
    let mut dhcp_tx_meta = [embassy_net::udp::PacketMetadata::EMPTY; 1];
    let mut dhcp_rx_buffer = [0u8; 576];
    let mut dhcp_tx_buffer = [0u8; DHCP_PACKET_LEN];
    let mut dhcp_socket = embassy_net::udp::UdpSocket::new(
        stack,
        &mut dhcp_rx_meta,
        &mut dhcp_rx_buffer,
        &mut dhcp_tx_meta,
        &mut dhcp_tx_buffer,
    );
    if dhcp_socket.bind(OTA_DHCP_SERVER_PORT).is_err() {
        error!("OTA: DHCP bind failed");
        context.platform.stop_ota();
        return;
    }
    let mut dhcp = pin!(dhcp_server(&dhcp_socket));
    let ssid = ota_ssid(context).await;
    if let Err(error) = start_ota_ap(&mut controller, &ssid).await {
        error!("OTA: AP start failed: {}", error);
        context.platform.stop_ota();
        return;
    }
    info!("OTA: AP started ssid={} url=http://{}/", ssid, OTA_AP_IP,);
    let mut session = pin!(serve_ota_session(stack, context));
    poll_fn(|cx| {
        let _ = runner.as_mut().poll(cx);
        let _ = dhcp.as_mut().poll(cx);
        match session.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(()),
            Poll::Pending => Poll::Pending,
        }
    })
    .await;
    // Dropping the controller stops and deinitializes the AP.
}

async fn run_ota_station_mode<'a>(
    mut controller: esp_radio::wifi::WifiController<'a>,
    device: esp_radio::wifi::Interface<'a>,
    context: &AppContext<EspPlatform, EspStorage>,
) -> ! {
    // Sleep the modem between DTIM beacons while keeping the station connected.
    if let Err(error) = controller.set_power_saving(esp_radio::wifi::PowerSaveMode::Minimum) {
        warn!("Wi-Fi: power saving setup failed: {}", error);
    }

    // DNS and DHCP each use one socket; NTP and OTA use one each; Telnet uses
    // two so it can accept a replacement client while serving the current one.
    #[cfg(not(feature = "mqtt"))]
    const SOCKET_COUNT: usize = 6;
    #[cfg(feature = "mqtt")]
    const SOCKET_COUNT: usize = 6 + mcrs_repeater::app::config::MQTT_SERVER_COUNT;
    static STACK_RESOURCES: StaticCell<embassy_net::StackResources<SOCKET_COUNT>> =
        StaticCell::new();
    let stack_resources = STACK_RESOURCES.init(embassy_net::StackResources::new());
    let (stack, mut runner) = embassy_net::new(
        device,
        embassy_net::Config::dhcpv4(Default::default()),
        stack_resources,
        context.platform.now_millis(),
    );
    let mut runner = pin!(runner.run());
    let mut worker = pin!(async {
        loop {
            let wifi = context.with_config(|config| config.wifi().clone()).await;
            let ssid = String::from(wifi.ssid());
            let password = String::from(wifi.password());
            if ssid.is_empty() {
                warn!("Wi-Fi: configure wifi.ssid");
                embassy_time::Timer::after_secs(30).await;
                continue;
            }
            let config = StationConfig::default()
                .with_ssid(ssid.as_str())
                .with_password(password.clone())
                .with_auth_method(if password.is_empty() {
                    AuthenticationMethod::None
                } else {
                    AuthenticationMethod::Wpa2Personal
                });
            if controller.set_config(&Config::Station(config)).is_err()
                || controller.connect_async().await.is_err()
            {
                warn!("Wi-Fi: station connection failed");
                embassy_time::Timer::after_secs(10).await;
                continue;
            }
            let configured = {
                let mut wait_config = pin!(stack.wait_config_up());
                let mut disconnected = pin!(controller.wait_for_disconnect_async());
                poll_fn(|cx| {
                    if wait_config.as_mut().poll(cx).is_ready() {
                        Poll::Ready(true)
                    } else if disconnected.as_mut().poll(cx).is_ready() {
                        Poll::Ready(false)
                    } else {
                        Poll::Pending
                    }
                })
                .await
            };
            if !configured {
                warn!("Wi-Fi: disconnected before DHCP completed; reconnecting");
                let _ = controller.disconnect_async().await;
                embassy_time::Timer::after_secs(5).await;
                continue;
            }
            if let Some(config) = stack.config_v4() {
                context
                    .platform
                    .set_wifi_status(Some((ssid.clone(), Some(config.address.address()))));
                info!(
                    "Wi-Fi: station connected address={} ota=http://{}:{}/",
                    config.address,
                    config.address.address(),
                    OTA_HTTP_PORT
                );
            } else {
                context
                    .platform
                    .set_wifi_status(Some((ssid.clone(), None)));
                info!("Wi-Fi: station connected");
            }
            let configured_ip = stack
                .config_v4()
                .map(|config| config.address.address());
            {
                let mut server = pin!(serve_ota(stack, context));
                let mut ntp = pin!(ntp_loop(stack, context));
                let mut telnet = pin!(mcrs_repeater::app::telnet::serve(stack, context));
                #[cfg(feature = "mqtt")]
                let mut mqtt1 = pin!(mcrs_repeater::app::mqtt::client::run(
                    stack,
                    context,
                    0,
                    crate::rng::WifiRng::new,
                ));
                #[cfg(feature = "mqtt")]
                let mut mqtt2 = pin!(mcrs_repeater::app::mqtt::client::run(
                    stack,
                    context,
                    1,
                    crate::rng::WifiRng::new,
                ));
                #[cfg(feature = "mqtt")]
                let mut mqtt3 = pin!(mcrs_repeater::app::mqtt::client::run(
                    stack,
                    context,
                    2,
                    crate::rng::WifiRng::new,
                ));
                let mut signal = pin!(context.platform.handle_wifi_signal_requests(&controller));
                let mut disconnected = pin!(controller.wait_for_disconnect_async());
                let mut reported_ip = configured_ip;
                poll_fn(|cx| {
                    let _ = signal.as_mut().poll(cx);
                    if let Poll::Ready(never) = server.as_mut().poll(cx) {
                        match never {}
                    }
                    if let Poll::Ready(never) = ntp.as_mut().poll(cx) {
                        match never {}
                    }
                    if let Poll::Ready(never) = telnet.as_mut().poll(cx) {
                        match never {}
                    }
                    #[cfg(feature = "mqtt")]
                    for mqtt in [&mut mqtt1, &mut mqtt2, &mut mqtt3] {
                        if let Poll::Ready(never) = mqtt.as_mut().poll(cx) {
                            match never {}
                        }
                    }
                    let current_ip = stack
                        .config_v4()
                        .map(|config| config.address.address());
                    if current_ip != reported_ip {
                        context
                            .platform
                            .set_wifi_status(Some((ssid.clone(), current_ip)));
                        reported_ip = current_ip;
                    }
                    if current_ip != configured_ip {
                        warn!(
                            "Wi-Fi: IPv4 address changed from {:?} to {:?}; restarting network services",
                            configured_ip,
                            current_ip
                        );
                        Poll::Ready(())
                    } else if disconnected.as_mut().poll(cx).is_ready() {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
                #[cfg(feature = "mqtt")]
                mcrs_repeater::app::mqtt::client::disconnected(context).await;
            }
            warn!("Wi-Fi: station disconnected; reconnecting");
            let _ = controller.disconnect_async().await;
            context.platform.set_wifi_status(None);
            embassy_time::Timer::after_secs(5).await;
        }
    });
    poll_fn(|cx| {
        let _ = runner.as_mut().poll(cx);
        context.platform.set_ota_address(
            stack.config_v4().map(|config| {
                core::net::SocketAddrV4::new(config.address.address(), OTA_HTTP_PORT)
            }),
        );
        match worker.as_mut().poll(cx) {
            Poll::Ready(never) => match never {},
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

async fn ntp_loop(
    stack: embassy_net::Stack<'_>,
    context: &AppContext<EspPlatform, EspStorage>,
) -> ! {
    loop {
        let host = context
            .with_config(|config| String::from(config.ntp()))
            .await;
        let delay_seconds = match sync_ntp(&context, stack, &host).await {
            Some(unix_seconds) => {
                let current = context.platform.now_seconds();
                let first_sync = !NTP_SYNCED_AFTER_BOOT.swap(true, Ordering::Relaxed);
                let adjusted = if first_sync || unix_seconds >= current {
                    unix_seconds
                } else {
                    unix_seconds.max(current.saturating_sub(NTP_MAX_BACKWARD_STEP_SECONDS))
                };
                context.platform.set_wall_clock(adjusted);
                info!("NTP: synchronized unix={}", adjusted);
                NTP_REFRESH_SECONDS
            }
            None => {
                warn!("NTP: sync failed; retrying");
                NTP_RETRY_SECONDS
            }
        };
        embassy_time::Timer::after_secs(delay_seconds).await;
    }
}

async fn sync_ntp(
    context: &AppContext<EspPlatform, EspStorage>,
    stack: embassy_net::Stack<'_>,
    host: &str,
) -> Option<u32> {
    let addresses = stack
        .dns_query(host, embassy_net::dns::DnsQueryType::A)
        .await
        .ok()?;
    let address = addresses.first().copied()?;
    let mut rx_meta = [embassy_net::udp::PacketMetadata::EMPTY; 1];
    let mut tx_meta = [embassy_net::udp::PacketMetadata::EMPTY; 1];
    let mut rx_buffer = [0u8; 48];
    let mut tx_buffer = [0u8; 48];
    let mut socket = embassy_net::udp::UdpSocket::new(
        stack,
        &mut rx_meta,
        &mut rx_buffer,
        &mut tx_meta,
        &mut tx_buffer,
    );
    socket.bind(0).ok()?;
    let mut request = [0u8; 48];
    request[0] = 0x23;
    request[40..48].copy_from_slice(&context.platform.now_millis().to_be_bytes());
    socket.send_to(&request, (address, NTP_PORT)).await.ok()?;

    let mut response = [0u8; 48];
    let mut timeout = pin!(embassy_time::Timer::after_secs(10));
    let len = poll_fn(|cx| match socket.poll_recv_from(&mut response, cx) {
        Poll::Ready(Ok((len, _))) => Poll::Ready(Some(len)),
        Poll::Ready(Err(_)) => Poll::Ready(None),
        Poll::Pending if timeout.as_mut().poll(cx).is_ready() => Poll::Ready(None),
        Poll::Pending => Poll::Pending,
    })
    .await?;
    if len < response.len() {
        return None;
    }
    let leap = response[0] >> 6;
    let mode = response[0] & 0x07;
    let stratum = response[1];
    if leap == 3
        || !matches!(mode, 4 | 5)
        || !(1..=15).contains(&stratum)
        || response[24..32] != request[40..48]
    {
        return None;
    }
    let ntp_seconds = u32::from_be_bytes(response[40..44].try_into().ok()?);
    ntp_seconds.checked_sub(NTP_UNIX_EPOCH_OFFSET)
}

async fn serve_ota(
    stack: embassy_net::Stack<'_>,
    context: &AppContext<EspPlatform, EspStorage>,
) -> ! {
    loop {
        wait_for_ota_requested_idle(context, true).await;
        serve_ota_session(stack, context).await;
    }
}

async fn serve_ota_session(
    stack: embassy_net::Stack<'_>,
    context: &AppContext<EspPlatform, EspStorage>,
) {
    while context.platform.ota_requested() {
        let mut rx_buffer = [0u8; 2048];
        let mut tx_buffer = [0u8; 2048];
        let mut socket = embassy_net::tcp::TcpSocket::new(stack, &mut rx_buffer, &mut tx_buffer);
        if accept_ota_connection(context, &mut socket).await {
            info!("OTA: client connected");
            match handle_ota_connection(context, &mut socket).await {
                OtaConnectionResult::Complete(Ok(())) => {}
                OtaConnectionResult::Complete(Err(error)) => {
                    error!("OTA: request failed: {}", error);
                }
                OtaConnectionResult::Stopped => {
                    warn!("OTA: request aborted");
                }
            }
        }
        socket.abort();
    }
}

async fn accept_ota_connection<'a>(
    context: &AppContext<EspPlatform, EspStorage>,
    socket: &mut embassy_net::tcp::TcpSocket<'a>,
) -> bool {
    let generation = context.platform.ota_generation();
    let mut accept = pin!(socket.accept(OTA_HTTP_PORT));
    poll_fn(|cx| {
        if !context.platform.ota_requested() || context.platform.ota_generation() != generation {
            return Poll::Ready(false);
        }
        context.platform.register_ota_waker(cx.waker());
        match accept.as_mut().poll(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(true),
            Poll::Ready(Err(_)) => Poll::Ready(false),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

enum OtaConnectionResult {
    Complete(Result<(), crate::ota::HttpOtaError>),
    Stopped,
}

async fn handle_ota_connection<'a>(
    context: &AppContext<EspPlatform, EspStorage>,
    socket: &mut embassy_net::tcp::TcpSocket<'a>,
) -> OtaConnectionResult {
    let generation = context.platform.ota_generation();
    let mut connection = pin!(crate::ota::handle_connection(context, socket));
    poll_fn(|cx| {
        if !context.platform.ota_requested() || context.platform.ota_generation() != generation {
            return Poll::Ready(OtaConnectionResult::Stopped);
        }
        context.platform.register_ota_waker(cx.waker());
        match connection.as_mut().poll(cx) {
            Poll::Ready(result) => Poll::Ready(OtaConnectionResult::Complete(result)),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

async fn start_ota_ap(
    controller: &mut esp_radio::wifi::WifiController<'_>,
    ssid: &str,
) -> Result<(), esp_radio::wifi::WifiError> {
    controller.set_config(&Config::AccessPoint(
        AccessPointConfig::default()
            .with_ssid(ssid)
            .with_ssid_hidden(false)
            .with_channel(1)
            .with_auth_method(AuthenticationMethod::None)
            .with_max_connections(1),
    ))
}

async fn ota_ssid<P: Platform, S: Storage>(context: &AppContext<P, S>) -> String {
    let public_key = context.public_key().await;
    format!(
        "meshcore-ota-{:02x}{:02x}{:02x}",
        public_key[0], public_key[1], public_key[2]
    )
}

async fn dhcp_server(socket: &embassy_net::udp::UdpSocket<'_>) -> ! {
    let mut request = [0u8; 576];
    let mut response = [0u8; DHCP_PACKET_LEN];
    loop {
        let Ok((len, _)) = socket.recv_from(&mut request).await else {
            continue;
        };
        let Some(response_len) = build_dhcp_response(&request[..len], &mut response) else {
            continue;
        };
        let destination = embassy_net::IpEndpoint::new(
            embassy_net::IpAddress::Ipv4(embassy_net::Ipv4Address::BROADCAST),
            OTA_DHCP_CLIENT_PORT,
        );
        let _ = socket.send_to(&response[..response_len], destination).await;
    }
}

fn build_dhcp_response(request: &[u8], response: &mut [u8; DHCP_PACKET_LEN]) -> Option<usize> {
    if request.len() < 240
        || request[0] != 1
        || request[1] != 1
        || request[2] != 6
        || request[236..240] != DHCP_COOKIE
    {
        return None;
    }

    let message_type = dhcp_message_type(&request[240..])?;
    let reply_type = match message_type {
        1 => 2, // DISCOVER -> OFFER
        3 => 5, // REQUEST -> ACK
        _ => return None,
    };

    response.fill(0);
    response[0] = 2;
    response[1..4].copy_from_slice(&request[1..4]);
    response[4..8].copy_from_slice(&request[4..8]);
    response[10..12].copy_from_slice(&request[10..12]);
    response[16..20].copy_from_slice(&OTA_CLIENT_IP.octets());
    response[20..24].copy_from_slice(&OTA_AP_IP.octets());
    response[24..28].copy_from_slice(&request[24..28]);
    response[28..44].copy_from_slice(&request[28..44]);
    response[236..240].copy_from_slice(&DHCP_COOKIE);

    let mut offset = 240;
    offset = append_dhcp_option(response, offset, 53, &[reply_type])?;
    offset = append_dhcp_option(response, offset, 54, &OTA_AP_IP.octets())?;
    offset = append_dhcp_option(response, offset, 51, &3600u32.to_be_bytes())?;
    offset = append_dhcp_option(response, offset, 1, &[255, 255, 255, 0])?;
    offset = append_dhcp_option(response, offset, 3, &OTA_AP_IP.octets())?;
    response[offset] = 255;
    Some(DHCP_PACKET_LEN)
}

fn dhcp_message_type(mut options: &[u8]) -> Option<u8> {
    while let Some((&code, rest)) = options.split_first() {
        options = rest;
        match code {
            0 => continue,
            255 => return None,
            _ => {
                let (&len, rest) = options.split_first()?;
                let len = len as usize;
                if rest.len() < len {
                    return None;
                }
                if code == 53 && len == 1 {
                    return Some(rest[0]);
                }
                options = &rest[len..];
            }
        }
    }
    None
}

fn append_dhcp_option(response: &mut [u8], offset: usize, code: u8, value: &[u8]) -> Option<usize> {
    let end = offset.checked_add(2)?.checked_add(value.len())?;
    if end >= response.len() || value.len() > u8::MAX as usize {
        return None;
    }
    response[offset] = code;
    response[offset + 1] = value.len() as u8;
    response[offset + 2..end].copy_from_slice(value);
    Some(end)
}

async fn wait_for_ota_requested_idle(
    context: &AppContext<EspPlatform, EspStorage>,
    requested: bool,
) {
    let platform = &context.platform;
    loop {
        if platform.ota_requested() == requested {
            return;
        }

        let generation = platform.ota_generation();
        poll_fn(|cx| {
            if platform.ota_requested() == requested || platform.ota_generation() != generation {
                return Poll::Ready(());
            }

            platform.register_ota_waker(cx.waker());
            if platform.ota_requested() == requested || platform.ota_generation() != generation {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

struct BatterySample {
    adc_millivolts: u32,
    millivolts: u16,
}

enum BatterySampleError {
    AdcRead,
    RawZero,
    Arithmetic,
}

impl BatterySampleError {
    fn log(self) {
        match self {
            Self::AdcRead => error!("Battery: ADC read failed"),
            Self::RawZero => warn!("Battery: ADC raw sample is zero"),
            Self::Arithmetic => error!("Battery: sample conversion failed"),
        }
    }
}

/// A radio with the board's frontend switched to match each operation.
pub struct BoardRadio<R, FRONTEND> {
    receiver: R,
    frontend: FRONTEND,
}

impl<R, FRONTEND> BoardRadio<R, FRONTEND> {
    pub fn new(receiver: R, frontend: FRONTEND) -> Self {
        Self { receiver, frontend }
    }
}

impl<R, FRONTEND> Radio for BoardRadio<R, FRONTEND>
where
    R: Radio,
    FRONTEND: RadioFrontend,
{
    async fn start(&mut self, config: RadioConfig) -> Result<(), ()> {
        self.receiver.start(config).await
    }

    async fn start_receive(&mut self) -> Result<(), ()> {
        self.frontend.set_rx_mode();
        self.receiver.start_receive().await
    }

    async fn wait_for_irq(&mut self) -> Result<(), ()> {
        self.receiver.wait_for_irq().await
    }

    async fn read_received(&mut self, buffer: &mut [u8]) -> Result<Option<ReceivedPacket>, ()> {
        self.receiver.read_received(buffer).await
    }

    async fn channel_is_busy(&mut self) -> Result<bool, ()> {
        self.frontend.set_rx_mode();
        self.receiver.channel_is_busy().await
    }

    async fn sample_noise_floor(&mut self) -> Option<i16> {
        self.receiver.sample_noise_floor().await
    }

    async fn transmit(&mut self, payload: &[u8]) -> Result<(), ()> {
        self.frontend.set_tx_mode();
        let result = self.receiver.transmit(payload).await;
        self.frontend.set_rx_mode();
        result
    }

    async fn shutdown(&mut self) -> Result<(), ()> {
        // Disable the frontend even if the transceiver sleep command fails
        // or stalls. No normal radio operations may run after this point.
        self.frontend.shutdown();
        self.receiver.shutdown().await
    }
}

impl Battery for BatteryMonitor<'_> {
    async fn millivolts(&mut self) -> Option<u16> {
        let mut delay = crate::radio_delay();
        let sample = self.sample(&mut delay).await?;
        debug!(
            "Battery: adc={}mV battery={}mV",
            sample.adc_millivolts, sample.millivolts
        );
        Some(sample.millivolts)
    }
}

impl<'d> BatteryMonitor<'d> {
    /// Disables sensing, including after cancellation during ADC settling.
    pub fn shutdown(&mut self) {
        self.ctrl.set_level(self.ctrl_inactive_level);
    }

    pub fn new(adc: ADC1<'d>, sense: GPIO1<'d>, ctrl: GPIO37<'d>) -> Self {
        let mut adc_config = AdcConfig::new();
        let sense = adc_config.enable_pin_with_cal::<_, AdcCalCurve<_>>(sense, Attenuation::_0dB);
        let adc = Adc::new(adc, adc_config);
        let mut ctrl = Flex::new(ctrl);
        ctrl.apply_input_config(&InputConfig::default());
        ctrl.set_input_enable(true);
        let ctrl_active_level = if ctrl.is_high() {
            Level::Low
        } else {
            Level::High
        };
        let ctrl_inactive_level = opposite_level(ctrl_active_level);
        ctrl.set_level(ctrl_inactive_level);
        ctrl.apply_output_config(&OutputConfig::default());
        ctrl.set_output_enable(true);
        ctrl.set_input_enable(false);
        Self {
            adc,
            sense,
            ctrl,
            ctrl_active_level,
            ctrl_inactive_level,
        }
    }

    async fn sample(&mut self, delay: &mut RadioDelay) -> Option<BatterySample> {
        self.ctrl.set_level(self.ctrl_active_level);
        delay.delay_ms(BATTERY_STABILIZE_MS).await;

        let raw = self.read_adc_average();
        self.ctrl.set_level(self.ctrl_inactive_level);

        let adc_millivolts = match raw {
            Ok(adc_millivolts) => adc_millivolts,
            Err(error) => {
                error.log();
                return None;
            }
        };
        if adc_millivolts == 0 {
            BatterySampleError::RawZero.log();
            return None;
        }

        let adc_millivolts = u64::from(adc_millivolts);
        let Some(millivolts) = adc_millivolts
            .checked_mul(u64::from(BATTERY_DIVIDER_SCALE_MILLI))
            .and_then(|value| value.checked_div(1000))
        else {
            BatterySampleError::Arithmetic.log();
            return None;
        };

        Some(BatterySample {
            adc_millivolts: adc_millivolts.min(u64::from(u32::MAX)) as u32,
            millivolts: millivolts.min(u64::from(u16::MAX)) as u16,
        })
    }

    fn read_adc_average(&mut self) -> Result<u32, BatterySampleError> {
        for _ in 0..BATTERY_ADC_DISCARD_SAMPLES {
            let _ = self.read_adc_sample()?;
        }

        let mut total = 0u32;
        for _ in 0..BATTERY_ADC_SAMPLES {
            total = total
                .checked_add(u32::from(self.read_adc_sample()?))
                .ok_or(BatterySampleError::Arithmetic)?;
        }

        Ok(total / BATTERY_ADC_SAMPLES)
    }

    fn read_adc_sample(&mut self) -> Result<u16, BatterySampleError> {
        loop {
            match self.adc.read_oneshot(&mut self.sense) {
                Ok(value) => return Ok(value),
                Err(nb::Error::WouldBlock) => {}
                Err(nb::Error::Other(())) => return Err(BatterySampleError::AdcRead),
            }
        }
    }
}

pub fn opposite_level(level: Level) -> Level {
    match level {
        Level::High => Level::Low,
        Level::Low => Level::High,
    }
}
