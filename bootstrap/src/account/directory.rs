//! SideStore's public directory. Never send account or device data during discovery.
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use isideload::anisette::{remote_v3::android_adi, AnisetteClientInfo};
use reqwest::{redirect, Client, Url};
use serde_json::Value;

pub(super) const SOURCE: &str = "https://servers.sidestore.io/servers.json";
const LIST_BYTES: usize = 128 * 1024;
const INFO_BYTES: usize = 8192;

fn origin(value: &str) -> Option<String> {
    let text = value.trim().trim_end_matches('/');
    if text.len() > 264 || !text.is_ascii() || text.contains(['\\', '@', '?', '#']) {
        return None;
    }
    let url = Url::parse(text).ok()?;
    #[cfg(test)]
    if loopback(&url) && url.path() == "/" {
        return Some(text.to_owned());
    }
    let host = url.domain()?;
    let canonical = format!("https://{host}");
    if !text.eq_ignore_ascii_case(&canonical) || host.len() > 253 || !host.contains('.') {
        return None;
    }
    if host.split('.').any(|part| {
        part.is_empty() || part.len() > 63 || part.starts_with('-') || part.ends_with('-')
            || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) {
        return None;
    }
    let suffix = host.rsplit('.').next()?;
    if matches!(suffix, "internal" | "local" | "localhost" | "home" | "onion" | "arpa") {
        return None;
    }
    Some(canonical)
}

fn parse(bytes: &[u8]) -> Option<Vec<String>> {
    let data: Value = serde_json::from_slice(bytes).ok()?;
    let entries = data.get("servers").unwrap_or(&data).as_array()?;
    let mut result = Vec::new();
    for entry in entries.iter().take(128) {
        let Some(address) = entry.get("address").and_then(Value::as_str).and_then(origin) else {
            continue;
        };
        if !result.contains(&address) {
            result.push(address);
        }
    }
    Some(result)
}

fn public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private() || ip.is_link_local() || ip.is_loopback() || ip.is_documentation()
        || a == 0 || a >= 224 || (a == 100 && (64..128).contains(&b))
        || (a == 198 && matches!(b, 18 | 19)) || (a == 192 && b == 0 && c == 0))
}

fn public_ip(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(ip) => public_ipv4(ip),
        IpAddr::V6(ip) => {
            // IPv6-only cellular networks can supply DNS64 answers.
            let parts = ip.segments();
            if parts[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [a, b] = parts[6].to_be_bytes();
                let [c, d] = parts[7].to_be_bytes();
                return public_ipv4(Ipv4Addr::new(a, b, c, d));
            }
            let [a, b, ..] = parts;
            (0x2000..0x4000).contains(&a) && a != 0x2002 && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
        }
    }
}

#[cfg(test)]
fn loopback(url: &Url) -> bool {
    url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some()
}

// Bind the HTTP client to the addresses we checked. A directory entry cannot
// redirect a probe or a later HTTP request to an unrelated destination.
async fn client(url: &Url) -> Option<Client> {
    let builder = Client::builder().redirect(redirect::Policy::none()).no_proxy();
    #[cfg(test)]
    if loopback(url) {
        return builder.build().ok();
    }
    let host = url.domain()?;
    let addresses: Vec<_> = tokio::net::lookup_host((host, 443)).await.ok()?
        .filter(|a| public_ip(a.ip())).take(8).collect();
    if addresses.is_empty() {
        return None;
    }
    builder.https_only(true).resolve_to_addrs(host, &addresses).build().ok()
}

fn network_error(error: reqwest::Error) -> String {
    if error.is_timeout() { "timed out" } else { "network error" }.to_owned()
}

async fn read(client: &Client, url: Url, limit: usize) -> Result<Vec<u8>, String> {
    let mut response = client.get(url).header("Accept", "application/json")
        .header("User-Agent", "SideInstaller")
        .send().await.map_err(network_error)?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err("oversized response".to_owned());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        if chunk.len() > limit - bytes.len() {
            return Err("oversized response".to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn load(source: &str) -> Option<Vec<String>> {
    let url = Url::parse(source).ok()?;
    let client = client(&url).await?;
    let bytes = read(&client, url, LIST_BYTES).await.ok()?;
    parse(&bytes)
}

pub(super) async fn fetch(source: &str) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(30), load(source)).await
        .ok().flatten().unwrap_or_default()
}

fn valid(value: &str) -> bool {
    (1..=512).contains(&value.len()) && !value.trim().is_empty()
        && value.bytes().all(|b| (32..=126).contains(&b))
}

pub(super) async fn metadata(server: &str) -> Result<(Client, AnisetteClientInfo), String> {
    let address = origin(server).ok_or("invalid origin")?;
    let url = Url::parse(&format!("{address}/v3/client_info")).map_err(|_| "invalid URL")?;
    let client = client(&url).await.ok_or("DNS or address unavailable")?;
    let bytes = read(&client, url, INFO_BYTES).await?;
    let info: AnisetteClientInfo = serde_json::from_slice(&bytes).map_err(|_| "invalid JSON")?;
    if !valid(&info.client_info) || !valid(&info.user_agent) {
        return Err("invalid fields".to_owned());
    }
    if !info.client_info.contains("com.apple.AuthKit/") || android_adi(&info) {
        return Err("incompatible client".to_owned());
    }
    Ok((client, info))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidestore_formats_deduplicate_and_skip_invalid_entries() {
        let rows = serde_json::json!([
            {"address": "  https://First.example/  "},
            {"address": "https://first.example"},
            {"address": "http://clear.example"},
            {"address": "https://bad.example:8888/"},
            {"address": "https://bad.example/v3"},
            {"address": "https://user@bad.example"},
            {"address": "https://bad.example/?id=1"},
            {"address": "https://bad.example#fragment"},
            {"address": "https://10.0.0.1"},
            {"address": "https://[::1]"},
            {"address": "https://private.local"},
            {"address": "https://localhost"},
            {"address": 123}, null,
            {"address": "https://second.example"}
        ]);
        for list in [&rows, &serde_json::json!({"servers": rows, "oda": {}})] {
            let result = parse(list.to_string().as_bytes()).unwrap();
            assert_eq!(result, ["https://first.example", "https://second.example"]);
        }
        assert!(parse(b"broken").is_none());
        assert!(parse(br#"{"servers":{}}"#).is_none());
    }

    #[test]
    fn directory_cannot_point_http_at_local_addresses() {
        assert!(!public_ip("64:ff9b::a00:1".parse().unwrap()));
        assert!(public_ip("64:ff9b::808:808".parse().unwrap()));
        for ip in ["127.0.0.1", "0.0.0.0", "169.254.1.1", "10.1.1.1", "192.168.1.1", "172.20.1.1",
                   "100.64.1.1", "224.1.1.1", "::", "::1", "fc00::1", "fe80::1", "::ffff:127.0.0.1"] {
            assert!(!public_ip(ip.parse().unwrap()));
        }
    }

    #[test]
    fn metadata_rejects_control_bytes_blanks_and_excessive_lengths() {
        assert!(valid("a"));
        assert!(!valid("  "));
        assert!(!valid("bad\r\nvalue"));
        assert!(!valid(&"a".repeat(513)));
    }
}