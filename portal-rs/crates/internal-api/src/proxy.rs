//! Client addresses across explicitly trusted reverse proxies.
use axum::http::HeaderMap;
use std::net::{IpAddr, SocketAddr};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyError {
    BadInput,
}
impl std::fmt::Display for ProxyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid proxy address configuration")
    }
}
impl std::error::Error for ProxyError {}
/// The portal uses either an X-Forwarded-For chain or a directly connected tunnel.
#[derive(Clone, Debug, Default)]
pub struct TrustedProxies {
    forwarded: Vec<IpAddr>,
    tunnel: Option<TunnelPeer>,
}

#[derive(Clone, Debug)]
enum TunnelPeer {
    Address(IpAddr),
    Socket(SocketAddr),
}

impl TrustedProxies {
    pub fn parse(value: &str) -> Result<Self, ProxyError> {
        if value.trim().is_empty() {
            return Ok(Self::default());
        }
        let addresses = value
            .split(',')
            .map(|ip| {
                ip.trim()
                    .parse::<IpAddr>()
                    .map_err(|_| ProxyError::BadInput)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if addresses.len() > 32 {
            return Err(ProxyError::BadInput);
        }
        Ok(Self {
            forwarded: addresses,
            tunnel: None,
        })
    }

    pub fn configured() -> Result<Self, ProxyError> {
        match std::env::var("OTERYN_TRUSTED_PROXY_MODE").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("forwarded") => Self::configured_forwarded(),
            Ok("cloudflare-tunnel") => {
                let peer = std::env::var("OTERYN_TRUSTED_TUNNEL_PEER")
                    .map_err(|_| ProxyError::BadInput)?;
                Self::cloudflare_tunnel(&peer)
            }
            _ => Err(ProxyError::BadInput),
        }
    }

    /// The gateway keeps its existing X-Forwarded-For policy.
    pub fn configured_forwarded() -> Result<Self, ProxyError> {
        match std::env::var("TRUSTED_PROXIES") {
            Ok(value) => Self::parse(&value),
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(_) => Err(ProxyError::BadInput),
        }
    }

    pub fn trusts_forwarded_peer(&self, ip: IpAddr) -> bool {
        self.forwarded.contains(&ip)
    }

    pub fn cloudflare_tunnel(peer: &str) -> Result<Self, ProxyError> {
        let peer = peer.trim();
        let tunnel = match peer.parse::<IpAddr>() {
            Ok(ip) => TunnelPeer::Address(ip),
            Err(_) => {
                let socket = peer
                    .parse::<SocketAddr>()
                    .map_err(|_| ProxyError::BadInput)?;
                if socket.port() == 0 {
                    return Err(ProxyError::BadInput);
                }
                TunnelPeer::Socket(socket)
            }
        };
        Ok(Self {
            forwarded: Vec::new(),
            tunnel: Some(tunnel),
        })
    }

    pub fn client_ip(&self, peer: SocketAddr, headers: &HeaderMap) -> Result<IpAddr, ProxyError> {
        if let Some(tunnel) = &self.tunnel {
            let trusted = match tunnel {
                TunnelPeer::Address(ip) => *ip == peer.ip(),
                TunnelPeer::Socket(socket) => *socket == peer,
            };
            if trusted {
                let values = headers.get_all("cf-connecting-ip");
                let mut values = values.iter();
                if let (Some(value), None) = (values.next(), values.next())
                    && let Ok(value) = value.to_str()
                    && let Ok(ip) = value.parse::<IpAddr>()
                {
                    return Ok(ip);
                }
            }
            return Ok(peer.ip());
        }

        // Walk the chain from the socket toward the first untrusted address.
        if !self.trusts_forwarded_peer(peer.ip()) {
            return Ok(peer.ip());
        }
        let mut chain = Vec::new();
        for value in headers.get_all("x-forwarded-for") {
            let value = value.to_str().map_err(|_| ProxyError::BadInput)?;
            if value.len() > 4096 {
                return Err(ProxyError::BadInput);
            }
            for ip in value.split(',') {
                if chain.len() >= 32 {
                    return Err(ProxyError::BadInput);
                }
                chain.push(
                    ip.trim()
                        .parse::<IpAddr>()
                        .map_err(|_| ProxyError::BadInput)?,
                );
            }
        }
        let mut client = peer.ip();
        for ip in chain.into_iter().rev() {
            if !self.trusts_forwarded_peer(client) {
                break;
            }
            client = ip;
        }
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    const CF_IP: &str = "cf-connecting-ip";

    #[test]
    fn tunnel_accepts_one_ipv4_or_ipv6_address() -> Result<(), Box<dyn std::error::Error>> {
        for (address, peer, client) in [
            ("127.0.0.1", "127.0.0.1:443", "203.0.113.7"),
            ("172.30.1.2", "172.30.1.2:49152", "203.0.113.7"),
            ("[::1]:1234", "[::1]:1234", "2001:db8::7"),
        ] {
            let policy = TrustedProxies::cloudflare_tunnel(address)?;
            let mut headers = HeaderMap::new();
            headers.insert(CF_IP, client.parse()?);
            headers.insert("x-forwarded-for", HeaderValue::from_static("invalid"));
            assert_eq!(
                policy.client_ip(peer.parse()?, &headers)?,
                client.parse::<IpAddr>()?
            );
        }
        Ok(())
    }

    #[test]
    fn other_peers_cannot_set_the_source() -> Result<(), Box<dyn std::error::Error>> {
        let policy = TrustedProxies::cloudflare_tunnel("127.0.0.1:1234")?;
        let mut headers = HeaderMap::new();
        headers.insert(CF_IP, HeaderValue::from_static("203.0.113.7"));
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.8"));
        for peer in ["192.0.2.1:1234", "127.0.0.1:4321"] {
            let peer: SocketAddr = peer.parse()?;
            assert_eq!(policy.client_ip(peer, &headers)?, peer.ip());
        }
        Ok(())
    }

    #[test]
    fn missing_malformed_or_duplicate_header_uses_peer() -> Result<(), Box<dyn std::error::Error>> {
        let policy = TrustedProxies::cloudflare_tunnel("127.0.0.1")?;
        let peer: SocketAddr = "127.0.0.1:1234".parse()?;
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.8"));
        assert_eq!(policy.client_ip(peer, &headers)?, peer.ip());
        for invalid in ["", "unknown", "203.0.113.7:80", "203.0.113.7, 203.0.113.8"] {
            headers.insert(CF_IP, invalid.parse()?);
            assert_eq!(policy.client_ip(peer, &headers)?, peer.ip());
        }
        headers.insert(CF_IP, HeaderValue::from_bytes(&[0x80])?);
        assert_eq!(policy.client_ip(peer, &headers)?, peer.ip());
        headers.insert(CF_IP, HeaderValue::from_static("203.0.113.7"));
        headers.append(CF_IP, HeaderValue::from_static("203.0.113.7"));
        assert_eq!(policy.client_ip(peer, &headers)?, peer.ip());
        Ok(())
    }

    #[test]
    fn mode_off_ignores_cloudflare_header() -> Result<(), Box<dyn std::error::Error>> {
        let peer: SocketAddr = "127.0.0.1:1234".parse()?;
        let mut headers = HeaderMap::new();
        headers.insert(CF_IP, HeaderValue::from_static("203.0.113.7"));
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.8"));
        assert_eq!(
            TrustedProxies::default().client_ip(peer, &headers)?,
            peer.ip()
        );
        assert_eq!(
            TrustedProxies::parse("127.0.0.1")?.client_ip(peer, &headers)?,
            "203.0.113.8".parse::<IpAddr>()?
        );
        Ok(())
    }
}
