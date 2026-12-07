use crate::{
    SleepRequest,
    app::{
        AppContext,
        config::{Bandwidth, CodingRate, RadioConfig, SpreadingFactor, format_scaled},
        crypto::{encode_cli_text_response, encode_login_response},
        remote::ReplyRoute,
    },
    platform::{
        GnssFixMode, OtaStatus, Platform, Storage,
        sensors::{CHANNEL_SELF, SensorValue},
    },
};
use alloc::{format, string::String, string::ToString, vec, vec::Vec};
use core::fmt::Write;
use defmt::{debug, info, warn};
use embassy_futures::select::{Either, select};
use embedded_io_async::Read;
use mcrs_protocol::{
    PERM_ACL_ADMIN, PERM_ACL_GUEST, Packet, Payload, RepeaterResponsePlaintext, RequestPlaintext,
    TextMessagePlaintext, TextType,
};

const LINE_BUFFER_LEN: usize = 160;
const REMOTE_CLI_REPLY_MAX_LEN: usize = 160;
const REMOTE_CLI_PREFIX: &str = "cli ";
const ANON_REQ_TYPE_REGIONS: u8 = 0x01;
const ANON_REQ_TYPE_OWNER: u8 = 0x02;
const ANON_REQ_TYPE_BASIC: u8 = 0x03;
const REQ_TYPE_GET_STATUS: u8 = 0x01;
const REQ_TYPE_GET_TELEMETRY_DATA: u8 = 0x03;
const REQ_TYPE_GET_NEIGHBOURS: u8 = 0x06;
const REQ_TYPE_GET_OWNER_INFO: u8 = 0x07;
const REPEATER_STATS_LEN: usize = 56;
const FIRMWARE_VERSION: &str = concat!("MCRS ", env!("MESHCORE_FIRMWARE_VERSION"));

pub struct Cli {
    line: [u8; LINE_BUFFER_LEN],
    len: usize,
    last_was_carriage_return: bool,
}

pub enum SerialEcho {
    None,
    Byte,
    Bytes(&'static [u8]),
}

pub struct CliResponse {
    pub text: String,
    pub post_reply: Option<PostReplyAction>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostReplyAction {
    Reboot,
    Sleep(SleepRequest),
}

impl PostReplyAction {
    pub(crate) fn execute<P: Platform, S: Storage>(self, context: &AppContext<P, S>) {
        match self {
            Self::Reboot => context.platform.reboot(),
            Self::Sleep(request) => context.request_sleep(request),
        }
    }
}

impl Cli {
    pub const fn new() -> Self {
        Self {
            line: [0; LINE_BUFFER_LEN],
            len: 0,
            last_was_carriage_return: false,
        }
    }

    pub fn echo_for_byte(&mut self, byte: u8) -> SerialEcho {
        match byte {
            b'\r' => {
                self.last_was_carriage_return = true;
                SerialEcho::Bytes(b"\r\n")
            }
            b'\n' if self.last_was_carriage_return => {
                self.last_was_carriage_return = false;
                SerialEcho::None
            }
            b'\n' => SerialEcho::Bytes(b"\r\n"),
            0x08 | 0x7f if self.len > 0 => {
                self.last_was_carriage_return = false;
                SerialEcho::Bytes(b"\x08 \x08")
            }
            byte if !byte.is_ascii_control() && self.len < self.line.len() => {
                self.last_was_carriage_return = false;
                SerialEcho::Byte
            }
            _ => {
                self.last_was_carriage_return = false;
                SerialEcho::None
            }
        }
    }

    pub async fn accept_byte<P: Platform, S: Storage>(
        &mut self,
        byte: u8,
        context: &AppContext<P, S>,
    ) -> Option<CliResponse> {
        match byte {
            b'\r' | b'\n' => return self.submit(context).await,
            0x08 | 0x7f => {
                self.len = self.len.saturating_sub(1);
            }
            byte if byte.is_ascii_control() => {}
            byte if self.len < self.line.len() => {
                self.line[self.len] = byte;
                self.len += 1;
            }
            _ => {
                warn!("CLI: line too long");
                self.len = 0;
            }
        }
        None
    }

    async fn submit<P: Platform, S: Storage>(
        &mut self,
        context: &AppContext<P, S>,
    ) -> Option<CliResponse> {
        if self.len == 0 {
            return None;
        }

        let command = String::from(core::str::from_utf8(&self.line[..self.len]).unwrap_or(""));
        self.len = 0;

        handle_command(command.trim(), context, CliRequest::serial()).await
    }
}

impl Default for Cli {
    fn default() -> Self {
        Self::new()
    }
}

/// Runs the CLI on the local console, echoing what the user types.
pub(crate) async fn serve_console<P, S, C>(mut console: C, context: &AppContext<P, S>) -> !
where
    P: Platform,
    S: Storage,
    C: Read + embedded_io_async::Write,
{
    let mut cli = Cli::new();
    let mut byte = [0u8];
    let mut at_line_start = true;

    loop {
        // Keep logs off the same line as a partially echoed command.
        let input = if !at_line_start {
            console.read(&mut byte).await
        } else {
            match select(
                console.read(&mut byte),
                crate::platform::CONSOLE_LOG.receive(),
            )
            .await
            {
                Either::First(input) => input,
                Either::Second(line) => {
                    let _ = console.write_all(line.as_bytes()).await;
                    let _ = console.flush().await;
                    continue;
                }
            }
        };
        match input {
            Ok(count) if count > 0 => {
                let echo: &[u8] = match cli.echo_for_byte(byte[0]) {
                    SerialEcho::None => &[],
                    SerialEcho::Byte => {
                        at_line_start = false;
                        &byte
                    }
                    SerialEcho::Bytes(bytes) => bytes,
                };
                if !echo.is_empty() {
                    // The echo is best effort; the command runs either way.
                    let _ = console.write_all(echo).await;
                    let _ = console.flush().await;
                }
                if matches!(byte[0], b'\r' | b'\n') {
                    at_line_start = true;
                }
                if let Some(response) = cli.accept_byte(byte[0], context).await {
                    for line in response.text.lines() {
                        let _ = console.write_all(line.as_bytes()).await;
                        let _ = console.write_all(b"\r\n").await;
                    }
                    let _ = console.flush().await;
                    if let Some(action) = response.post_reply {
                        action.execute(context);
                    }
                }
            }
            Ok(_) => {}
            Err(_) => {
                cli = Cli::new();
                at_line_start = true;
            }
        }
    }
}

pub async fn handle_privileged_tcp_command<P: Platform, S: Storage>(
    command: &str,
    context: &AppContext<P, S>,
) -> Option<CliResponse> {
    handle_command(command.trim(), context, CliRequest::tcp()).await
}

pub async fn handle_remote_packet<P: Platform, S: Storage>(
    packet: &Packet,
    context: &AppContext<P, S>,
) -> Option<alloc::vec::Vec<u8>> {
    if !packet.route_type.is_flood()
        && !(packet.route_type.is_direct()
            && packet_targets_this_node(packet, &context.node_hash().await))
    {
        return None;
    }

    let reply_region = context
        .with_config(|config| {
            let regions = config.regions();
            // Direct requests have no accumulated reverse path. If the reply
            // must flood, use the default scope for an unscoped request. With
            // no default, originate an unscoped reply even if unscoped forwarding
            // is denied, matching the official firmware's reply fallback.
            if packet.route_type.is_direct() && !packet.route_type.has_transport_codes() {
                Some(
                    regions
                        .default_region()
                        .unwrap_or_else(|| regions.wildcard()),
                )
            } else {
                regions.match_reply_region(packet)
            }
        })
        .await;
    if packet.route_type.is_flood() && reply_region.is_none() {
        return None;
    }
    let response = match &packet.payload {
        Payload::AnonymousRequest(payload) => {
            let reply_route = if packet.route_type.is_flood() {
                ReplyRoute::Direct(packet.normal_path()?.reversed())
            } else {
                context
                    .remote_reply_route_for(&payload.sender_pubkey, context.platform.now_millis())
                    .await
                    .unwrap_or(ReplyRoute::Flood(packet.normal_path()?.hash_size()))
            };
            handle_anonymous_request(packet, payload, reply_route, context).await
        }
        Payload::Path(payload) => {
            let now_ms = context.platform.now_millis();
            let decrypted = decrypt_authenticated_payload(payload, context, now_ms).await?;
            let plaintext = mcrs_protocol::PathPlaintext::decode(&decrypted.plaintext).ok()?;
            if context
                .learn_remote_reply_path(&decrypted.sender_pubkey, &plaintext.path, now_ms)
                .await
            {
                debug!(
                    "Remote return path learned: {} hops",
                    plaintext.path.hop_count()
                );
            }
            None
        }
        Payload::Request(payload) => handle_authenticated_request(packet, payload, context).await,
        Payload::TextMessage(payload) => handle_authenticated_text_message(payload, context).await,
        _ => None,
    }?;
    let mut reply = Packet::decode(&response).ok()?;
    if !reply.route_type.is_flood() {
        return Some(response);
    }
    let region = reply_region?;
    context
        .with_config(|config| config.regions().apply_scope(&mut reply, &region))
        .await
        .ok()?;
    reply.encode().ok()
}

async fn handle_anonymous_request<P: Platform, S: Storage>(
    packet: &Packet,
    payload: &mcrs_protocol::AnonymousRequestPayload,
    reply_route: ReplyRoute,
    context: &AppContext<P, S>,
) -> Option<alloc::vec::Vec<u8>> {
    let (decrypted, responder_public_key) = context
        .with_identity(|identity| {
            let decrypted = super::crypto::decrypt_anonymous_request(payload, identity)?;
            Some((decrypted, *identity.public_key()))
        })
        .await?;

    let acl_role = context
        .with_config(|config| config.acl().role(&decrypted.sender_pubkey))
        .await;
    if acl_role == Some(super::acl::Role::Deny) {
        return None;
    }

    let timestamp = plaintext_timestamp(&decrypted.plaintext)?;
    let body = plaintext_body(&decrypted.plaintext)?;

    if let Some(response) = handle_anonymous_subrequest(body, timestamp, context).await {
        let reply_route = if packet.route_type.is_direct() {
            let (&path_length, path_bytes) = body.get(1..)?.split_first()?;
            let (path, _) = mcrs_protocol::Path::decode_wire(path_length, path_bytes).ok()?;
            ReplyRoute::Direct(path)
        } else {
            reply_route
        };
        return super::crypto::encode_response_plaintext(
            &decrypted.shared_secret,
            &decrypted.sender_pubkey,
            &responder_public_key,
            &response,
            reply_route,
        );
    }

    let Ok(body) = core::str::from_utf8(body) else {
        return None;
    };
    let body = body.trim_end_matches('\0').trim();
    let now_ms = context.platform.now_millis();

    let privilege = context
        .with_config(|config| {
            super::remote::login_privilege(body, config.remote_cli_password(), acl_role)
        })
        .await;
    if let Some(privilege) = privilege {
        if !context
            .authenticate_remote_login(
                &payload.sender_pubkey,
                &decrypted.shared_secret,
                privilege,
                timestamp,
                now_ms,
                &reply_route,
            )
            .await
        {
            return None;
        }
        let mut sender = String::new();
        append_hex(&mut sender, &payload.sender_pubkey);
        info!(
            "Remote login accepted: privilege={} pubkey={}",
            remote_privilege_name(privilege),
            sender
        );
        return encode_login_response(
            context,
            packet,
            &decrypted.shared_secret,
            &decrypted.sender_pubkey,
            &responder_public_key,
            acl_permissions_for(privilege),
            reply_route,
        )
        .await;
    }

    let command = body.strip_prefix(REMOTE_CLI_PREFIX).map(str::trim)?;
    if command.is_empty() {
        return None;
    }

    let privilege = context
        .remote_privilege_for(&payload.sender_pubkey, now_ms)
        .await;
    if let Some(privilege) = privilege
        && !context
            .accept_newer_remote_timestamp(&payload.sender_pubkey, privilege, timestamp, now_ms)
            .await
    {
        return None;
    }
    let request = CliRequest::remote_from(
        cli_privilege_for_remote(privilege),
        timestamp,
        payload.sender_pubkey,
    );

    let response = handle_command(command, context, request).await?;
    let reply = encode_remote_cli_reply(
        context,
        &decrypted.shared_secret,
        &decrypted.sender_pubkey,
        &responder_public_key,
        timestamp,
        response.text,
        reply_route,
    )?;
    context.set_remote_reply_action(response.post_reply);
    Some(reply)
}

async fn handle_authenticated_text_message<P: Platform, S: Storage>(
    payload: &mcrs_protocol::DirectEncryptedPayload,
    context: &AppContext<P, S>,
) -> Option<alloc::vec::Vec<u8>> {
    let now_ms = context.platform.now_millis();
    let decrypted = decrypt_authenticated_payload(payload, context, now_ms).await?;
    let responder_public_key = context.public_key().await;
    let plaintext = TextMessagePlaintext::decode(decrypted.unpadded()).ok()?;

    if plaintext.text_type != TextType::CliData {
        return None;
    }
    if !context
        .accept_newer_remote_timestamp(
            &decrypted.sender_pubkey,
            decrypted.privilege,
            plaintext.timestamp,
            now_ms,
        )
        .await
    {
        return None;
    }

    let command = core::str::from_utf8(&plaintext.message).ok()?.trim();
    let (correlation_prefix, command) = split_cli_correlation_prefix(command);
    if command.is_empty() {
        return None;
    }

    let request = CliRequest::remote_from(
        cli_privilege_for_remote(Some(decrypted.privilege)),
        plaintext.timestamp,
        decrypted.sender_pubkey,
    );
    let mut response = handle_command(command, context, request).await?;
    if let Some(prefix) = correlation_prefix {
        response.text.insert_str(0, prefix);
    }
    let reply = encode_remote_cli_reply(
        context,
        &decrypted.shared_secret,
        &decrypted.sender_pubkey,
        &responder_public_key,
        plaintext.timestamp,
        response.text,
        decrypted.reply_route,
    )?;
    context.set_remote_reply_action(response.post_reply);
    Some(reply)
}

fn split_cli_correlation_prefix(command: &str) -> (Option<&str>, &str) {
    let bytes = command.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_hexdigit()
        && bytes[1].is_ascii_hexdigit()
        && bytes[2] == b'|'
    {
        (Some(&command[..3]), command[3..].trim())
    } else {
        (None, command)
    }
}

async fn handle_authenticated_request<P: Platform, S: Storage>(
    packet: &Packet,
    payload: &mcrs_protocol::DirectEncryptedPayload,
    context: &AppContext<P, S>,
) -> Option<Vec<u8>> {
    let now_ms = context.platform.now_millis();
    let decrypted = decrypt_authenticated_payload(payload, context, now_ms).await?;
    let plaintext = RequestPlaintext::decode(decrypted.unpadded()).ok()?;
    let responder_public_key = context.public_key().await;

    if !context
        .accept_newer_remote_timestamp(
            &decrypted.sender_pubkey,
            decrypted.privilege,
            plaintext.timestamp,
            now_ms,
        )
        .await
    {
        return None;
    }

    let response_body =
        handle_binary_request(&plaintext, context, now_ms, decrypted.privilege).await?;
    if packet.route_type.is_flood() {
        let discovered_path = packet.normal_path()?.clone();
        let response = super::crypto::encode_path_response_packet(
            &decrypted.shared_secret,
            &decrypted.sender_pubkey,
            &responder_public_key,
            &response_body,
            discovered_path,
        )?;
        return response.encode().ok();
    }

    super::crypto::encode_response_plaintext(
        &decrypted.shared_secret,
        &decrypted.sender_pubkey,
        &responder_public_key,
        &response_body,
        decrypted.reply_route,
    )
}

async fn decrypt_authenticated_payload<P: Platform, S: Storage>(
    payload: &mcrs_protocol::DirectEncryptedPayload,
    context: &AppContext<P, S>,
    now_ms: u64,
) -> Option<super::crypto::AuthenticatedPlaintext> {
    let sessions = context
        .remote_sessions_matching_source_hash(payload.source_hash, now_ms)
        .await;
    context
        .with_config(|config| {
            let decrypted = super::crypto::decrypt_authenticated_direct_payload(
                payload,
                config.identity(),
                &sessions,
            )?;
            if config.acl().role(&decrypted.sender_pubkey) == Some(super::acl::Role::Deny) {
                return None;
            }
            Some(decrypted)
        })
        .await
}

async fn handle_binary_request<P: Platform, S: Storage>(
    request: &RequestPlaintext,
    context: &AppContext<P, S>,
    now_ms: u64,
    privilege: super::remote::RemotePrivilege,
) -> Option<Vec<u8>> {
    match request.request_data.first().copied()? {
        REQ_TYPE_GET_STATUS => {
            let mut response = Vec::new();
            response.extend_from_slice(&request.timestamp.to_le_bytes());
            encode_status_binary_response(context.status(), &mut response);
            Some(response)
        }
        REQ_TYPE_GET_TELEMETRY_DATA => {
            let mut response = Vec::new();
            response.extend_from_slice(&request.timestamp.to_le_bytes());
            if let Some(millivolts) = context.status().battery_millivolts {
                let centivolts = millivolts.saturating_add(5) / 10;
                SensorValue::Voltage(centivolts).encode_lpp(CHANNEL_SELF, &mut response);
            }
            context.sensor_readings.borrow().encode_lpp(&mut response);
            Some(response)
        }
        REQ_TYPE_GET_NEIGHBOURS => {
            let mut response = Vec::new();
            response.extend_from_slice(&request.timestamp.to_le_bytes());
            if !context
                .encode_neighbours_binary_response(&request.request_data, now_ms, &mut response)
                .await
            {
                return None;
            }
            Some(response)
        }
        REQ_TYPE_GET_OWNER_INFO => Some(
            context
                .with_config(|config| {
                    owner_info_response(request.timestamp, config.node_name(), config.owner_info())
                })
                .await,
        ),
        request_type if privilege != super::remote::RemotePrivilege::Admin => {
            warn!(
                "Remote request denied: type=0x{:02x} privilege={}",
                request_type,
                remote_privilege_name(privilege)
            );
            None
        }
        request_type => {
            warn!("Remote request unsupported: type=0x{:02x}", request_type);
            None
        }
    }
}

async fn handle_anonymous_subrequest<P: Platform, S: Storage>(
    body: &[u8],
    request_timestamp: u32,
    context: &AppContext<P, S>,
) -> Option<Vec<u8>> {
    match body.first().copied()? {
        ANON_REQ_TYPE_BASIC => Some(
            context
                .with_config(|config| {
                    anonymous_basic_response(
                        request_timestamp,
                        context.platform.now_seconds(),
                        config.repeat_enabled(),
                    )
                })
                .await,
        ),
        ANON_REQ_TYPE_REGIONS => {
            let regions = context
                .with_config(|config| config.regions().allowed_names())
                .await;
            let response = RepeaterResponsePlaintext {
                reflected_tag: request_timestamp,
                responder_time: context.platform.now_seconds(),
                body: regions.into_bytes(),
            };
            Some(response.encode())
        }
        ANON_REQ_TYPE_OWNER => Some(
            context
                .with_config(|config| {
                    anonymous_owner_response(
                        request_timestamp,
                        config.node_name(),
                        config.owner_info(),
                        context.platform.now_seconds(),
                    )
                })
                .await,
        ),
        request_type if request_type < b' ' => {
            warn!("Anonymous request unsupported: type=0x{:02x}", request_type);
            None
        }
        _ => None,
    }
}

fn anonymous_basic_response(
    request_timestamp: u32,
    responder_time: u32,
    repeat_enabled: bool,
) -> Vec<u8> {
    let response = RepeaterResponsePlaintext {
        reflected_tag: request_timestamp,
        responder_time,
        body: vec![repeater_features(repeat_enabled)],
    };
    response.encode()
}

fn owner_info_response(request_timestamp: u32, node_name: &str, owner_info: &str) -> Vec<u8> {
    let mut response = Vec::new();
    response.extend_from_slice(&request_timestamp.to_le_bytes());
    response.extend_from_slice(FIRMWARE_VERSION.as_bytes());
    response.push(b'\n');
    response.extend_from_slice(node_name.as_bytes());
    response.push(b'\n');
    response.extend_from_slice(owner_info.as_bytes());
    response
}

fn anonymous_owner_response(
    request_timestamp: u32,
    node_name: &str,
    owner_info: &str,
    responder_time: u32,
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(node_name.as_bytes());
    body.push(b'\n');
    body.extend_from_slice(owner_info.as_bytes());
    let response = RepeaterResponsePlaintext {
        reflected_tag: request_timestamp,
        responder_time,
        body,
    };
    response.encode()
}

fn repeater_features(repeat_enabled: bool) -> u8 {
    if repeat_enabled { 0 } else { 0x80 }
}

fn encode_status_binary_response(status: super::Status, out: &mut Vec<u8>) {
    let response_start = out.len();
    out.resize(response_start + REPEATER_STATS_LEN, 0);
    let stats = &mut out[response_start..response_start + REPEATER_STATS_LEN];
    let mut offset = 0;

    write_u16(stats, &mut offset, status.battery_millivolts.unwrap_or(0));
    write_u16(stats, &mut offset, status.outbound_queue_len);
    write_i16(stats, &mut offset, status.noise_floor_dbm.unwrap_or(0));
    write_i16(
        stats,
        &mut offset,
        status.last_rssi.clamp(i16::MIN, i16::MAX),
    );
    write_u32(stats, &mut offset, status.packets_received);
    write_u32(stats, &mut offset, status.packets_sent);
    write_u32(stats, &mut offset, status.tx_airtime_ms / 1_000);
    write_u32(
        stats,
        &mut offset,
        status.uptime_seconds.min(u32::MAX as u64) as u32,
    );
    write_u32(stats, &mut offset, status.sent_flood);
    write_u32(stats, &mut offset, status.sent_direct);
    write_u32(stats, &mut offset, status.received_flood);
    write_u32(stats, &mut offset, status.received_direct);
    write_u16(
        stats,
        &mut offset,
        status.packet_errors.min(u16::MAX as u32) as u16,
    );
    write_i16(
        stats,
        &mut offset,
        status.last_snr_quarters.clamp(i16::MIN, i16::MAX),
    );
    // MeshCore exposes the low 16 bits of each duplicate counter on the wire.
    write_u16(stats, &mut offset, status.duplicates_direct as u16);
    write_u16(stats, &mut offset, status.duplicates_flood as u16);
    write_u32(stats, &mut offset, status.rx_airtime_ms / 1_000);
    write_u32(stats, &mut offset, status.packet_errors);
}

async fn handle_command<P: Platform, S: Storage>(
    command: &str,
    context: &AppContext<P, S>,
    request: CliRequest,
) -> Option<CliResponse> {
    if !request.allows_command(command) {
        let output = if request.privilege.is_privileged() && command_requires_local_access(command)
        {
            String::from("CLI: denied, command requires serial or telnet")
        } else {
            denied_text()
        };
        return Some(command_response(request, output));
    }

    if let Some(output) = handle_fem_gain_command(command, context).await {
        return Some(command_response(request, output));
    }

    if let Some(seconds) = command.strip_prefix("time ").map(str::trim) {
        let output = handle_time_set_command(context, seconds, request);
        return Some(command_response(request, output));
    }

    if let Some(config) = command.strip_prefix("get ").map(str::trim) {
        let output = handle_get_command(config, context, request).await;
        return Some(command_response(request, output));
    }

    if let Some(config) = command.strip_prefix("set ").map(str::trim) {
        let output = handle_set_command(config, context, request).await;
        return Some(command_response(request, output));
    }

    if let Some(config) = command.strip_prefix("unset ").map(str::trim) {
        let output = handle_unset_command(config, context, request).await;
        return Some(command_response(request, output));
    }

    if command == "region" || command.starts_with("region ") {
        let output = handle_region_command(command, context, request).await;
        return Some(command_response(request, output));
    }

    if command == "wifi status" {
        let output = if !request.privilege.is_privileged() {
            denied_text()
        } else if !context.platform.supports_wifi() {
            String::from("Not supported")
        } else {
            match context.platform.wifi_status().await {
                Some((ssid, ip, signal)) => {
                    let signal = signal
                        .map(|rssi| format!("{rssi} dBm"))
                        .unwrap_or_else(|| String::from("unavailable"));
                    let ip = ip
                        .map(|ip| ip.to_string())
                        .unwrap_or_else(|| String::from("unavailable (DHCP pending/lost)"));
                    format!("Connected to {ssid}\nIP: {ip}, Signal: {signal}")
                }
                None => String::from("Not connected"),
            }
        };
        return Some(command_response(request, output));
    }

    #[cfg(feature = "mqtt")]
    if command == "mqtt status" {
        let output = if request.privilege.is_privileged() {
            let mut output = String::new();
            for index in 0..super::config::MQTT_SERVER_COUNT {
                let state = context.mqtt.get_state(index);
                let _ = write!(&mut output, "MQTT {}: {}", index + 1, state.as_str());
                if let Some(error) = context.mqtt.get_error(index) {
                    let _ = write!(&mut output, " (last error: {})", error.as_str());
                }
                output.push('\n');
            }
            output
        } else {
            denied_text()
        };
        return Some(command_response(request, output));
    }

    #[cfg(feature = "mqtt")]
    if command == "mqtt restart" {
        let output = if request.privilege.is_privileged() {
            context.mqtt.request_restart();
            String::from("OK - MQTT restarting")
        } else {
            denied_text()
        };
        return Some(command_response(request, output));
    }

    if let Some(password) = command.strip_prefix("password ").map(str::trim) {
        let output = if request.privilege.is_privileged() {
            match context
                .update_config_preserving_remote_session(
                    |config| {
                        config.set_remote_cli_password(password);
                        Ok(())
                    },
                    request.remote_sender,
                )
                .await
            {
                Ok(()) => {
                    let password = context
                        .with_config(|config| String::from(config.remote_cli_password()))
                        .await;
                    format!("Password now: {}", password)
                }
                Err(error) => format!("Error: {}", error),
            }
        } else {
            denied_text()
        };
        return Some(command_response(request, output));
    }

    let mut post_reply = None;
    if let Some(text) = gps_poll_command(command, context).await {
        return Some(command_response(request, text));
    }

    let output = match command {
        "" => return None,
        "help" | "?" => help_text(),
        "export config" | "export config all" | "export config delta" => {
            if request.privilege.is_privileged() {
                context
                    .with_config(|config| match command {
                        "export config delta" => config.export_config_delta(),
                        _ => config.export_config(command != "export config all"),
                    })
                    .await
            } else {
                denied_text()
            }
        }
        "lowvoltage" => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else {
                post_reply = Some(PostReplyAction::Sleep(SleepRequest::LowVoltage));
                String::from("OK - entering lowvoltage")
            }
        }
        command if command.split_ascii_whitespace().next() == Some("hibernate") => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else if let Some(duration) = command
                .strip_prefix("hibernate")
                .and_then(|value| parse_hibernate_duration(value.trim()))
            {
                post_reply = Some(PostReplyAction::Sleep(SleepRequest::Hibernate(duration)));
                format!("OK - hibernating for {} minutes", duration.as_secs() / 60)
            } else {
                String::from("Error: expected hibernate <minutes> (1..44640 whole minutes)")
            }
        }
        "reboot" => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else {
                post_reply = Some(PostReplyAction::Reboot);
                String::from("OK - rebooting")
            }
        }
        "ota start" => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else {
                context.platform.start_ota();
                let status = context.platform.ota_status();
                // The bootloader starts at the next reboot, once the reply is out
                if status == OtaStatus::PendingBootloader {
                    post_reply = Some(PostReplyAction::Reboot);
                }
                ota_status_text(status)
            }
        }
        "ota stop" => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else {
                context.platform.stop_ota();
                ota_status_text(context.platform.ota_status())
            }
        }
        "ota status" => ota_status_text(context.platform.ota_status()),
        "reapply profile" => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else {
                match context
                    .update_config(|config| config.reapply_profile())
                    .await
                {
                    Ok(()) => String::from("OK - profile reapplied and saved; reboot to apply"),
                    Err(super::ConfigUpdateError::Invalid(
                        super::config::ConfigError::NoProfile,
                    )) => String::from("No profile selected; config unchanged"),
                    Err(error) => format!("Error - profile not saved: {}", error),
                }
            }
        }
        "erase config" => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else {
                match context.reset_config().await {
                    Ok(()) => {
                        post_reply = Some(PostReplyAction::Reboot);
                        String::from("OK - config reset, rebooting")
                    }
                    Err(error) => format!("Error - config reset failed: {:?}", error),
                }
            }
        }
        "identity" | "id" => {
            let mut output = String::new();
            context
                .with_config(|config| {
                    let _ = writeln!(output, "Identity key source: {}", config.identity_label());
                    let _ = writeln!(output, "Node name: {}", config.node_name());
                    let _ = writeln!(
                        output,
                        "Identity latitude: {}",
                        format_optional_coordinate(config.latitude_microdegrees())
                    );
                    let _ = writeln!(
                        output,
                        "Identity longitude: {}",
                        format_optional_coordinate(config.longitude_microdegrees())
                    );
                })
                .await;
            context
                .with_identity(|identity| {
                    append_hex_line(&mut output, "Identity public key: ", identity.public_key());
                    append_hex_line(&mut output, "Identity node hash: ", identity.node_hash());
                })
                .await;
            output
        }
        "neighbours" | "neighbors" => {
            let mut output = String::new();
            context.write_neighbours_summary(&mut output).await;
            output
        }
        "advert.zerohop" => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else {
                let now = context.platform.now_seconds();
                let position = context.platform.gnss_position();
                let packet = context
                    .with_config(|config| super::discovery::zero_hop_advert(config, position, now))
                    .await;
                enqueue_command_packet(context, packet, "OK - zerohop advert sent").await
            }
        }
        "advert" => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else {
                let now = context.platform.now_seconds();
                let position = context.platform.gnss_position();
                let packet = context
                    .with_config(|config| super::discovery::flood_advert(config, position, now))
                    .await;
                enqueue_command_packet(context, packet, "OK - Advert sent").await
            }
        }
        "discover.neighbours" | "discover.neighbors" => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else {
                let now_ms = context.platform.now_millis();
                let tag = discovery_tag(now_ms);
                let packet = super::discovery::discover_neighbours_request(tag);
                let output = enqueue_command_packet(context, packet, "OK - Discover sent").await;
                if output.starts_with("OK") {
                    context.start_discover_neighbours(tag, now_ms);
                }
                output
            }
        }
        "radio" => {
            let (radio, default_region) = context
                .with_config(|config| {
                    (
                        config.radio(),
                        config
                            .regions()
                            .default_region()
                            .map(|region| region.name)
                            .unwrap_or_else(|| String::from("<null>")),
                    )
                })
                .await;
            format!(
                "Radio: freq={} bw={} sf={} cr=4/{} tx_power={}dBm dutycycle={}% region.default={}",
                format_scaled(radio.receive_frequency_hz, 1_000_000, 3),
                format_scaled(radio.bandwidth.hz(), 1_000, 3),
                radio.spreading_factor.factor(),
                radio.coding_rate.denominator(),
                radio.transmit_power_dbm,
                context
                    .with_config(|config| config.duty_cycle_percent())
                    .await,
                default_region
            )
        }
        "clock" => format!("Clock: {}", context.platform.now_seconds()),
        "clock sync" => {
            if !request.privilege.is_privileged() {
                denied_text()
            } else if request.sender_timestamp == 0 {
                String::from("Error - no remote timestamp available")
            } else if context
                .platform
                .set_wall_clock_if_forward(request.sender_timestamp.saturating_add(1))
            {
                format!("OK - clock set: {}", context.platform.now_seconds())
            } else {
                String::from("Error - clock cannot go backwards")
            }
        }
        "status" => status_text(context),
        "board" => String::from(context.platform.model()),
        "gps" => {
            let diagnostics = context.platform.gnss_diagnostics();
            let enabled = context.with_config(|config| config.gnss_enabled()).await;
            let fix = if !enabled {
                String::from("GPS: disabled (gps.enabled off)")
            } else {
                match context.platform.gnss_status() {
                    Some(fix) if fix.quality > 0 => {
                        // The receiver's own GSA fix type is authoritative; the
                        // satellite count is only a fallback for receivers that do
                        // not send GSA.
                        let level = match diagnostics.and_then(|diagnostics| diagnostics.fix_mode) {
                            Some(GnssFixMode::ThreeDimensional) => "3D",
                            Some(GnssFixMode::TwoDimensional) => "2D",
                            None if fix.satellites >= 4 => "3D",
                            None if fix.satellites == 3 => "2D",
                            None => "",
                        };
                        let label = if level.is_empty() {
                            String::from("GPS: fix")
                        } else {
                            format!("GPS: {level} fix")
                        };
                        format!(
                            "{label}, lat={} lon={} sats={}",
                            format_optional_coordinate(Some(fix.latitude_microdegrees)),
                            format_optional_coordinate(Some(fix.longitude_microdegrees)),
                            fix.satellites
                        )
                    }
                    _ => String::from("GPS: no fix"),
                }
            };
            // Say what the receiver has actually sent, so a quiet receiver is
            // not mistaken for one that is trying to fix.
            match diagnostics.filter(|_| enabled) {
                Some(diagnostics) => format!(
                    "{fix}{}; nmea {}B {} ok {} bad {} gga, view {} cno {} hdop {}, last {}",
                    match diagnostics.seconds_since_fix {
                        Some(seconds) if seconds >= 60 => format!(", fix {}m ago", seconds / 60),
                        Some(seconds) => format!(", fix {seconds}s ago"),
                        None => String::new(),
                    },
                    diagnostics.bytes,
                    diagnostics.sentences,
                    diagnostics.bad_checksums,
                    diagnostics.gga_sentences,
                    match diagnostics.satellites_in_view {
                        Some(count) => format!("{count}"),
                        None => String::from("?"),
                    },
                    match diagnostics.best_cno {
                        Some(cno) => format!("{cno}"),
                        None => String::from("?"),
                    },
                    match diagnostics.hdop_centi {
                        Some(hdop) => format!("{}.{:02}", hdop / 100, hdop % 100),
                        None => String::from("?"),
                    },
                    match diagnostics.seconds_since_sentence {
                        Some(seconds) => format!("{seconds}s ago"),
                        None => String::from("never"),
                    }
                ),
                None => fix,
            }
        }
        "gps.raw" => match context.platform.gnss_raw_sentence() {
            Some((buffer, len)) => String::from_utf8_lossy(&buffer[..len]).into_owned(),
            None => String::from("GPS: no GSV sentence received"),
        },
        "ver" | "version" => String::from(FIRMWARE_VERSION),
        _ => String::from("CLI: unknown command; use help"),
    };

    let mut response = command_response(request, output);
    response.post_reply = post_reply;
    Some(response)
}

/// Handles `gps poll <minutes>`, which powers the receiver now rather than at
/// the next scheduled interval.
async fn gps_poll_command<P: Platform, S: Storage>(
    command: &str,
    context: &AppContext<P, S>,
) -> Option<String> {
    let value = command.strip_prefix("gps poll ").map(str::trim)?;
    let Some(minutes) = value
        .parse::<u32>()
        .ok()
        .filter(|minutes| (1..=1_440).contains(minutes))
    else {
        return Some(String::from("Error, expected 1 to 1440 minutes"));
    };
    if !context.with_config(|config| config.gnss_enabled()).await {
        return Some(String::from("Error - gps.enabled is off"));
    }
    let interval = context
        .with_config(|config| config.gnss_interval_hours())
        .await;
    if interval == 0 {
        return Some(String::from(
            "OK - receiver is already running continuously",
        ));
    }
    if let Some(age) = context
        .platform
        .gnss_diagnostics()
        .and_then(|diagnostics| diagnostics.seconds_since_fix)
        && age <= 900
    {
        return Some(format!("OK - already have a fix from {age}s ago"));
    }
    Some(if context.platform.request_gnss_poll(minutes) {
        format!("OK - polling for a fix for up to {minutes} minutes")
    } else {
        String::from("Error - this board cannot poll on demand")
    })
}

fn command_response(request: CliRequest, text: String) -> CliResponse {
    log_command_output(request, &text);
    CliResponse {
        text,
        post_reply: None,
    }
}

async fn handle_get_command<P: Platform, S: Storage>(
    config: &str,
    context: &AppContext<P, S>,
    request: CliRequest,
) -> String {
    #[cfg(feature = "mqtt")]
    if let Some((index, key)) = parse_mqtt_setting(config) {
        if !request.privilege.is_privileged() {
            return denied_text();
        }
        return context
            .with_config(|app_config| {
                app_config
                    .mqtt(index)
                    .and_then(|mqtt| mqtt.value(key))
                    .map(|value| format!("> {value}"))
                    .unwrap_or_else(|| format!("Unknown config: {config}"))
            })
            .await;
    }
    if let Some(key) = config.strip_prefix("wifi.") {
        if !request.privilege.is_privileged() {
            return denied_text();
        }
        if !context.platform.supports_wifi() {
            return String::from("Not supported");
        }
        return context
            .with_config(|config| match key {
                "ssid" => format!("> {}", config.wifi().ssid()),
                "pass" => format!("> {}", config.wifi().password()),
                "telnet" => format!("> {}", on_off_text(config.wifi().telnet())),
                _ => format!("Unknown config: wifi.{key}"),
            })
            .await;
    }
    match config {
        "usb.console" => {
            context
                .with_config(|config| format!("> {}", on_off_text(config.console_enabled())))
                .await
        }
        "owner.info" => {
            context
                .with_config(|config| format!("> {}", config.owner_info().replace('\n', "|")))
                .await
        }
        "name" => {
            context
                .with_config(|config| format!("> {}", config.node_name()))
                .await
        }
        "radio.rxgain" => {
            context
                .with_config(|config| format!("> {}", config.radio().rx_boost))
                .await
        }
        "radio" => {
            let radio = context.with_config(|config| config.radio()).await;
            format!("> {}", radio.radio_string())
        }
        "tx" => {
            context
                .with_config(|config| format!("> {}", config.radio().transmit_power_dbm))
                .await
        }
        "dutycycle" => {
            context
                .with_config(|config| format!("> {}", config.duty_cycle_percent()))
                .await
        }
        "lat" => {
            context
                .with_config(|config| {
                    format!(
                        "> {}",
                        format_optional_coordinate(config.latitude_microdegrees())
                    )
                })
                .await
        }
        "lon" => {
            context
                .with_config(|config| {
                    format!(
                        "> {}",
                        format_optional_coordinate(config.longitude_microdegrees())
                    )
                })
                .await
        }
        "freq" => {
            context
                .with_config(|config| {
                    format!(
                        "> {}",
                        format_scaled(config.radio().receive_frequency_hz, 1_000_000, 3)
                    )
                })
                .await
        }
        "public.key" => {
            let mut output = String::from("> ");
            append_hex(&mut output, &context.public_key().await);
            output
        }
        "prv.key" if request.privilege.is_privileged() => {
            let mut output = String::from("> ");
            let key = context.with_config(|config| *config.private_key()).await;
            append_hex(&mut output, key.as_bytes());
            output
        }
        "prv.key" => denied_text(),
        "password" if request.privilege.is_privileged() => {
            context
                .with_config(|config| format!("> {}", config.remote_cli_password()))
                .await
        }
        "password" => denied_text(),
        "flood.max.unscoped" => {
            context
                .with_config(|config| format!("> {}", config.flood_max_unscoped_hops()))
                .await
        }
        "flood.max.advert" => {
            context
                .with_config(|config| format!("> {}", config.flood_max_advert_hops()))
                .await
        }
        "repeat" => {
            context
                .with_config(|config| {
                    format!("> {}", super::config::repeat_text(config.repeat_enabled()))
                })
                .await
        }
        "advert.interval" => {
            context
                .with_config(|config| format!("> {}", config.advert_interval_minutes()))
                .await
        }
        "flood.advert.interval" => {
            context
                .with_config(|config| format!("> {}", config.flood_advert_interval_hours()))
                .await
        }
        "lowvoltage.enabled" => {
            context
                .with_config(|config| format!("> {}", config.lowvoltage().enabled))
                .await
        }
        "lowvoltage.sleep" => {
            context
                .with_config(|config| {
                    let mv = config.lowvoltage().sleep_mv;
                    format!("> {}.{}", mv / 1000, mv % 1000 / 100)
                })
                .await
        }
        "lowvoltage.wake" => {
            context
                .with_config(|config| {
                    let mv = config.lowvoltage().wake_mv;
                    format!("> {}.{}", mv / 1000, mv % 1000 / 100)
                })
                .await
        }
        "lowvoltage.interval" => {
            context
                .with_config(|config| format!("> {}", config.lowvoltage().interval_seconds))
                .await
        }
        "sensor.interval" => {
            context
                .with_config(|config| format!("> {}", config.sensor_interval_minutes()))
                .await
        }
        "path.hash.mode" => {
            context
                .with_config(|config| format!("> {}", config.path_hash_mode()))
                .await
        }
        "tier" => {
            context
                .with_config(|config| format!("> {}", config.tier()))
                .await
        }
        "multi.acks" => {
            context
                .with_config(|config| format!("> {}", u8::from(config.multi_acks())))
                .await
        }
        "gps.enabled" => {
            context
                .with_config(|config| format!("> {}", on_off_text(config.gnss_enabled())))
                .await
        }
        "gps.interval" => {
            context
                .with_config(|config| {
                    let hours = config.gnss_interval_hours();
                    if hours == 0 {
                        String::from("> 0 (continuous)")
                    } else if hours == 1 {
                        String::from("> 1 hour")
                    } else {
                        format!("> {hours} hours")
                    }
                })
                .await
        }
        "loop.detect" => {
            context
                .with_config(|config| format!("> {}", config.loop_detection().as_str()))
                .await
        }
        "ntp" => {
            context
                .with_config(|config| format!("> {}", config.ntp()))
                .await
        }
        "status" => status_text(context),
        _ => format!("Unknown config: {}", config),
    }
}

async fn handle_set_command<P: Platform, S: Storage>(
    config: &str,
    context: &AppContext<P, S>,
    request: CliRequest,
) -> String {
    if !request.privilege.is_privileged() {
        return denied_text();
    }

    if config == "ntp" || config.starts_with("ntp ") {
        let host = config.strip_prefix("ntp").unwrap().trim();
        return match context.update_config(|config| config.set_ntp(host)).await {
            Ok(()) => String::from("OK - applies at next NTP sync"),
            Err(error) => format!("Error: {error}"),
        };
    }

    if config == "acl" || config.starts_with("acl ") {
        let mut parts = config.split_ascii_whitespace();
        let _ = parts.next();
        let (Some(key), Some(role), None) = (parts.next(), parts.next(), parts.next()) else {
            return String::from("Error, use set acl <pubkey> admin|deny");
        };
        if !matches!(role, "admin" | "deny") {
            return String::from("Error, use admin|deny (remove with unset acl <pubkey>)");
        }
        return match context
            .update_config(|config| config.set_acl(key, role))
            .await
        {
            Ok(()) => String::from("OK"),
            Err(error) => format!("Error: {error}"),
        };
    }

    #[cfg(feature = "mqtt")]
    if let Some(setting) = config.strip_prefix("mqtt.") {
        let Some((key, value)) = setting.split_once(' ') else {
            return String::from("Error, missing MQTT value");
        };
        let full_key = format!("mqtt.{}", key.trim());
        let Some((index, field)) = parse_mqtt_setting(&full_key) else {
            return String::from("Error, invalid MQTT setting (use mqtt.1 through mqtt.3)");
        };
        // The command line is trimmed before parsing, so an explicit empty
        // string is needed to clear credentials or an audience override.
        let value = match value.trim() {
            "\"\"" => "",
            value => value,
        };
        return match context
            .update_config(|config| config.set_mqtt_value(index, field, value))
            .await
        {
            Ok(()) => String::from("OK - run 'mqtt restart' to apply"),
            Err(error) => format!("Error: {error}"),
        };
    }

    if let Some(value) = config.strip_prefix("usb.console ") {
        let Some(enabled) = parse_bool(value.trim()) else {
            return String::from("Error, invalid usb.console value (expected on or off)");
        };
        return match context
            .update_config(|config| {
                config.set_console_enabled(enabled);
                Ok(())
            })
            .await
        {
            Ok(()) => String::from("OK - reboot to apply"),
            Err(error) => format!("Error: {error}"),
        };
    }

    if let Some(setting) = config.strip_prefix("wifi.") {
        if !context.platform.supports_wifi() {
            return String::from("Not supported");
        }
        let (key, value) = match setting.split_once(' ') {
            Some((key, value)) => (key.trim(), value.trim()),
            None if setting.trim() == "pass" => ("pass", ""),
            None => return String::from("Error, missing Wi-Fi value"),
        };
        let result = match key {
            "ssid" => {
                context
                    .update_config(|config| config.set_wifi_ssid(value))
                    .await
            }
            "pass" => {
                context
                    .update_config(|config| config.set_wifi_password(value))
                    .await
            }
            "telnet" => {
                let Some(enabled) = parse_bool(value) else {
                    return String::from("Error, invalid wifi.telnet value");
                };
                context
                    .update_config(|config| {
                        config.set_wifi_telnet(enabled);
                        Ok(())
                    })
                    .await
            }
            _ => return String::from("Error, unknown Wi-Fi setting"),
        };
        return match result {
            Ok(()) => String::from("OK - reboot to apply"),
            Err(error) => format!("Error: {error}"),
        };
    }

    if let Some(owner_info) = config
        .strip_prefix("owner.info ")
        .or_else(|| (config == "owner.info").then_some(""))
    {
        return match context
            .update_config(|config| {
                config.set_owner_info(owner_info);
                Ok(())
            })
            .await
        {
            Ok(()) => String::from("OK"),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(name) = config.strip_prefix("name ").map(str::trim) {
        return match context
            .update_config(|config| config.set_node_name(name))
            .await
        {
            Ok(()) => {
                let name = context
                    .with_config(|config| String::from(config.node_name()))
                    .await;
                format!("OK - name now: {}", name)
            }
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(password) = config.strip_prefix("password ").map(str::trim) {
        return match context
            .update_config_preserving_remote_session(
                |config| {
                    config.set_remote_cli_password(password);
                    Ok(())
                },
                request.remote_sender,
            )
            .await
        {
            Ok(()) => String::from("OK"),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(seconds) = config.strip_prefix("time ").map(str::trim) {
        return handle_time_set_command(context, seconds, request);
    }

    if let Some(latitude) = config.strip_prefix("lat ").map(str::trim) {
        let Some(latitude) = crate::app::config::parse_latitude_microdegrees(latitude) else {
            return String::from("Error, invalid latitude");
        };
        return match context
            .update_config(|config| config.set_latitude_microdegrees(latitude))
            .await
        {
            Ok(()) => format!(
                "OK - latitude now: {}",
                format_optional_coordinate(
                    context
                        .with_config(|config| config.latitude_microdegrees())
                        .await
                )
            ),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(longitude) = config.strip_prefix("lon ").map(str::trim) {
        let Some(longitude) = crate::app::config::parse_longitude_microdegrees(longitude) else {
            return String::from("Error, invalid longitude");
        };
        return match context
            .update_config(|config| config.set_longitude_microdegrees(longitude))
            .await
        {
            Ok(()) => format!(
                "OK - longitude now: {}",
                format_optional_coordinate(
                    context
                        .with_config(|config| config.longitude_microdegrees())
                        .await
                )
            ),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(hex) = config.strip_prefix("prv.key ").map(str::trim) {
        let Some(key) = super::identity::PrivateKey::from_hex(hex) else {
            return String::from("Error, bad key");
        };

        return match context
            .update_config(|config| {
                config.set_private_key(key);
                Ok(())
            })
            .await
        {
            Ok(()) => {
                let new_identity = super::identity::Identity::from_private_key(key);
                let mut output = String::from("OK, reboot to apply! New pubkey: ");
                append_hex(&mut output, new_identity.public_key());
                output
            }
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(value) = config.strip_prefix("radio.rxgain ").map(str::trim) {
        let Ok(enabled) = value.parse::<bool>() else {
            return String::from("Error, invalid radio.rxgain (expected true or false)");
        };
        return match context
            .update_config(|config| {
                config.set_rx_boost(enabled);
                Ok(())
            })
            .await
        {
            Ok(()) => String::from("OK - reboot to apply"),
            Err(error) => format!("Error: {error}"),
        };
    }

    if let Some(radio_params) = config.strip_prefix("radio ").map(str::trim) {
        let current_radio = context.with_config(|config| config.radio()).await;
        let Some(radio) = parse_radio_config(radio_params, current_radio) else {
            return String::from("Error, invalid radio params");
        };

        return match context
            .update_config(|config| config.set_radio(radio))
            .await
        {
            Ok(()) => String::from("OK - reboot to apply"),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(tx_power) = config.strip_prefix("tx ").map(str::trim) {
        let Ok(tx_power) = tx_power.trim().parse::<i32>() else {
            return String::from("Error, invalid tx power");
        };
        return match context
            .update_config(|config| config.set_transmit_power_dbm(tx_power))
            .await
        {
            Ok(()) => String::from("OK - reboot to apply"),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(percent) = config.strip_prefix("dutycycle ").map(str::trim) {
        let Ok(percent) = percent.parse::<u8>() else {
            return String::from("Error, invalid duty cycle percentage");
        };
        return match context
            .update_config(|config| config.set_duty_cycle_percent(percent))
            .await
        {
            Ok(()) => format!("OK - dutycycle now: {}%", percent),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(hops) = config.strip_prefix("flood.max.unscoped ").map(str::trim) {
        let Some(hops) = crate::app::config::parse_flood_max_hops(hops) else {
            return String::from("Error, invalid flood max hops");
        };
        return match context
            .update_config(|config| config.set_flood_max_unscoped_hops(hops))
            .await
        {
            Ok(()) => format!("OK - flood.max.unscoped now: {}", hops),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(hops) = config.strip_prefix("flood.max.advert ").map(str::trim) {
        let Some(hops) = crate::app::config::parse_flood_max_hops(hops) else {
            return String::from("Error, invalid flood max hops");
        };
        return match context
            .update_config(|config| config.set_flood_max_advert_hops(hops))
            .await
        {
            Ok(()) => format!("OK - flood.max.advert now: {}", hops),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(value) = config.strip_prefix("repeat ").map(str::trim) {
        let Some(enabled) = super::config::parse_repeat(value) else {
            return String::from("Error, invalid repeat setting (expected on or off)");
        };
        return match context
            .update_config(|config| {
                config.set_repeat_enabled(enabled);
                Ok(())
            })
            .await
        {
            Ok(()) => format!("OK - repeat is now {}", if enabled { "ON" } else { "OFF" }),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(minutes) = config.strip_prefix("advert.interval ").map(str::trim) {
        let Ok(mut minutes) = minutes.parse::<u32>() else {
            return String::from(
                "Error, invalid zero-hop advert interval (expected whole minutes, 0 disables)",
            );
        };
        return match context
            .update_config(|config| {
                config.set_advert_interval_minutes(minutes);
                minutes = config.advert_interval_minutes();
                Ok(())
            })
            .await
        {
            Ok(()) => format!("OK - advert.interval now: {}", minutes),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(hours) = config.strip_prefix("flood.advert.interval ").map(str::trim) {
        let Ok(hours) = hours.parse::<u32>() else {
            return String::from(
                "Error, invalid flood advert interval (expected whole hours, 0 disables)",
            );
        };
        return match context
            .update_config(|config| {
                config.set_flood_advert_interval_hours(hours);
                Ok(())
            })
            .await
        {
            Ok(()) => format!("OK - flood.advert.interval now: {}", hours),
            Err(error) => format!("Error: {}", error),
        };
    }

    for key in [
        "lowvoltage.enabled",
        "lowvoltage.sleep",
        "lowvoltage.wake",
        "lowvoltage.interval",
    ] {
        if let Some(value) = config
            .strip_prefix(key)
            .and_then(|s| s.strip_prefix(' '))
            .map(str::trim)
        {
            return match context
                .update_config(|config| config.set_lowvoltage_value(key, value))
                .await
            {
                Ok(()) => format!("OK - {key} now: {value}"),
                Err(error) => format!("Error: {error}"),
            };
        }
    }

    if let Some(minutes) = config.strip_prefix("sensor.interval ").map(str::trim) {
        let Ok(minutes) = minutes.parse::<u32>() else {
            return String::from(
                "Error, invalid sensor interval (expected whole minutes, 0 disables)",
            );
        };
        return match context
            .update_config(|config| {
                config.set_sensor_interval_minutes(minutes);
                Ok(())
            })
            .await
        {
            Ok(()) => format!("OK - sensor.interval now: {}", minutes),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(mode) = config.strip_prefix("path.hash.mode ").map(str::trim) {
        let Some(mode) = crate::app::config::parse_path_hash_mode(mode) else {
            return String::from("Error, invalid path hash mode");
        };
        return match context
            .update_config(|config| config.set_path_hash_mode(mode))
            .await
        {
            Ok(()) => format!("OK - path.hash.mode now: {}", mode),
            Err(error) => format!("Error: {}", error),
        };
    }
    if let Some(value) = config.strip_prefix("tier ").map(str::trim) {
        let Ok(tier) = value.parse::<u8>() else {
            return String::from("Error, invalid tier (expected 0..10)");
        };
        return match context.update_config(|config| config.set_tier(tier)).await {
            Ok(()) => format!("OK - tier now: {}", tier),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(value) = config.strip_prefix("gps.interval ").map(str::trim) {
        let Some(hours) = crate::app::config::parse_gnss_interval_hours(value) else {
            return String::from("Error, expected 0 (continuous) or 1 to 168 hours");
        };
        return match context
            .update_config(|config| {
                config.set_gnss_interval_hours(hours);
                Ok(())
            })
            .await
        {
            Ok(()) => format!(
                "OK - gps.interval now: {} {} (takes effect after restart)",
                hours,
                if hours == 1 { "hour" } else { "hours" }
            ),
            Err(error) => format!("Error: {}", error),
        };
    }
    if let Some(value) = config.strip_prefix("gps.enabled ").map(str::trim) {
        let Some(enabled) = parse_bool(value) else {
            return String::from("Error, expected on or off");
        };
        return match context
            .update_config(|config| {
                config.set_gnss_enabled(enabled);
                Ok(())
            })
            .await
        {
            // The receiver is powered at start-up, so this needs a restart.
            Ok(()) => format!(
                "OK - gps.enabled now: {} (takes effect after restart)",
                on_off_text(enabled)
            ),
            Err(error) => format!("Error: {}", error),
        };
    }
    if let Some(value) = config.strip_prefix("multi.acks ").map(str::trim) {
        let enabled = match value {
            "0" => false,
            "1" => true,
            _ => return String::from("Error, expected 0 or 1"),
        };
        return match context
            .update_config(|config| {
                config.set_multi_acks(enabled);
                Ok(())
            })
            .await
        {
            Ok(()) => String::from("OK"),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(mode) = config.strip_prefix("loop.detect ").map(str::trim) {
        let Some(mode) = super::LoopDetection::parse(mode) else {
            return String::from("Error, expected off, minimal, moderate, or strict");
        };
        return match context
            .update_config(|config| {
                config.set_loop_detection(mode);
                Ok(())
            })
            .await
        {
            Ok(()) => format!("OK - loop.detect now: {}", mode.as_str()),
            Err(error) => format!("Error: {}", error),
        };
    }

    if let Some(freq) = config.strip_prefix("freq ").map(str::trim) {
        let Some(receive_frequency_hz) = parse_decimal_scaled(freq, 1_000_000) else {
            return String::from("Error, invalid frequency");
        };
        let mut radio = context.with_config(|config| config.radio()).await;
        radio.receive_frequency_hz = receive_frequency_hz;
        return match context
            .update_config(|config| config.set_radio(radio))
            .await
        {
            Ok(()) => String::from("OK - reboot to apply"),
            Err(error) => format!("Error: {}", error),
        };
    }

    format!("Unknown config: {}", config)
}

#[cfg(feature = "mqtt")]
fn parse_mqtt_setting(setting: &str) -> Option<(usize, &str)> {
    let setting = setting.strip_prefix("mqtt.")?;
    let (number, key) = setting.split_once('.')?;
    let index = number.parse::<usize>().ok()?.checked_sub(1)?;
    (index < super::config::MQTT_SERVER_COUNT).then_some((index, key))
}

async fn handle_fem_gain_command<P: Platform, S: Storage>(
    command: &str,
    context: &AppContext<P, S>,
) -> Option<String> {
    let (verb, args) = command.split_once(' ')?;
    let args = args.trim();
    let (setting, value) = match verb {
        "set" => args.split_once(' ').unwrap_or((args, "")),
        "get" | "unset" => (args, ""),
        _ => return None,
    };
    let support = context.fem_gain_support;
    let (supported, gain): (bool, fn(&mut RadioConfig) -> &mut bool) = match setting {
        "radio.fem.rxgain" => (support.rx, |radio| &mut radio.fem_rx_gain),
        "radio.fem.txgain" => (support.tx, |radio| &mut radio.fem_tx_gain),
        _ => return None,
    };
    if !supported {
        return Some(String::from("Not supported"));
    }
    if verb == "get" {
        let mut radio = context.with_config(|config| config.radio()).await;
        return Some(format!("> {}", on_off_text(*gain(&mut radio))));
    }
    if verb == "unset" {
        return Some(
            match context.update_config(|config| config.unset(setting)).await {
                Ok(()) => String::from("OK - reset to default; reboot to apply"),
                Err(error) => format!("Error: {error}"),
            },
        );
    }
    let Some(enabled) = parse_bool(value.trim()) else {
        return Some(format!("Error, invalid {setting} (expected on or off)"));
    };
    Some(
        match context
            .update_config(|config| {
                let mut radio = config.radio();
                *gain(&mut radio) = enabled;
                config.set_radio(radio)
            })
            .await
        {
            Ok(()) => String::from("OK - reboot to apply"),
            Err(error) => format!("Error: {error}"),
        },
    )
}

async fn handle_unset_command<P: Platform, S: Storage>(
    setting: &str,
    context: &AppContext<P, S>,
    request: CliRequest,
) -> String {
    if !request.privilege.is_privileged() {
        return denied_text();
    }
    if setting.is_empty() {
        return String::from("Error, missing config name");
    }
    if setting.starts_with("wifi.") && !context.platform.supports_wifi() {
        return String::from("Not supported");
    }
    match context.update_config(|config| config.unset(setting)).await {
        #[cfg(feature = "mqtt")]
        Ok(()) if setting.starts_with("mqtt.") => {
            context.mqtt.request_restart();
            String::from("OK - MQTT setting reset to default; MQTT restarting")
        }
        Ok(()) if setting == "ntp" => {
            String::from("OK - reset to default; applies at next NTP sync")
        }
        Ok(())
            if matches!(
                setting,
                "wifi.ssid" | "wifi.pass" | "wifi.telnet" | "usb.console" | "radio" | "freq" | "tx"
            ) =>
        {
            String::from("OK - reset to default; reboot to apply")
        }
        Ok(()) => String::from("OK - reset to default"),
        Err(super::ConfigUpdateError::Invalid(super::config::ConfigError::UnknownSetting)) => {
            format!("Unknown config: {}", setting)
        }
        Err(error) => format!("Error: {}", error),
    }
}

async fn handle_region_command<P: Platform, S: Storage>(
    command: &str,
    context: &AppContext<P, S>,
    request: CliRequest,
) -> String {
    let mut parts = command.split_ascii_whitespace();
    let _region = parts.next();
    let Some(action) = parts.next() else {
        let mut output = String::new();
        context
            .with_config(|config| config.regions().write_tree(&mut output))
            .await;
        return output;
    };

    match action {
        "list" => match parts.next() {
            Some("allowed") => {
                let names = context
                    .with_config(|config| config.regions().allowed_names())
                    .await;
                if names.is_empty() {
                    String::from("-none-")
                } else {
                    names
                }
            }
            Some("denied") => {
                let names = context
                    .with_config(|config| config.regions().denied_names())
                    .await;
                if names.is_empty() {
                    String::from("-none-")
                } else {
                    names
                }
            }
            _ => String::from("Err - use 'allowed' or 'denied'"),
        },
        "get" => {
            let Some(name) = parts.next() else {
                return String::from("Err - missing region");
            };
            let region = context
                .with_config(|config| {
                    config.regions().find_by_name_prefix(name).map(|region| {
                        let allows_flood = region.allows_flood();
                        (String::from(region.name.as_str()), allows_flood)
                    })
                })
                .await;
            match region {
                Some(region) => format!(" {} {}", region.0, if region.1 { "F" } else { "" }),
                None => String::from("Err - unknown region"),
            }
        }
        "default" => {
            let Some(name) = parts.next() else {
                let name = context
                    .with_config(|config| {
                        config
                            .regions()
                            .default_region()
                            .map(|region| region.name)
                            .unwrap_or_else(|| String::from("<null>"))
                    })
                    .await;
                return format!("Default scope is {}", name);
            };
            if !request.privilege.is_privileged() {
                return denied_text();
            }
            let name = (name != "<null>").then_some(name);
            match context
                .update_config(|config| config.set_default_region(name))
                .await
            {
                Ok(()) => {
                    let name = context
                        .with_config(|config| {
                            config
                                .regions()
                                .default_region()
                                .map(|region| region.name)
                                .unwrap_or_else(|| String::from("<null>"))
                        })
                        .await;
                    format!("Default scope is now {}", name)
                }
                Err(error) => format!("Error: {}", error),
            }
        }
        "capture" => {
            let Some(value) = parts.next() else {
                let enabled = context.with_config(|config| config.region_capture()).await;
                return format!("Region capture is {}", on_off_text(enabled));
            };
            if !request.privilege.is_privileged() {
                return denied_text();
            }
            let Some(enabled) = parse_bool(value) else {
                return String::from("Err - use 'on' or 'off'");
            };
            match context
                .update_config(|config| config.set_region_capture(enabled))
                .await
            {
                Ok(()) => format!("Region capture is now {}", on_off_text(enabled)),
                Err(error) => format!("Error: {}", error),
            }
        }
        "put" => {
            if !request.privilege.is_privileged() {
                return denied_text();
            }
            let Some(name) = parts.next() else {
                return String::from("Err - missing region");
            };
            match context
                .update_config(|config| config.put_region(name))
                .await
            {
                Ok(()) => String::from("OK - (flood allowed)"),
                Err(error) => format!("Error: {}", error),
            }
        }
        "remove" => {
            if !request.privilege.is_privileged() {
                return denied_text();
            }
            let Some(name) = parts.next() else {
                return String::from("Err - missing region");
            };
            match context
                .update_config(|config| config.remove_region(name))
                .await
            {
                Ok(()) => String::from("OK"),
                Err(error) => format!("Error: {}", error),
            }
        }
        "allowf" | "denyf" => {
            if !request.privilege.is_privileged() {
                return denied_text();
            }
            let Some(name) = parts.next() else {
                return String::from("Err - missing region");
            };
            let allowed = action == "allowf";
            match context
                .update_config(|config| config.set_region_flood_allowed(name, allowed))
                .await
            {
                Ok(()) => String::from("OK"),
                Err(error) => format!("Error: {}", error),
            }
        }
        "save" => String::from("OK"),
        "load" => String::from("OK - use app.conf"),
        _ => String::from("Err - ??"),
    }
}

fn ota_status_text(status: OtaStatus) -> String {
    match status {
        OtaStatus::Stopped => String::from("OTA: stopped"),
        OtaStatus::Waiting => String::from("OTA: waiting for the network"),
        OtaStatus::Serving(address) => format!("OTA: serving http://{}/", address),
        OtaStatus::PendingBootloader => String::from("OTA: rebooting into the bootloader"),
    }
}

fn handle_time_set_command<P: Platform, S: Storage>(
    context: &AppContext<P, S>,
    seconds: &str,
    request: CliRequest,
) -> String {
    if !request.privilege.is_privileged() {
        return denied_text();
    }

    let Ok(seconds) = seconds.trim().parse::<u32>() else {
        return String::from("Error - bad time");
    };

    if context.platform.set_wall_clock_if_forward(seconds) {
        format!("OK - clock set: {}", context.platform.now_seconds())
    } else {
        String::from("Error - clock cannot go backwards")
    }
}

fn parse_radio_config(input: &str, mut current: RadioConfig) -> Option<RadioConfig> {
    let mut parts = input.split(|byte: char| byte.is_ascii_whitespace() || byte == ',');
    let frequency = parts.next().filter(|part| !part.is_empty())?;
    let bandwidth = parts.next().filter(|part| !part.is_empty())?;
    let spreading_factor = SpreadingFactor::from_factor(parts.next()?.parse().ok()?)?;
    let coding_rate = CodingRate::from_denominator(parts.next()?.parse().ok()?)?;

    if parts.any(|part| !part.is_empty()) {
        return None;
    }

    current.receive_frequency_hz = parse_decimal_scaled(frequency, 1_000_000)?;
    current.bandwidth = Bandwidth::from_hz(parse_decimal_scaled(bandwidth, 1_000)?)?;
    current.spreading_factor = spreading_factor;
    current.coding_rate = coding_rate;
    Some(current)
}

fn parse_decimal_scaled(input: &str, scale: u32) -> Option<u32> {
    let input = input.trim();
    if input.is_empty() {
        return None;
    }

    let mut whole = 0u64;
    let mut fraction = 0u64;
    let mut fraction_scale = 1u64;
    let mut seen_dot = false;

    for byte in input.bytes() {
        match byte {
            b'0'..=b'9' if !seen_dot => {
                whole = whole.checked_mul(10)?.checked_add((byte - b'0') as u64)?;
            }
            b'0'..=b'9' => {
                if fraction_scale < scale as u64 {
                    fraction = fraction
                        .checked_mul(10)?
                        .checked_add((byte - b'0') as u64)?;
                    fraction_scale *= 10;
                }
            }
            b'.' if !seen_dot => seen_dot = true,
            _ => return None,
        }
    }

    let scaled_whole = whole.checked_mul(scale as u64)?;
    let scaled_fraction = if seen_dot {
        fraction
            .checked_mul(scale as u64)?
            .checked_div(fraction_scale)?
    } else {
        0
    };
    u32::try_from(scaled_whole.checked_add(scaled_fraction)?).ok()
}

fn format_optional_coordinate(value: Option<i32>) -> String {
    let Some(value) = value else {
        return String::from("<null>");
    };

    let value = i64::from(value);
    let sign = if value < 0 { "-" } else { "" };
    let absolute = value.abs();
    format!(
        "{}{}.{:06}",
        sign,
        absolute / 1_000_000,
        absolute % 1_000_000
    )
}

fn plaintext_body(plaintext: &[u8]) -> Option<&[u8]> {
    if plaintext.len() < 4 {
        return None;
    }
    Some(&plaintext[4..])
}

fn plaintext_timestamp(plaintext: &[u8]) -> Option<u32> {
    let timestamp = plaintext.get(..4)?;
    Some(u32::from_le_bytes(timestamp.try_into().ok()?))
}

fn cli_privilege_for_remote(privilege: Option<super::remote::RemotePrivilege>) -> CliPrivilege {
    match privilege {
        Some(super::remote::RemotePrivilege::Admin) => CliPrivilege::PasswordedRemote,
        Some(super::remote::RemotePrivilege::Guest) | None => CliPrivilege::AnonymousRemote,
    }
}

fn acl_permissions_for(privilege: super::remote::RemotePrivilege) -> u8 {
    match privilege {
        super::remote::RemotePrivilege::Admin => PERM_ACL_ADMIN,
        super::remote::RemotePrivilege::Guest => PERM_ACL_GUEST,
    }
}

fn remote_privilege_name(privilege: super::remote::RemotePrivilege) -> &'static str {
    match privilege {
        super::remote::RemotePrivilege::Admin => "admin",
        super::remote::RemotePrivilege::Guest => "guest",
    }
}

fn packet_targets_this_node(packet: &Packet, node_hash: &[u8]) -> bool {
    let Some(path) = packet.normal_path() else {
        return false;
    };

    path.hop_count() == 0 || path.first_hash_matches(node_hash)
}

fn parse_bool(input: &str) -> Option<bool> {
    match input {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn on_off_text(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

fn encode_remote_cli_reply<P: Platform, S: Storage>(
    context: &AppContext<P, S>,
    shared_secret: &[u8; 32],
    requester_public_key: &[u8; 32],
    responder_public_key: &[u8; 32],
    request_timestamp: u32,
    mut output: String,
    reply_route: ReplyRoute,
) -> Option<alloc::vec::Vec<u8>> {
    truncate_to_remote_reply_len(&mut output);
    encode_cli_text_response(
        context,
        shared_secret,
        requester_public_key,
        responder_public_key,
        request_timestamp,
        output.as_bytes(),
        reply_route,
    )
}

fn log_command_output(request: CliRequest, output: &str) {
    match request.origin {
        // Local transports write the response to their own stream.
        CliOrigin::Serial | CliOrigin::Tcp => {}
        CliOrigin::Remote => {
            if output.starts_with("CLI: denied") {
                warn!("Remote CLI denied: privilege={}", request.privilege.name());
            } else if output.starts_with("CLI: unknown command") {
                warn!(
                    "Remote CLI unknown command: privilege={}",
                    request.privilege.name()
                );
            }
        }
    }
}

fn denied_text() -> String {
    String::from("CLI: denied, command requires passworded login")
}

fn parse_hibernate_duration(value: &str) -> Option<core::time::Duration> {
    let minutes = value.parse::<u32>().ok()?;
    (1..=31 * 24 * 60)
        .contains(&minutes)
        .then(|| core::time::Duration::from_secs(u64::from(minutes) * 60))
}

fn help_text() -> String {
    String::from("Help: https://github.com/neilalexander/mcrs/blob/main/CONFIG.md")
}

fn status_text<P: Platform, S: Storage>(context: &AppContext<P, S>) -> String {
    let status = context.status();
    let mut output = String::new();
    let _ = writeln!(output, "Uptime: {}s", status.uptime_seconds);
    let _ = writeln!(output, "Packets received: {}", status.packets_received);
    let _ = writeln!(output, "Packets sent: {}", status.packets_sent);
    let _ = writeln!(output, "Sent (Direct): {}", status.sent_direct);
    let _ = writeln!(output, "Sent (Flood): {}", status.sent_flood);
    let _ = writeln!(output, "Received (Direct): {}", status.received_direct);
    let _ = writeln!(output, "Received (Flood): {}", status.received_flood);
    let _ = writeln!(
        output,
        "Duplicates: {} (Direct: {}, Flood: {})",
        u64::from(status.duplicates_direct) + u64::from(status.duplicates_flood),
        status.duplicates_direct,
        status.duplicates_flood
    );

    for (direction, airtime_ms) in [("TX", status.tx_airtime_ms), ("RX", status.rx_airtime_ms)] {
        let _ = writeln!(output, "{} airtime: {}ms", direction, airtime_ms);
        let airtime_percent_x100 = if status.uptime_seconds == 0 {
            0
        } else {
            (airtime_ms as u64 * 10 / status.uptime_seconds.min(u32::MAX as u64)).min(10_000) as u32
        };
        let _ = writeln!(
            output,
            "{} airtime percent: {}.{:02}%",
            direction,
            airtime_percent_x100 / 100,
            airtime_percent_x100 % 100
        );
    }
    let _ = writeln!(output, "Packet errors: {}", status.packet_errors);
    let _ = writeln!(output, "Outbound queue: {}", status.outbound_queue_len);
    match status.noise_floor_dbm {
        Some(dbm) => {
            let _ = writeln!(output, "Noise floor: {} dBm", dbm);
        }
        None => {
            let _ = writeln!(output, "Noise floor: unknown");
        }
    }
    if let Some(millivolts) = status.battery_millivolts {
        let _ = writeln!(output, "Battery: {}mV", millivolts);
        return output;
    }
    match status.battery_level_percent {
        Some(level) => {
            let _ = writeln!(output, "Battery: {}%", level);
        }
        None => {
            let _ = writeln!(output, "Battery: unknown");
        }
    }
    output
}
async fn enqueue_command_packet<P: Platform, S: Storage>(
    context: &AppContext<P, S>,
    packet: Option<Vec<u8>>,
    success: &str,
) -> String {
    let Some(packet) = packet else {
        return String::from("Error - packet encode failed");
    };

    let len = packet.len();
    let region = context.outbound_region_label(&packet).await;
    match context.enqueue_outbound(packet) {
        Ok(()) => {
            match region {
                Some(region) => debug!("CLI: queued packet {} bytes region={}", len, region),
                None => debug!("CLI: queued packet {} bytes", len),
            }
            String::from(success)
        }
        Err(_) => String::from("Error - outbound queue full"),
    }
}

fn discovery_tag(now_ms: u64) -> u32 {
    let tag = (now_ms as u32) ^ ((now_ms >> 32) as u32).rotate_left(13);
    if tag == 0 { 1 } else { tag }
}

fn append_hex_line(output: &mut String, label: &str, bytes: &[u8]) {
    output.push_str(label);
    append_hex(output, bytes);
    output.push('\n');
}

fn append_hex(output: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
}

fn write_u16(out: &mut [u8], offset: &mut usize, value: u16) {
    out[*offset..*offset + 2].copy_from_slice(&value.to_le_bytes());
    *offset += 2;
}

fn write_i16(out: &mut [u8], offset: &mut usize, value: i16) {
    out[*offset..*offset + 2].copy_from_slice(&value.to_le_bytes());
    *offset += 2;
}

fn write_u32(out: &mut [u8], offset: &mut usize, value: u32) {
    out[*offset..*offset + 4].copy_from_slice(&value.to_le_bytes());
    *offset += 4;
}

fn truncate_to_remote_reply_len(output: &mut String) {
    if output.len() <= REMOTE_CLI_REPLY_MAX_LEN {
        return;
    }

    let end = output.floor_char_boundary(REMOTE_CLI_REPLY_MAX_LEN);
    output.truncate(end);
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CliRequest {
    origin: CliOrigin,
    privilege: CliPrivilege,
    sender_timestamp: u32,
    remote_sender: Option<[u8; mcrs_protocol::PUB_KEY_SIZE]>,
}

impl CliRequest {
    const fn serial() -> Self {
        Self {
            origin: CliOrigin::Serial,
            privilege: CliPrivilege::Local,
            sender_timestamp: 0,
            remote_sender: None,
        }
    }

    #[cfg(test)]
    const fn remote(privilege: CliPrivilege, sender_timestamp: u32) -> Self {
        Self {
            origin: CliOrigin::Remote,
            privilege,
            sender_timestamp,
            remote_sender: None,
        }
    }

    const fn remote_from(
        privilege: CliPrivilege,
        sender_timestamp: u32,
        remote_sender: [u8; mcrs_protocol::PUB_KEY_SIZE],
    ) -> Self {
        Self {
            origin: CliOrigin::Remote,
            privilege,
            sender_timestamp,
            remote_sender: Some(remote_sender),
        }
    }

    const fn tcp() -> Self {
        Self {
            origin: CliOrigin::Tcp,
            privilege: CliPrivilege::Local,
            sender_timestamp: 0,
            remote_sender: None,
        }
    }

    fn allows_command(self, command: &str) -> bool {
        if command_requires_local_access(command) && self.origin == CliOrigin::Remote {
            return false;
        }
        self.privilege.is_privileged()
            || matches!(
                command,
                "status" | "neighbours" | "neighbors" | "get status"
            )
    }
}

fn command_requires_local_access(command: &str) -> bool {
    let mut words = command.split_ascii_whitespace();
    matches!(
        (words.next(), words.next()),
        (Some("export"), Some("config")) | (Some("get"), Some("prv.key"))
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CliOrigin {
    Serial,
    Tcp,
    Remote,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CliPrivilege {
    Local,
    AnonymousRemote,
    PasswordedRemote,
}

impl CliPrivilege {
    fn is_privileged(self) -> bool {
        matches!(self, Self::Local | Self::PasswordedRemote)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::AnonymousRemote => "anonymous",
            Self::PasswordedRemote => "passworded",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Bandwidth, CodingRate, RadioConfig, SpreadingFactor, split_cli_correlation_prefix,
    };

    #[test]
    fn hibernate_duration_accepts_whole_minutes_up_to_31_days() {
        for minutes in [1, 60, 1440, 44640] {
            let duration = super::parse_hibernate_duration(&alloc::format!("{minutes}")).unwrap();
            assert_eq!(duration.as_secs(), minutes * 60);
        }
        for invalid in [
            "",
            "0",
            "-1",
            "1.5",
            "44641",
            "4294967295",
            "4294967296",
            "60 extra",
        ] {
            assert!(
                super::parse_hibernate_duration(invalid).is_none(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn remote_reply_truncation_preserves_utf8() {
        use super::{REMOTE_CLI_REPLY_MAX_LEN, truncate_to_remote_reply_len};

        for character in ['é', '€', '🦀'] {
            for retained_bytes in 1..character.len_utf8() {
                let prefix = "a".repeat(REMOTE_CLI_REPLY_MAX_LEN - retained_bytes);
                let mut reply = alloc::format!("{prefix}{character}tail");
                truncate_to_remote_reply_len(&mut reply);
                assert_eq!(reply, prefix);
            }
        }

        for len in [
            0,
            REMOTE_CLI_REPLY_MAX_LEN - 1,
            REMOTE_CLI_REPLY_MAX_LEN,
            200,
        ] {
            let mut reply = "a".repeat(len);
            truncate_to_remote_reply_len(&mut reply);
            assert_eq!(reply, "a".repeat(len.min(REMOTE_CLI_REPLY_MAX_LEN)));
        }

        let mut reply = alloc::format!("{}éextra", "a".repeat(REMOTE_CLI_REPLY_MAX_LEN - 2));
        truncate_to_remote_reply_len(&mut reply);
        assert_eq!(reply.len(), REMOTE_CLI_REPLY_MAX_LEN);
        assert!(reply.ends_with('é'));
    }

    #[test]
    fn privileged_commands_are_available_on_all_authenticated_transports() {
        use super::{CliPrivilege, CliRequest};
        let authenticated = [
            CliRequest::serial(),
            CliRequest::tcp(),
            CliRequest::remote(CliPrivilege::PasswordedRemote, 0),
        ];
        let guest = CliRequest::remote(CliPrivilege::AnonymousRemote, 0);
        for command in [
            "wifi status",
            "get wifi.telnet",
            "set wifi.telnet true",
            "unset wifi.telnet",
            "get wifi.pass",
            "set wifi.ssid Network",
            "unset wifi.pass",
            "mqtt status",
            "mqtt restart",
            "get mqtt.1.password",
            "set mqtt.1.host broker.example.org",
            "unset mqtt.1",
            "get password",
            "set freq 869.618",
            "unset freq",
            "reapply profile",
            "erase config",
            "reboot",
            "hibernate 60",
        ] {
            for request in authenticated {
                assert!(request.allows_command(command), "{command}");
            }
            assert!(!guest.allows_command(command), "{command}");
        }
        for command in ["status", "neighbours", "neighbors", "get status"] {
            assert!(guest.allows_command(command));
        }
    }

    #[test]
    fn config_exports_and_private_key_require_local_access() {
        use super::{CliPrivilege, CliRequest};
        for command in [
            "export config",
            "export config all",
            "export config delta",
            "get prv.key",
            "get  prv.key",
            "export  config all",
        ] {
            assert!(CliRequest::serial().allows_command(command), "{command}");
            assert!(CliRequest::tcp().allows_command(command), "{command}");
            for privilege in [
                CliPrivilege::PasswordedRemote,
                CliPrivilege::AnonymousRemote,
            ] {
                assert!(
                    !CliRequest::remote(privilege, 0).allows_command(command),
                    "{command}"
                );
            }
        }
    }

    #[test]
    fn anonymous_basic_response_reports_disabled_repeater() {
        for (enabled, features) in [(true, 0), (false, 0x80)] {
            let response = super::anonymous_basic_response(0x12345678, 5, enabled);
            assert_eq!(&response[..4], &0x12345678u32.to_le_bytes());
            assert_eq!(response.len(), 9);
            assert_eq!(response[8], features);
        }
    }

    #[test]
    fn owner_info_responses_match_meshcore() {
        for owner in ["", "Alice\nalice@example.org"] {
            let authenticated = super::owner_info_response(0x12345678, "Repeater", owner);
            assert_eq!(&authenticated[..4], &0x12345678u32.to_le_bytes());
            assert_eq!(
                &authenticated[4..],
                alloc::format!("{}\nRepeater\n{}", super::FIRMWARE_VERSION, owner).as_bytes()
            );
            let anonymous = super::anonymous_owner_response(0x12345678, "Repeater", owner, 5);
            assert_eq!(&anonymous[..4], &0x12345678u32.to_le_bytes());
            assert_eq!(
                &anonymous[8..],
                alloc::format!("Repeater\n{}", owner).as_bytes()
            );
        }
    }

    #[test]
    fn status_counters_match_meshcore_wire_layout() {
        let status = super::super::Status {
            uptime_seconds: 0,
            uptime_millis: 0,
            sent_direct: 0x11223344,
            sent_flood: 0x55667788,
            received_direct: 0x99aabbcc,
            received_flood: 0xddeeff00,
            duplicates_direct: 0x12345,
            duplicates_flood: 0x6789a,
            packets_received: 0,
            packets_sent: 0,
            tx_airtime_ms: 12_345,
            rx_airtime_ms: 67_890,
            packet_errors: 0,
            outbound_queue_len: 0,
            battery_level_percent: None,
            battery_millivolts: None,
            last_rssi: 0,
            noise_floor_dbm: Some(-117),
            last_snr_quarters: 0,
        };
        let mut response = alloc::vec![0xaa, 0xbb];
        super::encode_status_binary_response(status, &mut response);
        assert_eq!(response.len(), 2 + 56);
        assert_eq!(&response[..2], &[0xaa, 0xbb]);
        let stats = &response[2..];
        assert_eq!(&stats[4..6], &(-117i16).to_le_bytes());
        assert_eq!(
            &stats[24..40],
            &[
                0x88, 0x77, 0x66, 0x55, // sent flood
                0x44, 0x33, 0x22, 0x11, // sent direct
                0x00, 0xff, 0xee, 0xdd, // received flood
                0xcc, 0xbb, 0xaa, 0x99, // received direct
            ]
        );
        assert_eq!(&stats[16..20], &12u32.to_le_bytes());
        assert_eq!(&stats[44..48], &[0x45, 0x23, 0x9a, 0x78]);
        assert_eq!(&stats[48..52], &67u32.to_le_bytes());
        let mut unknown = alloc::vec::Vec::new();
        super::encode_status_binary_response(
            super::super::Status {
                noise_floor_dbm: None,
                ..status
            },
            &mut unknown,
        );
        assert_eq!(&unknown[4..6], &[0, 0]);
    }

    #[test]
    fn splits_cli_correlation_prefix() {
        assert_eq!(
            split_cli_correlation_prefix("04|region"),
            (Some("04|"), "region")
        );
        assert_eq!(
            split_cli_correlation_prefix("aF|  get radio  "),
            (Some("aF|"), "get radio")
        );
    }

    #[test]
    fn set_radio_accepts_lora_settings_and_rejects_the_rest() {
        let current = RadioConfig {
            receive_frequency_hz: 869_618_000,
            spreading_factor: SpreadingFactor::Sf8,
            bandwidth: Bandwidth::Khz62_5,
            coding_rate: CodingRate::Cr4_6,
            transmit_power_dbm: 14,
            rx_boost: false,
            fem_rx_gain: true,
            fem_tx_gain: true,
        };
        assert_eq!(
            super::parse_radio_config("869.525,7.8,12,5", current),
            Some(RadioConfig {
                receive_frequency_hz: 869_525_000,
                spreading_factor: SpreadingFactor::Sf12,
                bandwidth: Bandwidth::Khz7_8,
                coding_rate: CodingRate::Cr4_5,
                ..current
            })
        );
        for params in [
            "869.618,100,8,6",
            "869.618,7,8,6",
            "869.618,62.5,4,6",
            "869.618,62.5,13,6",
            "869.618,62.5,8,4",
            "869.618,62.5,8,9",
        ] {
            assert_eq!(super::parse_radio_config(params, current), None, "{params}");
        }
    }

    #[test]
    fn leaves_unprefixed_and_non_hex_commands_unchanged() {
        assert_eq!(split_cli_correlation_prefix("region"), (None, "region"));
        assert_eq!(
            split_cli_correlation_prefix("zz|region"),
            (None, "zz|region")
        );
    }
}
