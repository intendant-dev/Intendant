//! An introduction is an address, never a capability. The introducer shares
//! the endpoint and leaf pin of an established direct link. The requester
//! contacts the destination itself and uses the ordinary approval ceremony.
use super::{
    handle::{PeerLinkInfo, PeerTransportClass},
    transport::pinning::{format_fingerprint, Fingerprint},
    PeerHandle, PeerSnapshot,
};
use serde::Serialize;

// Kept distinct from private-key-bearing intendant-peer-v1 invites. An older
// daemon must reject the address instead of silently dialing without its pin.
const PREFIX: &str = "intendant-address-v1:";

#[derive(Serialize)]
pub struct Introduction {
    pub peer_id: String,
    pub address: String,
}

impl Introduction {
    pub fn from_connected(handle: &PeerHandle, snapshot: &PeerSnapshot) -> Option<Self> {
        if !handle.is_connected() || snapshot.grant.is_none() {
            return None;
        }
        let credentials = handle.transport_credentials();
        credentials.client_identity.as_ref()?;
        let policy = credentials.effective_tls_policy();
        Some(Self {
            peer_id: snapshot.id.clone(),
            address: public_address(snapshot.link.as_ref()?, &policy.pins)?,
        })
    }
}

fn public_address(link: &PeerLinkInfo, pins: &[Fingerprint]) -> Option<String> {
    // Only a single, unambiguous peer leaf on a direct WSS connection.
    // Never propagate via links, query strings, bearer tokens or relay URLs.
    let [pin] = pins else { return None };
    if link.transport_class != PeerTransportClass::Direct {
        return None;
    }
    let mut url = url::Url::parse(&link.url).ok()?;
    if url.scheme() != "wss"
        || !matches!(url.path(), "/ws" | "/")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    url.set_scheme("https").ok()?;
    let origin = url.origin().ascii_serialization();
    let address = format!("{PREFIX}{}@{origin}", format_fingerprint(pin));
    parse(&address).ok()??;
    Some(address)
}

/// Only accept a canonical HTTPS origin. Loopback on the helper is not
/// loopback on the requester. Unauthenticated labels never supply routing.
pub fn parse(address: &str) -> Result<Option<(&str, &str)>, &'static str> {
    let Some(raw) = address.strip_prefix(PREFIX) else {
        return Ok(None);
    };
    const INVALID: &str =
        "Invalid computer address. Copy a fresh address from a connected computer.";
    let (pin, origin) = raw.split_once('@').ok_or(INVALID)?;
    if pin.len() != 64 || !pin.bytes().all(|b| b.is_ascii_hexdigit()) || origin.len() > 320 {
        return Err(INVALID);
    }
    let url = url::Url::parse(origin).map_err(|_| INVALID)?;
    if url.scheme() != "https"
        || url.origin().ascii_serialization() != origin
        || url.port() == Some(0)
    {
        return Err(INVALID);
    }
    let usable = match url.host().ok_or(INVALID)? {
        url::Host::Ipv4(ip) => !ip.is_loopback() && !ip.is_unspecified(),
        url::Host::Ipv6(ip) => {
            !ip.is_loopback() && !ip.is_unspecified() && ip.to_ipv4_mapped().is_none()
        }
        url::Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            name != "localhost" && !name.ends_with(".localhost")
        }
    };
    if !usable {
        return Err(INVALID);
    }
    Ok(Some((origin, pin)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_contains_only_direct_origin_and_public_pin() {
        let mut link = PeerLinkInfo {
            url: "wss://qa.example:8765/ws".into(),
            transport_class: PeerTransportClass::Direct,
        };
        let pins = [[0xab; 32]];
        let address = public_address(&link, &pins).unwrap();
        let (origin, pin) = parse(&address).unwrap().unwrap();
        assert_eq!(origin, "https://qa.example:8765");
        assert_eq!(pin, "ab".repeat(32));
        assert!(public_address(&link, &[]).is_none());
        assert!(public_address(&link, &[[0; 32], [1; 32]]).is_none());
        link.transport_class = PeerTransportClass::Relayed;
        assert!(public_address(&link, &pins).is_none());
        link.transport_class = PeerTransportClass::Direct;
        for url in [
            "ws://qa.example/ws",
            "wss://qa.example/ws?token=private",
            "wss://name@qa.example/ws",
            "wss://qa.example/proxy",
        ] {
            link.url = url.into();
            assert!(public_address(&link, &pins).is_none());
        }
    }

    #[test]
    fn malformed_addresses_cannot_fall_back_to_first_contact() {
        let pin = "03".repeat(32);
        for origin in [
            "http://qa.example",
            "https://localhost:8765",
            "https://127.1",
            "https://[::1]",
            "https://[::ffff:7f00:1]",
            "https://example:0",
            "https://user@qa.example",
            "https://qa.example/#secret",
            "https://qa.example?secret",
        ] {
            assert!(
                parse(&format!("{PREFIX}{pin}@{origin}")).is_err(),
                "{origin}"
            );
        }
        assert!(parse(&format!("{PREFIX}{}@https://qa.example", "é".repeat(32))).is_err());
        assert!(parse("https://qa.example").unwrap().is_none());
    }
}
