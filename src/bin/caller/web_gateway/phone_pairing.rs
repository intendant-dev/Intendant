//! One short-lived pairing per gateway. A QR secret reaches the same exchange
//! over direct TLS or the native Connect tunnel. Only a direct owner can
//! approve a phone. Neither the relay nor a QR alone creates a grant.
use super::{ApiResponse, JsonBody};
use crate::access::{certs, iam};
use crate::web_tls::{build_single_cert_acceptor, TlsCertSource};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rand::Rng;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

const WINDOW: Duration = Duration::from_secs(120);
type Result<T> = std::result::Result<T, String>;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Start {
        ip: Option<IpAddr>,
        #[serde(default)]
        allow_relay: bool,
    },
    Confirm {
        id: String,
        code: String,
        name: String,
        #[serde(default)]
        allow_relay: bool,
    },
    Cancel {
        id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct RelayRoute {
    host: String,
    port: u16,
    server_name: String,
}

fn relay_route(endpoint: &str, name: &str) -> Option<RelayRoute> {
    let authority = endpoint.parse::<axum::http::uri::Authority>().ok()?;
    let port = authority.port_u16().filter(|port| *port != 0)?;
    let host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host.is_empty() || endpoint.contains('@') || name.is_empty() {
        return None;
    }
    Some(RelayRoute {
        host: host.into(),
        port,
        server_name: name.into(),
    })
}

struct Approval {
    relay: Option<RelayRoute>,
    code: String,
    name: String,
    actor: iam::AccessPrincipal,
    reply: oneshot::Sender<Result<Value>>,
}

type PairSocket = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;

struct Invitation {
    relay: Option<RelayRoute>,
    secret: [u8; 32],
    incoming: Option<oneshot::Sender<PairSocket>>,
    id: String,
    actor: String,
    approval: oneshot::Sender<Approval>,
}

impl Invitation {
    fn claim_relay(
        &mut self,
        name: &str,
        secret: &[u8; 32],
    ) -> Option<oneshot::Sender<PairSocket>> {
        if self.relay.as_ref()?.server_name != name || self.secret != *secret {
            return None;
        }
        self.incoming.take()
    }
}

pub(super) struct PhonePairing {
    endpoint: Option<String>,
    address: Option<SocketAddr>,
    pending: Mutex<Option<Invitation>>,
}

impl PhonePairing {
    fn current_relay(&self) -> Option<RelayRoute> {
        let endpoint = self.endpoint.as_deref()?;
        let name = crate::fleet_cert::status_snapshot().name?;
        if !crate::web_tls::is_fleet_server_name(Some(&name))
            || !crate::connect_rendezvous::status_snapshot().registered
        {
            return None;
        }
        relay_route(endpoint, &name)
    }

    pub(super) fn new(address: Option<SocketAddr>, endpoint: Option<String>) -> Self {
        Self {
            endpoint,
            address,
            pending: Mutex::new(None),
        }
    }

    /// A certificate-less native connection can only present a QR secret.
    /// Do not consume the invitation until both name and secret match.
    pub(super) async fn offer_relay(&self, name: &str, mut socket: PairSocket) {
        let mut presented = [0; 32];
        if socket.read_exact(&mut presented).await.is_err() {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(invitation) = pending.as_mut() {
            if let Some(tx) = invitation.claim_relay(name, &presented) {
                let _ = tx.send(socket);
            }
        }
    }

    pub(super) async fn handle(
        &self,
        direct_mtls: bool,
        actor: &iam::AccessPrincipal,
        body: &str,
        dir: PathBuf,
    ) -> ApiResponse {
        if !direct_mtls || !(actor.is_owner_surface() || actor.is_enrolled_root_mtls_user_client())
        {
            return ApiResponse::json_error(
                403,
                "Use the owner dashboard with direct mTLS enabled to pair a phone.",
            );
        }
        let Ok(action) = serde_json::from_str::<Action>(body) else {
            return ApiResponse::json_error(400, "Invalid pairing request.");
        };
        match self.run(action, actor, dir).await {
            Ok(value) => ApiResponse::Json {
                status: 200,
                body: JsonBody::Value(value),
                headers: vec![("Cache-Control", "no-store".into())],
            },
            Err(message) => ApiResponse::json_error(400, message),
        }
    }

    fn take(&self, id: &str, actor: &iam::AccessPrincipal) -> Result<Invitation> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending
            .take_if(|p| p.id == id && p.actor == actor.id)
            .ok_or_else(expired)
    }

    async fn run(
        &self,
        action: Action,
        actor: &iam::AccessPrincipal,
        dir: PathBuf,
    ) -> Result<Value> {
        match action {
            Action::Cancel { id } => {
                self.take(&id, actor)?;
                Ok(json!({"cancelled":true}))
            }
            Action::Confirm {
                id,
                code,
                name,
                allow_relay,
            } => {
                let name = name.trim();
                if name.is_empty()
                    || name.chars().count() > 48
                    || name.chars().any(char::is_control)
                    || code.len() != 6
                    || !code.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(
                        "Enter a device name and the six digits shown on your phone.".into(),
                    );
                }
                let invitation = self.take(&id, actor)?;
                let relay = if allow_relay {
                    Some(
                        invitation
                            .relay
                            .filter(|route| self.current_relay().as_ref() == Some(route))
                            .ok_or_else(|| {
                                "Connect changed. Scan a new code to pair.".to_string()
                            })?,
                    )
                } else {
                    None
                };
                let (reply, result) = oneshot::channel();
                invitation
                    .approval
                    .send(Approval {
                        code,
                        name: name.into(),
                        actor: actor.clone(),
                        relay,
                        reply,
                    })
                    .map_err(|_| expired())?;
                timeout(Duration::from_secs(30), result)
                    .await
                    .map_err(|_| expired())?
                    .map_err(|_| expired())?
            }
            Action::Start { ip, allow_relay } => {
                let bound = self
                    .address
                    .ok_or_else(|| "Dashboard address unavailable.".to_string())?;
                let mut addresses = if bound.ip().is_unspecified() {
                    crate::access::routable_local_addrs(false)
                } else {
                    vec![bound.ip()]
                };
                addresses.retain(|a| {
                    !a.is_loopback()
                        && (a.is_ipv4() == bound.is_ipv4()
                            || bound.ip().is_unspecified() && bound.is_ipv6())
                });
                addresses.sort_by_key(|a| match a {
                    IpAddr::V4(v) if v.is_private() => 0,
                    IpAddr::V4(_) => 1,
                    IpAddr::V6(_) => 2,
                });
                let available = self.current_relay();
                let relay_available = available.is_some();
                let relay = available.filter(|_| allow_relay);
                let address = match ip {
                    Some(ip) if addresses.contains(&ip) => ip,
                    Some(_) => return Err("Choose an address on this computer.".into()),
                    None if !addresses.is_empty() => addresses[0],
                    None if relay.is_some() => bound.ip(),
                    None => return Err("Connect is unavailable. Enable the relay or select a reachable network interface.".into()),
                };
                self.start(
                    actor,
                    dir,
                    SocketAddr::new(address, bound.port()),
                    addresses,
                    relay,
                    relay_available,
                )
                .await
            }
        }
    }

    async fn start(
        &self,
        actor: &iam::AccessPrincipal,
        dir: PathBuf,
        gateway: SocketAddr,
        addresses: Vec<IpAddr>,
        relay: Option<RelayRoute>,
        relay_available: bool,
    ) -> Result<Value> {
        let pin = certs::read_server_cert_fingerprint(&dir)
            .ok_or_else(|| "Run intendant access setup first.".to_string())?;
        // Remote pairing needs no inbound port at the computer. The choice is
        // fixed for the life of the QR. Changing the switch replaces it.
        let direct = if relay.is_none() {
            let acceptor = build_single_cert_acceptor(&TlsCertSource::Files {
                cert_path: dir.join("server.crt"),
                key_path: dir.join("server.key"),
            })?;
            let listener = TcpListener::bind((gateway.ip(), 0))
                .await
                .map_err(|_| "Cannot listen on this network.".to_string())?;
            Some((listener, acceptor))
        } else {
            None
        };
        let port = match &direct {
            Some((listener, _)) => listener.local_addr().map_err(|e| e.to_string())?.port(),
            None => 0,
        };
        let id = uuid::Uuid::new_v4().to_string();
        let secret: [u8; 32] = rand::random();
        let qr = json!({
            "v": if relay.is_some() { "intendant-phone-2" } else { "intendant-phone-1" },
            "ip":gateway.ip(), "port":gateway.port(), "relay":relay,
            "pair":port, "sha256":pin, "secret":STANDARD.encode(secret)
        })
        .to_string();
        let image = qrcode::QrCode::new(qr.as_bytes()).map_err(|e| e.to_string())?;
        let rows: Vec<String> = (0..image.width())
            .map(|y| {
                (0..image.width())
                    .map(|x| {
                        if image[(x, y)] == qrcode::Color::Dark {
                            '1'
                        } else {
                            '0'
                        }
                    })
                    .collect()
            })
            .collect();
        let (approval, mut receiver) = oneshot::channel();
        let (incoming, incoming_rx) = oneshot::channel();
        let using_relay = relay.is_some();
        // Replacing or cancelling drops the previous sender, closing the
        // listener even if a client is stalled in its handshake.
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(Invitation {
            id: id.clone(),
            secret,
            incoming: using_relay.then_some(incoming),
            relay,
            actor: actor.id.clone(),
            approval,
        });
        tokio::spawn(async move {
            let wait = async {
                let mut socket = tokio::select! {
                    _ = &mut receiver => return None,
                    socket = async {
                        match direct {
                            Some((listener,acceptor)) => accept_phone(listener,acceptor,&secret).await.ok(),
                            None => incoming_rx.await.ok(),
                        }
                    } => socket?,
                };
                let code = format!("{:06}", rand::thread_rng().gen_range(0..1_000_000));
                socket.write_all(code.as_bytes()).await.ok()?;
                socket.flush().await.ok()?;
                let approval = receiver.await.ok()?;
                Some((socket, code, approval))
            };
            let Ok(Some((mut socket, code, approval))) = timeout(WINDOW, wait).await else {
                return;
            };
            let outcome = if code != approval.code {
                Err("The code did not match. Scan a new QR code.".into())
            } else if using_relay != approval.relay.is_some() {
                Err("The connection option changed. Scan a new code.".into())
            } else {
                provision(&mut socket, &dir, &approval).await
            };
            let _ = approval.reply.send(outcome);
        });
        Ok(
            json!({"id":id,"ip":gateway.ip(),"addresses":addresses,"rows":rows,"seconds":WINDOW.as_secs(),"relay_available":relay_available,"using_relay":using_relay}),
        )
    }
}

fn expired() -> String {
    "Pairing ended. Scan a new QR code and enter the digits from your phone.".into()
}

async fn accept_phone(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    secret: &[u8; 32],
) -> std::io::Result<tokio_rustls::server::TlsStream<tokio::net::TcpStream>> {
    loop {
        let (tcp, _) = listener.accept().await?;
        let attempt = async {
            let mut socket = acceptor.accept(tcp).await.ok()?;
            let mut presented = [0; 32];
            socket.read_exact(&mut presented).await.ok()?;
            (presented == *secret).then_some(socket)
        };
        if let Ok(Some(socket)) = timeout(Duration::from_secs(10), attempt).await {
            return Ok(socket);
        }
    }
}

async fn provision<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    socket: &mut S,
    dir: &Path,
    approval: &Approval,
) -> Result<Value> {
    let root = dir.to_owned();
    let label = approval.name.clone();
    let allow_relay = approval.relay.is_some();
    let (fingerprint, bundle, password) = tokio::task::spawn_blocking(move || {
        certs::issue_phone_identity(&root, &label, allow_relay)
    })
    .await
    .map_err(|_| expired())?
    .map_err(|e| e.to_string())?;
    let payload = json!({
        "p12":STANDARD.encode(bundle), "password":password,"relay":approval.relay,
        "fingerprint":fingerprint, "label":crate::access::state::read_host_label(dir).unwrap_or_default(),
    }).to_string();
    // Don't grant authority until the phone reports a successful secure
    // storage write. A dropped connection leaves an ungranted certificate.
    timeout(Duration::from_secs(10), async {
        socket.write_u32(payload.len() as u32).await?;
        socket.write_all(payload.as_bytes()).await?;
        socket.flush().await?;
        socket.read_u8().await
    })
    .await
    .map_err(|_| expired())?
    .map_err(|_| expired())
    .and_then(|ack| if ack == 1 { Ok(()) } else { Err(expired()) })?;
    let root = dir.to_owned();
    let actor = approval.actor.clone();
    let name = approval.name.clone();
    let grant = tokio::task::spawn_blocking(move || grant_phone(&root, &actor, name, fingerprint))
        .await
        .map_err(|_| expired())??;
    let _ = socket.write_all(&[1]).await;
    let _ = socket.flush().await;
    Ok(json!({"grant_id":grant}))
}

fn grant_phone(
    dir: &Path,
    actor: &iam::AccessPrincipal,
    name: String,
    fingerprint: String,
) -> Result<String> {
    iam::transact_state(dir, |state, _| {
        if !actor.is_owner_surface() {
            let current = actor
                .authn_binding
                .as_ref()
                .and_then(|fp| iam::principal_for_browser_mtls_cert(state, fp, "phone-pairing"));
            if !actor.is_enrolled_root_mtls_user_client()
                || !current.is_some_and(|p| {
                    p.is_enrolled_root_mtls_user_client()
                        && p.id == actor.id
                        && p.grant_id == actor.grant_id
                })
            {
                return Err(crate::access::AccessError(
                    "Owner access changed during pairing.".into(),
                ));
            }
        }
        let result = iam::upsert_user_client_grant(
            state,
            iam::UserClientGrantUpsertRequest {
                kind: "browser_certificate".into(),
                fingerprint: Some(fingerprint),
                label: Some(format!("Phone · {name}")),
                role_id: Some("role:root".into()),
                status: Some("active".into()),
                reason: Some("Confirmed phone pairing".into()),
                ..Default::default()
            },
            actor,
        )?;
        Ok((result.grant.id, true))
    })
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> iam::AccessPrincipal {
        iam::AccessPrincipal::root_dashboard_session("test", "dashboard")
    }

    #[test]
    fn pairing_accepts_only_a_configured_relay_authority_and_defaults_to_direct() {
        let route = relay_route("relay.example.test:8443", "d-123.fleet.example.test").unwrap();
        assert_eq!(route.port, 8443);
        assert_eq!(route.host, "relay.example.test");
        assert_eq!(route.server_name, "d-123.fleet.example.test");
        for value in [
            "relay.example.test",
            "https://relay.example.test",
            "bad@host:8443",
            "test:0",
        ] {
            assert!(relay_route(value, "d-123.fleet.example.test").is_none());
        }
        let confirm: Action =
            serde_json::from_str(r#"{"action":"confirm","id":"a","name":"phone","code":"012345"}"#)
                .unwrap();
        assert!(matches!(
            confirm,
            Action::Confirm {
                allow_relay: false,
                ..
            }
        ));
    }

    #[test]
    fn remote_pairing_needs_the_exact_invitation_and_cannot_replay_it() {
        let name = "d-0123456789abcdef0123.fleet.example.test";
        let (tx, _rx) = oneshot::channel();
        let mut invite = Invitation {
            relay: relay_route("relay.example.test:8443", name),
            id: "test".into(),
            secret: [3; 32],
            actor: owner().id,
            incoming: Some(tx),
            approval: oneshot::channel().0,
        };
        assert!(invite.claim_relay(name, &[4; 32]).is_none());
        assert!(invite
            .claim_relay("different.example.test", &[3; 32])
            .is_none());
        assert!(invite.claim_relay(name, &[3; 32]).is_some());
        assert!(invite.claim_relay(name, &[3; 32]).is_none());
    }

    #[tokio::test]
    async fn only_direct_owners_can_start_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let service = PhonePairing::new(None, None);
        let other = iam::AccessPrincipal::ungranted_browser_mtls(None, "https");
        for (direct, actor) in [(false, owner()), (true, other)] {
            let result = service
                .handle(direct, &actor, r#"{"action":"start"}"#, dir.path().into())
                .await;
            assert!(matches!(result, ApiResponse::Json { status: 403, .. }));
        }
        assert!(dir.path().read_dir().unwrap().next().is_none());
    }

    #[tokio::test]
    async fn one_attempt_is_bound_to_the_approving_owner_and_id() {
        let service = PhonePairing::new(None, None);
        let (approval, mut receiver) = oneshot::channel();
        *service.pending.lock().unwrap() = Some(Invitation {
            id: "abc".into(),
            secret: [0; 32],
            incoming: None,
            relay: None,
            actor: owner().id,
            approval,
        });
        let stranger = iam::AccessPrincipal::ungranted_browser_mtls(None, "https");
        assert!(service.take("abc", &stranger).is_err());
        assert!(service.take("other", &owner()).is_err());
        drop(service.take("abc", &owner()).unwrap());
        assert!(receiver.try_recv().is_err());
        assert!(service.take("abc", &owner()).is_err());
    }

    #[test]
    fn phone_grants_are_independent_and_a_revoked_phone_cannot_pair_another() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let first = "a1".repeat(32);
        let second = "a2".repeat(32);
        let id = grant_phone(path, &owner(), "First".into(), first.clone()).unwrap();
        let principal = |fp: &str| {
            iam::principal_for_browser_mtls_cert(&iam::load_state(path).unwrap(), fp, "https")
        };
        let phone = principal(&first).unwrap();
        assert!(phone.is_enrolled_root_mtls_user_client());
        grant_phone(path, &phone, "Second".into(), second.clone()).unwrap();
        iam::transact_state(path, |state, _| {
            iam::update_user_client_grant(
                state,
                iam::IamGrantUpdateRequest {
                    grant_id: id,
                    status: Some("revoked".into()),
                    ..Default::default()
                },
                &owner(),
            )?;
            Ok(((), true))
        })
        .unwrap();
        assert!(principal(&first).is_none());
        assert!(principal(&second)
            .unwrap()
            .is_enrolled_root_mtls_user_client());
        assert!(grant_phone(path, &phone, "Third".into(), "a3".repeat(32)).is_err());
    }
}
