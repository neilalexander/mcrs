extern crate std;

use super::*;
use crate::app::mqtt::{
    connect_packet, read_connack,
    transport::{self, Endpoint},
};
use alloc::{format, string::String, vec};
use base64::{Engine, engine::general_purpose::STANDARD};
use core::{
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};
use embedded_io_async::{ErrorKind, ErrorType};
use rand_core::OsRng;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose, PKCS_ECDSA_P384_SHA384, PKCS_RSA_SHA256, date_time_ymd,
};
use rsa::pkcs8::EncodePrivateKey;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::{PrivatePkcs8KeyDer, TrustAnchor};
use sha1::{Digest as _, Sha1};
use std::{
    io::{Read as _, Write as _},
    net::{TcpListener, TcpStream},
    sync::Arc,
    thread,
};

const TEST_TIME: u32 = 1_800_000_000;
const TIMEOUT: Duration = Duration::from_secs(5);

fn ca_params(common_name: &str) -> CertificateParams {
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, common_name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    params
}

struct Chain {
    root: CertifiedIssuer<'static, KeyPair>,
    intermediate: CertifiedIssuer<'static, KeyPair>,
}

impl Chain {
    fn new(root_key: KeyPair) -> Self {
        let root = CertifiedIssuer::self_signed(ca_params("Test root"), root_key).unwrap();
        let intermediate = CertifiedIssuer::signed_by(
            ca_params("Test intermediate"),
            KeyPair::generate().unwrap(),
            &root,
        )
        .unwrap();
        Self { root, intermediate }
    }

    fn server(
        &self,
        san: &str,
        not_before: time::OffsetDateTime,
        not_after: time::OffsetDateTime,
        leaf_key: KeyPair,
    ) -> Arc<ServerConfig> {
        let mut leaf = CertificateParams::new(vec![String::from(san)]).unwrap();
        leaf.not_before = not_before;
        leaf.not_after = not_after;
        leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let leaf = leaf.signed_by(&leaf_key, &self.intermediate).unwrap();
        let config = ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone(), self.intermediate.der().clone()],
                PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
            )
            .unwrap();
        Arc::new(config)
    }
}

struct HostSocket(TcpStream);

impl ErrorType for HostSocket {
    type Error = ErrorKind;
}

impl Read for HostSocket {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        self.0.read(buf).map_err(|_| ErrorKind::Other)
    }
}

impl Write for HostSocket {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.0.write(buf).map_err(|_| ErrorKind::Other)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.flush().map_err(|_| ErrorKind::Other)
    }
}

fn connect() -> Vec<u8> {
    connect_packet(("test-user", "test-password"), "test", "test/status", "{}")
}

fn receive_connect(socket: TcpStream, config: Arc<ServerConfig>, websocket: bool) -> Vec<u8> {
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    socket.set_write_timeout(Some(TIMEOUT)).unwrap();
    let mut stream = StreamOwned::new(ServerConnection::new(config).unwrap(), socket);
    let mut first = [0];
    if stream.read_exact(&mut first).is_err() {
        return Vec::new();
    }
    let mut packet = vec![0; connect().len()];
    let connack = [0x20, 2, 0, 0];
    if websocket {
        let mut request = Vec::from(first);
        while !request.ends_with(b"\r\n\r\n") && request.len() < 4096 {
            stream.read_exact(&mut first).unwrap();
            request.push(first[0]);
        }
        let request = core::str::from_utf8(&request).unwrap();
        assert!(request.starts_with("GET /mqtt HTTP/1.1\r\n"));
        let key = request
            .lines()
            .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
            .unwrap();
        let accept = STANDARD.encode(Sha1::digest(
            format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
        ));
        stream.write_all(format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Protocol: mqtt\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        ).as_bytes()).unwrap();
        stream.flush().unwrap();

        let mut header = [0; 6];
        stream.read_exact(&mut header).unwrap();
        assert!(packet.len() < 126);
        assert_eq!(&header[..2], &[0x82, 0x80 | packet.len() as u8]);
        stream.read_exact(&mut packet).unwrap();
        for (index, byte) in packet.iter_mut().enumerate() {
            *byte ^= header[2 + index % 4];
        }
        stream.write_all(&[0x82, connack.len() as u8]).unwrap();
    } else {
        packet[0] = first[0];
        stream.read_exact(&mut packet[1..]).unwrap();
    }
    stream.write_all(&connack).unwrap();
    stream.flush().unwrap();
    packet
}

fn attempt(
    url: &str,
    config: Arc<ServerConfig>,
    roots: &[TrustAnchor<'_>],
    seconds: u32,
) -> (Result<(), ConnectionError>, Vec<u8>) {
    let endpoint = Endpoint::parse(url, 1883).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    socket.set_write_timeout(Some(TIMEOUT)).unwrap();
    let websocket = endpoint.websocket;
    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        receive_connect(socket, config, websocket)
    });

    let result = pin!(async move {
        let now = wall_clock(seconds)?;
        let mut read = vec![0; 16640];
        let mut write = vec![0; 2048];
        let mut tls = TlsConnection::new(HostSocket(socket), &mut read, &mut write);
        open(&mut tls, endpoint.host, now, roots, OsRng)
            .await
            .map_err(|_| ConnectionError::Tls)?;
        if websocket {
            transport::upgrade(&mut tls, &endpoint, [1; 16])
                .await
                .map_err(|_| ConnectionError::WebSocket)?;
        }
        transport::write(&mut tls, websocket, 2, &connect(), [2; 4])
            .await
            .map_err(|_| ConnectionError::Connection)?;
        let pong = transport::Pong::new();
        read_connack(&mut transport::Reader::new(&mut tls, websocket, &pong)).await
    })
    .poll(&mut Context::from_waker(Waker::noop()));
    let Poll::Ready(result) = result else {
        panic!("blocking test socket returned Pending");
    };
    (result, server.join().unwrap())
}

#[test]
fn both_tls_transports_require_a_trusted_current_certificate_for_the_broker() {
    let chain = Chain::new(KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).unwrap());
    let anchor = webpki::anchor_from_trusted_cert(chain.root.der()).unwrap();
    let roots = &[anchor];
    let start = date_time_ymd(2026, 1, 1);
    let end = date_time_ymd(2028, 1, 1);
    let host = "broker.example";
    let valid = chain.server(host, start, end, KeyPair::generate().unwrap());
    let renewed = chain.server(host, start, end, KeyPair::generate().unwrap());
    let untrusted = Chain::new(KeyPair::generate().unwrap()).server(
        host,
        start,
        end,
        KeyPair::generate().unwrap(),
    );
    let expired = chain.server(
        host,
        start,
        date_time_ymd(2026, 12, 1),
        KeyPair::generate().unwrap(),
    );
    let future = chain.server(
        host,
        end,
        date_time_ymd(2029, 1, 1),
        KeyPair::generate().unwrap(),
    );
    let mismatched = chain.server("other.example", start, end, KeyPair::generate().unwrap());

    for url in ["mqtts://broker.example", "wss://broker.example/mqtt"] {
        assert_eq!(
            attempt(url, Arc::clone(&valid), roots, 60),
            (Err(ConnectionError::Clock), Vec::new()),
            "{url}: unset clock"
        );
        for config in [&valid, &renewed] {
            assert_eq!(
                attempt(url, Arc::clone(config), roots, TEST_TIME),
                (Ok(()), connect()),
                "{url}: valid clock and trusted certificate"
            );
        }
        for (label, config) in [
            ("untrusted issuer", &untrusted),
            ("expired", &expired),
            ("not yet valid", &future),
            ("hostname mismatch", &mismatched),
        ] {
            assert_eq!(
                attempt(url, Arc::clone(config), roots, TEST_TIME),
                (Err(ConnectionError::Tls), Vec::new()),
                "{url}: {label}"
            );
        }
    }
}

#[test]
fn verifies_rsa_broker_handshake_and_ipv4_san() {
    let chain = Chain::new(KeyPair::generate().unwrap());
    let key = rsa::RsaPrivateKey::new(&mut OsRng, 2048).unwrap();
    let pkcs8 = key.to_pkcs8_der().unwrap();
    let leaf_key = KeyPair::from_pkcs8_der_and_sign_algo(
        &PrivatePkcs8KeyDer::from(pkcs8.as_bytes()),
        &PKCS_RSA_SHA256,
    )
    .unwrap();
    let config = chain.server(
        "127.0.0.1",
        date_time_ymd(2026, 1, 1),
        date_time_ymd(2028, 1, 1),
        leaf_key,
    );
    let roots = &[webpki::anchor_from_trusted_cert(chain.root.der()).unwrap()];
    assert_eq!(
        attempt("mqtts://127.0.0.1", config, roots, TEST_TIME),
        (Ok(()), connect())
    );
}
