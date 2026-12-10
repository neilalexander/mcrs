//! TLS server authentication for MQTT brokers.

use alloc::vec::Vec;
use core::time::Duration;
use embedded_io_async::{Read, Write};
use embedded_tls::{
    Aes128GcmSha256, CertificateEntryRef, CertificateRef, CertificateVerifyRef, CryptoProvider,
    CryptoRngCore, Sha256, TlsConfig, TlsConnection, TlsContext, TlsError, TlsVerifier,
};
use rustls_pki_types::{CertificateDer, ServerName, TrustAnchor, UnixTime};
use sha2_tls::Digest;
use webpki::{EndEntityCert, KeyUsage};

use super::{ConnectionError, MIN_WALL_CLOCK_SECONDS};

mod signatures;

pub(super) fn wall_clock(seconds: u32) -> Result<UnixTime, ConnectionError> {
    if seconds < MIN_WALL_CLOCK_SECONDS {
        return Err(ConnectionError::Clock);
    }
    Ok(UnixTime::since_unix_epoch(Duration::from_secs(
        seconds.into(),
    )))
}

pub(super) async fn open<S: Read + Write, R: CryptoRngCore>(
    tls: &mut TlsConnection<'_, S, Aes128GcmSha256>,
    host: &str,
    now: UnixTime,
    roots: &[TrustAnchor<'_>],
    rng: R,
) -> Result<(), TlsError> {
    let server_name = ServerName::try_from(host).map_err(|_| TlsError::InvalidCertificate)?;
    let mut config = TlsConfig::new().enable_rsa_signatures();
    if matches!(server_name, ServerName::DnsName(_)) {
        config = config.with_server_name(host);
    }
    let mut provider = BrokerTlsProvider {
        rng,
        verifier: BrokerVerifier {
            server_name,
            now,
            roots,
            authentication: Authentication::AwaitingCertificate,
        },
    };
    tls.open(TlsContext::new(&config, &mut provider)).await?;
    // Require both verifier callbacks even if the TLS library reports success.
    if matches!(provider.verifier.authentication, Authentication::Verified) {
        Ok(())
    } else {
        Err(TlsError::InvalidCertificate)
    }
}

struct BrokerTlsProvider<'a, R> {
    rng: R,
    verifier: BrokerVerifier<'a>,
}

impl<R: CryptoRngCore> CryptoProvider for BrokerTlsProvider<'_, R> {
    type CipherSuite = Aes128GcmSha256;
    type Signature = [u8; 0];

    fn rng(&mut self) -> impl CryptoRngCore {
        &mut self.rng
    }

    fn verifier(&mut self) -> Result<&mut impl TlsVerifier<Self::CipherSuite>, TlsError> {
        Ok(&mut self.verifier)
    }
}

struct BrokerVerifier<'a> {
    server_name: ServerName<'a>,
    now: UnixTime,
    roots: &'a [TrustAnchor<'a>],
    authentication: Authentication,
}

enum Authentication {
    AwaitingCertificate,
    AwaitingSignature {
        leaf: Vec<u8>,
        transcript_hash: [u8; 32],
    },
    Verified,
}

impl TlsVerifier<Aes128GcmSha256> for BrokerVerifier<'_> {
    fn set_hostname_verification(&mut self, hostname: &str) -> Result<(), TlsError> {
        let name = ServerName::try_from(hostname).map_err(|_| TlsError::InvalidCertificate)?;
        if name != self.server_name {
            return Err(TlsError::InvalidCertificate);
        }
        Ok(())
    }

    fn verify_certificate(
        &mut self,
        transcript: &Sha256,
        certificate: CertificateRef<'_>,
    ) -> Result<(), TlsError> {
        if !matches!(self.authentication, Authentication::AwaitingCertificate) {
            return Err(TlsError::InvalidCertificate);
        }
        let Some((CertificateEntryRef::X509(leaf), rest)) = certificate.entries.split_first()
        else {
            return Err(TlsError::InvalidCertificate);
        };
        // embedded-tls bounds a Certificate message to 16 entries, including the leaf.
        let mut intermediates = [const { CertificateDer::from_slice(&[]) }; 15];
        let intermediates = intermediates
            .get_mut(..rest.len())
            .ok_or(TlsError::InvalidCertificate)?;
        for (cert, entry) in intermediates.iter_mut().zip(rest) {
            let CertificateEntryRef::X509(der) = entry else {
                return Err(TlsError::InvalidCertificate);
            };
            *cert = CertificateDer::from_slice(der);
        }
        let der = CertificateDer::from_slice(leaf);
        let cert = EndEntityCert::try_from(&der).map_err(|_| TlsError::InvalidCertificate)?;
        cert.verify_for_usage(
            signatures::CERTIFICATE_ALGORITHMS,
            self.roots,
            intermediates,
            self.now,
            KeyUsage::server_auth(),
            None,
            None,
        )
        .map_err(|_| TlsError::InvalidCertificate)?;
        cert.verify_is_valid_for_subject_name(&self.server_name)
            .map_err(|_| TlsError::InvalidCertificate)?;

        let mut leaf_copy = Vec::new();
        leaf_copy
            .try_reserve_exact(leaf.len())
            .map_err(|_| TlsError::OutOfMemory)?;
        leaf_copy.extend_from_slice(leaf);
        self.authentication = Authentication::AwaitingSignature {
            leaf: leaf_copy,
            transcript_hash: transcript.clone().finalize().into(),
        };
        Ok(())
    }

    fn verify_signature(&mut self, verify: CertificateVerifyRef<'_>) -> Result<(), TlsError> {
        let Authentication::AwaitingSignature {
            leaf,
            transcript_hash,
        } = &self.authentication
        else {
            return Err(TlsError::InvalidSignature);
        };
        let algorithm = signatures::handshake_algorithm(verify.signature_scheme)
            .ok_or(TlsError::InvalidSignatureScheme)?;
        const CONTEXT: &[u8] = b"TLS 1.3, server CertificateVerify\x00";
        let mut message = [0x20; 64 + CONTEXT.len() + 32];
        message[64..64 + CONTEXT.len()].copy_from_slice(CONTEXT);
        message[64 + CONTEXT.len()..].copy_from_slice(transcript_hash);
        let der = CertificateDer::from_slice(leaf);
        let cert = EndEntityCert::try_from(&der).map_err(|_| TlsError::InvalidCertificate)?;
        cert.verify_signature(algorithm, &message, verify.signature)
            .map_err(|_| TlsError::InvalidSignature)?;
        self.authentication = Authentication::Verified;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
