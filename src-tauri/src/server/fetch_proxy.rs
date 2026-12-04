//! `GET /api/v1/fetch?url=…`: fetch a public web page for a signed-in user.
//!
//! The web app runs in a browser, where most sites refuse cross-origin
//! requests (CORS), so features that read the web (Sources → URLs) ask the
//! server instead. A server that fetches what it is told is an SSRF risk, so:
//!
//! - only `http`/`https` GET, no credentials, cookies or caller headers sent;
//! - the host is resolved once and every address checked: loopback, private,
//!   link-local (cloud metadata), CGNAT, multicast and unspecified addresses
//!   are refused, and the connection is pinned to the checked address so DNS
//!   cannot change between the check and the request;
//! - redirects are followed by hand (at most 5), each hop checked the same way;
//! - bodies stop at `MAX_BYTES`, requests at 30 seconds.
//!
//! `LLM_WIKI_FETCH_ALLOW_PRIVATE=1` lifts the address check (an intranet wiki).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

use futures::StreamExt;

pub const MAX_BYTES: usize = 25 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

pub struct Fetched {
    pub status: u16,
    pub content_type: String,
    pub final_url: String,
    pub body: Vec<u8>,
}

fn private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..=127).contains(&b)) // CGNAT
        || (a == 192 && b == 0 && ip.octets()[2] == 0) // IETF protocol assignments
        || (a == 198 && (b == 18 || b == 19)) // benchmarking
        || a >= 240 // reserved
}

fn private_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return private_v4(v4);
    }
    let first = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (first & 0xfe00) == 0xfc00 // unique local
        || (first & 0xffc0) == 0xfe80 // link-local
        || (first == 0x2001 && ip.segments()[1] == 0x0db8) // documentation
        || (first == 0x0064 && ip.segments()[1] == 0xff9b) // NAT64 (maps to IPv4)
}

/// An address the server must not be made to reach on someone's behalf.
pub fn blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => private_v4(v4),
        IpAddr::V6(v6) => private_v6(v6),
    }
}

fn allow_private() -> bool {
    std::env::var("LLM_WIKI_FETCH_ALLOW_PRIVATE").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// The URL, checked: scheme, no credentials, and an address that may be reached.
fn check(url: &reqwest::Url) -> Result<(String, SocketAddr), String> {
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("only http and https links can be fetched".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("links with a user name or password are not fetched".into());
    }
    let host = url.host_str().ok_or("the link has no host")?.trim_matches(['[', ']']).to_string();
    let port = url.port_or_known_default().ok_or("the link has no port")?;
    let addrs: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("{host} could not be resolved: {e}"))?
        .collect();
    let first = *addrs.first().ok_or_else(|| format!("{host} has no address"))?;
    if !allow_private() && addrs.iter().any(|a| blocked_ip(a.ip())) {
        return Err(format!("{host} points to a private or local address, which the server does not fetch"));
    }
    Ok((host, first))
}

/// Fetch `url` as described in the module docs.
pub async fn fetch(url: &str) -> Result<Fetched, String> {
    let mut current = reqwest::Url::parse(url.trim()).map_err(|e| format!("not a valid link: {e}"))?;
    for _ in 0..=MAX_REDIRECTS {
        let (host, addr) = {
            let url = current.clone();
            tokio::task::spawn_blocking(move || check(&url)).await.map_err(|e| e.to_string())??
        };
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .user_agent("Mozilla/5.0 (compatible; Agilitas-Mind source import)")
            .no_proxy();
        if host.parse::<IpAddr>().is_err() {
            builder = builder.resolve(&host, addr);
        }
        let client = builder.build().map_err(|e| e.to_string())?;
        let response = client.get(current.clone()).send().await.map_err(|e| format!("request failed: {e}"))?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or("redirect without a location")?;
            current = current.join(location).map_err(|e| format!("bad redirect: {e}"))?;
            continue;
        }
        if response.content_length().is_some_and(|n| n as usize > MAX_BYTES) {
            return Err("the page is larger than the import limit".into());
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("reading the page failed: {e}"))?;
            if body.len() + chunk.len() > MAX_BYTES {
                return Err("the page is larger than the import limit".into());
            }
            body.extend_from_slice(&chunk);
        }
        return Ok(Fetched { status: status.as_u16(), content_type, final_url: current.to_string(), body });
    }
    Err(format!("more than {MAX_REDIRECTS} redirects"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_and_local_addresses_are_blocked() {
        for ip in ["127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.169.254", "100.64.0.1", "0.0.0.0", "::1", "fd00::1", "fe80::1", "::ffff:127.0.0.1", "::ffff:169.254.169.254", "64:ff9b::7f00:1"] {
            assert!(blocked_ip(ip.parse().unwrap()), "{ip} must be blocked");
        }
        for ip in ["93.184.216.34", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(!blocked_ip(ip.parse().unwrap()), "{ip} is public");
        }
    }

    #[test]
    fn only_public_web_links_pass_the_check() {
        let url = |s: &str| reqwest::Url::parse(s).unwrap();
        assert!(check(&url("file:///etc/passwd")).is_err());
        assert!(check(&url("ftp://example.com/x")).is_err());
        assert!(check(&url("http://user:pw@example.com/")).is_err());
        assert!(check(&url("http://127.0.0.1:8080/api/v1/auth/me")).is_err());
        assert!(check(&url("http://localhost/")).is_err());
        assert!(check(&url("http://[::1]/")).is_err());
        assert!(check(&url("http://169.254.169.254/latest/meta-data/")).is_err());
    }
}
