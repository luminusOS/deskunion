use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use deskunion_proto::{Datagram, MAX_DATAGRAM_SIZE, MAX_EVENT_SIZE, ProtoEvent, decode};
use rustls::pki_types::CertificateDer;
use thiserror::Error;
use tokio::{
    net::{UdpSocket, lookup_host},
    task::JoinSet,
};
use webrtc_dtls::{
    config::{Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
};

use crate::clipboard::ArcConn;
use crate::config::local_commit;

pub(crate) const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const AUTHORIZATION_WAIT_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const AUTHORIZATION_RETRY_INTERVAL: Duration = Duration::from_secs(15);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub(crate) enum DeskunionConnectionError {
    #[error(transparent)]
    Bind(#[from] std::io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    Webrtc(#[from] webrtc_util::Error),
    #[error("not connected")]
    NotConnected,
    #[error("could not resolve the server address")]
    Unresolved,
    #[error(
        "No reply from the server. Check the address and that UDP (not TCP) on the server's port is allowed in its firewall"
    )]
    Timeout,
    #[error(
        "the remote server rejected this certificate; authorize this computer in DeskUnion on the remote machine, then try again"
    )]
    AuthorizationRequired,
    #[error(
        "the server's certificate changed (expected `{expected}`, got `{got}`); someone may be impersonating it, or it was reinstalled"
    )]
    ServerFingerprintMismatch { expected: String, got: String },
}

/// The server endpoint this client is configured to dial.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServerTarget {
    pub(crate) hostname: Option<String>,
    pub(crate) ips: Vec<IpAddr>,
    pub(crate) port: u16,
    pub(crate) fingerprint: Option<String>,
}

impl ServerTarget {
    /// True when the address or port changed, not only the certificate pin.
    pub(crate) fn endpoint_differs(&self, other: &ServerTarget) -> bool {
        let same_host = match (&self.hostname, &other.hostname) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (None, None) => true,
            _ => false,
        };
        !(same_host && self.ips == other.ips && self.port == other.port)
    }
}

pub(crate) fn merge_addrs(
    manual: impl IntoIterator<Item = SocketAddr>,
    resolved: impl IntoIterator<Item = SocketAddr>,
) -> Vec<SocketAddr> {
    let mut addrs = Vec::new();
    for addr in manual.into_iter().chain(resolved) {
        if !addrs.contains(&addr) {
            addrs.push(addr);
        }
    }
    addrs
}

pub(crate) async fn resolve_target(target: &ServerTarget) -> Vec<SocketAddr> {
    let manual = target
        .ips
        .iter()
        .map(|&ip| SocketAddr::new(ip, target.port));
    let resolved = match target.hostname.as_deref() {
        Some(host) => {
            match tokio::time::timeout(RESOLVE_TIMEOUT, lookup_host((host, target.port))).await {
                Ok(Ok(addrs)) => addrs.collect(),
                Ok(Err(error)) => {
                    log::debug!("could not resolve server {host}: {error}");
                    Vec::new()
                }
                Err(_) => {
                    log::debug!("resolving server {host} timed out");
                    Vec::new()
                }
            }
        }
        None => Vec::new(),
    };
    merge_addrs(manual, resolved)
}

/// Local address to bind the dialing socket to: the routed interface address,
/// not the wildcard, so Windows Defender does not prompt on client-mode machines
/// and IPv6 peers match address family.
pub(crate) fn local_bind_addr(addr: SocketAddr) -> SocketAddr {
    let unspecified = match addr {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let probe = std::net::UdpSocket::bind(unspecified)
        .and_then(|socket| socket.connect(addr).and_then(|()| socket.local_addr()));
    match probe {
        Ok(local) => SocketAddr::new(local.ip(), 0),
        Err(e) => {
            log::debug!("no route to {addr} yet ({e}); binding the wildcard instead");
            unspecified
        }
    }
}

pub(crate) fn verify_server(
    certs: &[Vec<u8>],
    pinned: Option<&str>,
    rejected: &OnceLock<String>,
) -> Result<(), webrtc_dtls::Error> {
    let cert = certs.first().ok_or(webrtc_dtls::Error::ErrNoCertificates)?;
    let fingerprint = crate::crypto::generate_fingerprint(cert);
    match pinned {
        Some(pinned) if !pinned.eq_ignore_ascii_case(&fingerprint) => {
            let _ = rejected.set(fingerprint);
            Err(webrtc_dtls::Error::ErrVerifyDataMismatch)
        }
        _ => Ok(()),
    }
}

pub(crate) async fn connect(
    addr: SocketAddr,
    cert: Certificate,
    pinned: Option<String>,
) -> Result<(ArcConn, SocketAddr), (SocketAddr, DeskunionConnectionError)> {
    log::info!("connecting to {addr} ...");
    let conn = Arc::new(
        UdpSocket::bind(local_bind_addr(addr))
            .await
            .map_err(|e| (addr, e.into()))?,
    );
    conn.connect(addr).await.map_err(|e| (addr, e.into()))?;
    let rejected = Arc::new(OnceLock::new());
    let verify_peer_certificate = {
        let rejected = rejected.clone();
        let pinned = pinned.clone();
        Arc::new(move |certs: &[Vec<u8>], _: &[CertificateDer<'static>]| {
            verify_server(certs, pinned.as_deref(), &rejected)
        })
    };
    let config = Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        insecure_skip_verify: true,
        verify_peer_certificate: Some(verify_peer_certificate),
        extended_master_secret: ExtendedMasterSecretType::Require,
        ..Default::default()
    };
    let timeout = tokio::time::sleep(DEFAULT_CONNECTION_TIMEOUT);
    tokio::select! {
        _ = timeout => Err((addr, DeskunionConnectionError::Timeout)),
        result = DTLSConn::new(conn, config, true, None) => match result {
            Ok(dtls_conn) => Ok((Arc::new(dtls_conn), addr)),
            Err(_) if rejected.get().is_some() => Err((
                addr,
                DeskunionConnectionError::ServerFingerprintMismatch {
                    expected: pinned.unwrap_or_default(),
                    got: rejected.get().cloned().unwrap_or_default(),
                },
            )),
            Err(webrtc_dtls::Error::ErrAlertFatalOrClose) => {
                Err((addr, DeskunionConnectionError::AuthorizationRequired))
            }
            Err(e) => Err((addr, e.into())),
        }
    }
}

pub(crate) fn error_rank(error: &DeskunionConnectionError) -> u8 {
    match error {
        DeskunionConnectionError::ServerFingerprintMismatch { .. } => 2,
        DeskunionConnectionError::AuthorizationRequired => 1,
        _ => 0,
    }
}

pub(crate) async fn connect_any(
    addrs: &[SocketAddr],
    cert: Certificate,
    pinned: Option<String>,
) -> Result<(ArcConn, SocketAddr), DeskunionConnectionError> {
    let mut joinset = JoinSet::new();
    let mut best_error: Option<DeskunionConnectionError> = None;
    for &addr in addrs {
        joinset.spawn_local(connect(addr, cert.clone(), pinned.clone()));
    }
    loop {
        match joinset.join_next().await {
            None => {
                return Err(best_error.unwrap_or(DeskunionConnectionError::NotConnected));
            }
            Some(r) => match r.expect("join error") {
                Ok(conn) => return Ok(conn),
                Err((a, e)) => {
                    log::debug!("failed to connect to {a}: `{e}`");
                    if best_error
                        .as_ref()
                        .is_none_or(|best| error_rank(&e) >= error_rank(best))
                    {
                        best_error = Some(e);
                    }
                }
            },
        }
    }
}

pub(crate) async fn test_connection(
    cert: Certificate,
    hostname: String,
    port: u16,
    pinned: Option<String>,
) -> Result<(), DeskunionConnectionError> {
    let addrs = lookup_host((hostname.as_str(), port))
        .await
        .map_err(DeskunionConnectionError::Bind)?
        .collect::<Vec<_>>();
    if addrs.is_empty() {
        return Err(DeskunionConnectionError::NotConnected);
    }

    let authorization_deadline = Instant::now() + AUTHORIZATION_WAIT_TIMEOUT;
    let (conn, _addr) = loop {
        match connect_any(&addrs, cert.clone(), pinned.clone()).await {
            Ok(connection) => break connection,
            Err(DeskunionConnectionError::AuthorizationRequired)
                if Instant::now() < authorization_deadline =>
            {
                tokio::time::sleep(AUTHORIZATION_RETRY_INTERVAL).await;
            }
            Err(error) => return Err(error),
        }
    };
    let (hello, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Hello {
        commit: local_commit(),
    }
    .into();
    conn.send(&hello[..len]).await?;

    let mut buf = [0u8; MAX_DATAGRAM_SIZE];
    tokio::time::timeout(DEFAULT_CONNECTION_TIMEOUT, async {
        loop {
            let len = conn.recv(&mut buf).await?;
            if let Ok(Datagram::Event(ProtoEvent::Ping | ProtoEvent::Hello { .. })) =
                decode(&buf[..len])
            {
                return Ok::<_, webrtc_util::Error>(());
            }
        }
    })
    .await
    .map_err(|_| DeskunionConnectionError::Timeout)?
    .map_err(DeskunionConnectionError::Webrtc)?;
    let _ = conn.close().await;
    Ok(())
}
