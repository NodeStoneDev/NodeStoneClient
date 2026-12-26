//! Offline, CN-only GeoIP lookup based on the bundled ip2region xdb files.
//!
//! The datasets are generated from the ip2region IPv4/IPv6 source lists by
//! keeping only lines whose ISO country code is `CN`, then building xdb files
//! with fields `country, province, city, isp`. The upstream project is
//! Apache-2.0 licensed; see `data/LICENSE-ip2region.md`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::Serialize;
use serde_json::Value;

const V4_DATA: &[u8] = include_bytes!("../data/ip2region_v4_cn.xdb");
const V6_DATA: &[u8] = include_bytes!("../data/ip2region_v6_cn.xdb");

const HEADER_LEN: usize = 256;
const VECTOR_INDEX_LEN: usize = 256 * 256 * 8;
const V4_SEGMENT_SIZE: usize = 14;
const V6_SEGMENT_SIZE: usize = 38;

/// Origin fields decoded from the ip2region region string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GeoInfo {
    pub country: String,
    pub province: String,
    pub city: String,
    pub isp: String,
}

/// Loaded CN IPv4/IPv6 xdb datasets. Construction validates the embedded
/// files; no I/O happens after that.
pub struct GeoResolver {
    v4: &'static [u8],
    v6: &'static [u8],
}

impl GeoResolver {
    /// Validates the two embedded CN datasets.
    pub fn load() -> Result<Self, String> {
        validate_xdb(V4_DATA, 4, V4_SEGMENT_SIZE)?;
        validate_xdb(V6_DATA, 6, V6_SEGMENT_SIZE)?;
        Ok(Self {
            v4: V4_DATA,
            v6: V6_DATA,
        })
    }

    /// Looks up an IP. Non-public addresses and addresses outside the CN
    /// subset return `None`.
    pub fn lookup(&self, ip: IpAddr) -> Option<GeoInfo> {
        match ip {
            IpAddr::V4(v4) if public_v4(v4) => {
                let key = u32::from_be_bytes(v4.octets());
                let region = search_v4(self.v4, v4.octets(), key)?;
                parse_region(region)
            }
            IpAddr::V6(v6) if public_v6(v6) => {
                let region = search_v6(self.v6, v6.octets())?;
                parse_region(region)
            }
            _ => None,
        }
    }

    /// Adds `geo` (or `geo: null`) to peers in an engine diagnostics snapshot.
    pub fn enrich_engine_snapshot(&self, snapshot: &mut Value) {
        let Some(torrents) = snapshot.get_mut("torrents").and_then(Value::as_array_mut) else {
            return;
        };
        for torrent in torrents {
            if let Some(peers) = torrent.get_mut("peers").and_then(Value::as_array_mut) {
                for peer in peers {
                    let Some(object) = peer.as_object_mut() else {
                        continue;
                    };
                    let Some(ip) = object
                        .get("ip")
                        .and_then(Value::as_str)
                        .and_then(|text| text.parse::<IpAddr>().ok())
                    else {
                        continue;
                    };
                    let geo = self.lookup(ip).map(Value::from).unwrap_or(Value::Null);
                    object.insert("geo".to_string(), geo);
                }
            }
            if let Some(web_seeds) = torrent.get_mut("web_seeds").and_then(Value::as_array_mut) {
                for seed in web_seeds {
                    let Some(object) = seed.as_object_mut() else {
                        continue;
                    };
                    let endpoint = object
                        .get("endpoint")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let ip = endpoint_ip(endpoint);
                    let geo = ip
                        .and_then(|ip| self.lookup(ip))
                        .map(Value::from)
                        .unwrap_or(Value::Null);
                    object.insert("geo".to_string(), geo);
                }
            }
        }
    }
}

impl From<GeoInfo> for Value {
    fn from(info: GeoInfo) -> Self {
        serde_json::json!({
            "country": info.country,
            "province": info.province,
            "city": info.city,
            "isp": info.isp,
        })
    }
}

fn validate_xdb(data: &[u8], expected_version: u16, segment_size: usize) -> Result<(), String> {
    if data.len() < HEADER_LEN + VECTOR_INDEX_LEN {
        return Err(format!("ip2region xdb is too small ({} bytes)", data.len()));
    }
    let header_version = u16::from_le_bytes([data[0], data[1]]);
    if header_version != 3 {
        return Err(format!(
            "unsupported ip2region xdb header version {header_version}"
        ));
    }
    let ip_version = u16::from_le_bytes([data[16], data[17]]);
    if ip_version != expected_version {
        return Err(format!(
            "ip2region xdb IP version {ip_version}, expected {expected_version}"
        ));
    }
    let ptr_size = u16::from_le_bytes([data[18], data[19]]);
    if ptr_size != 4 {
        return Err(format!(
            "unsupported ip2region runtime pointer size {ptr_size}"
        ));
    }
    if segment_size != V4_SEGMENT_SIZE && segment_size != V6_SEGMENT_SIZE {
        return Err("unexpected ip2region segment size".to_string());
    }
    Ok(())
}

fn vector_range(data: &[u8], octets: &[u8]) -> Option<(usize, usize)> {
    let bucket = (usize::from(octets[0]) * 256 + usize::from(octets[1])) * 8;
    let offset = HEADER_LEN + bucket;
    let start = u32::from_le_bytes(data[offset..offset + 4].try_into().ok()?) as usize;
    let end = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().ok()?) as usize;
    if start == 0 || end == 0 || start >= end || end > data.len() {
        return None;
    }
    Some((start, end))
}

fn search_v4(data: &[u8], octets: [u8; 4], key: u32) -> Option<&str> {
    let (start_ptr, end_ptr) = vector_range(data, &octets)?;
    let count = (end_ptr - start_ptr) / V4_SEGMENT_SIZE;
    if count == 0 {
        return None;
    }
    let mut left = 0usize;
    let mut right = count;
    while left < right {
        let mid = (left + right) / 2;
        let offset = start_ptr + mid * V4_SEGMENT_SIZE;
        if offset + V4_SEGMENT_SIZE > data.len() {
            return None;
        }
        let start_bits = u32::from_le_bytes(data[offset..offset + 4].try_into().ok()?);
        let end_bits = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().ok()?);
        if key < start_bits {
            right = mid;
        } else if key > end_bits {
            left = mid + 1;
        } else {
            return data_at(data, offset + 8, V4_SEGMENT_SIZE);
        }
    }
    None
}

fn search_v6(data: &[u8], octets: [u8; 16]) -> Option<&str> {
    let (start_ptr, end_ptr) = vector_range(data, &octets)?;
    let count = (end_ptr - start_ptr) / V6_SEGMENT_SIZE;
    if count == 0 {
        return None;
    }
    let mut left = 0usize;
    let mut right = count;
    while left < right {
        let mid = (left + right) / 2;
        let offset = start_ptr + mid * V6_SEGMENT_SIZE;
        if offset + V6_SEGMENT_SIZE > data.len() {
            return None;
        }
        let start_bits: [u8; 16] = data[offset..offset + 16].try_into().ok()?;
        let end_bits: [u8; 16] = data[offset + 16..offset + 32].try_into().ok()?;
        if octets < start_bits {
            right = mid;
        } else if octets > end_bits {
            left = mid + 1;
        } else {
            return data_at(data, offset + 32, V6_SEGMENT_SIZE);
        }
    }
    None
}

fn data_at(data: &[u8], offset: usize, _segment_size: usize) -> Option<&str> {
    if offset + 6 > data.len() {
        return None;
    }
    let data_len = u16::from_le_bytes(data[offset..offset + 2].try_into().ok()?) as usize;
    let data_ptr = u32::from_le_bytes(data[offset + 2..offset + 6].try_into().ok()?) as usize;
    let end = data_ptr.checked_add(data_len)?;
    if end > data.len() {
        return None;
    }
    std::str::from_utf8(&data[data_ptr..end]).ok()
}

fn parse_region(region: &str) -> Option<GeoInfo> {
    if region.is_empty() {
        return None;
    }
    let mut parts = region.split('|');
    let country = parts.next().unwrap_or_default().to_string();
    let province = parts.next().unwrap_or_default().to_string();
    let city = parts.next().unwrap_or_default().to_string();
    let isp = parts.next().unwrap_or_default().to_string();
    if country.is_empty() && province.is_empty() && city.is_empty() && isp.is_empty() {
        return None;
    }
    Some(GeoInfo {
        country,
        province,
        city,
        isp,
    })
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
        || a == 0
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240)
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || (segments[0] == 0x2001 && segments[1] == 0x0db8))
}

fn endpoint_ip(endpoint: &str) -> Option<IpAddr> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let host = rest.split(']').next()?;
        return host.parse().ok();
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some(ip);
    }
    let (host, _) = trimmed.rsplit_once(':')?;
    host.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_cn_v4_and_rejects_non_cn() {
        let geo = GeoResolver::load().expect("embedded xdb");
        let info = geo.lookup("1.0.1.1".parse().unwrap()).expect("CN IP");
        assert_eq!(info.country, "中国");
        assert_eq!(info.province, "福建省");
        assert_eq!(info.city, "福州市");
        assert!(geo.lookup("8.8.8.8".parse().unwrap()).is_none());
        assert!(geo.lookup("192.168.1.1".parse().unwrap()).is_none());
    }

    #[test]
    fn resolves_cn_v6() {
        let geo = GeoResolver::load().expect("embedded xdb");
        let info = geo.lookup("2001:250::1".parse().unwrap()).expect("CN IP");
        assert_eq!(info.country, "中国");
        assert_eq!(info.city, "北京市");
    }
}
