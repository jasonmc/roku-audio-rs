use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tracing::{debug, info};

const SSDP_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SSDP_PORT: u16 = 1900;

const M_SEARCH_PAYLOAD: &[u8] = b"M-SEARCH * HTTP/1.1\r\n\
HOST: 239.255.255.250:1900\r\n\
MAN: \"ssdp:discover\"\r\n\
MX: 3\r\n\
ST: roku:ecp\r\n\
\r\n";

/// Discover a Roku device on the local network via SSDP `M-SEARCH` for `roku:ecp`.
pub fn discover_roku(timeout: Duration, shutdown: &AtomicBool) -> io::Result<Option<IpAddr>> {
    let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))?;
    sock.set_read_timeout(Some(Duration::from_millis(200)))?;
    sock.set_multicast_ttl_v4(4)?;

    let dest = SocketAddrV4::new(SSDP_MULTICAST_ADDR, SSDP_PORT);
    info!("Sending SSDP M-SEARCH for roku:ecp to {dest}");
    sock.send_to(M_SEARCH_PAYLOAD, dest)?;

    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 2048];

    while Instant::now() < deadline {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(None);
        }

        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                debug!("SSDP response from {src}:\n{text}");
                if let Some(ip) = parse_ssdp_response(&text, src.ip()) {
                    info!("Discovered Roku at {ip}");
                    return Ok(Some(ip));
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }

    Ok(None)
}

/// Extract the Roku IP from an SSDP response payload, falling back to `fallback_src`
/// if `roku:ecp` is confirmed in the response headers.
pub fn parse_ssdp_response(response: &str, fallback_src: IpAddr) -> Option<IpAddr> {
    let mut is_roku = false;
    let mut location_ip: Option<IpAddr> = None;

    for line in response.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("st:") && lower.contains("roku:ecp") {
            is_roku = true;
        } else if lower.starts_with("location:") {
            let value = trimmed[9..].trim();
            if let Some(ip) = extract_ip_from_url(value) {
                location_ip = Some(ip);
            }
        }
    }

    if is_roku {
        location_ip.or(Some(fallback_src))
    } else {
        None
    }
}

fn extract_ip_from_url(url: &str) -> Option<IpAddr> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let host_port = rest.split('/').next()?;
    let host = if host_port.starts_with('[') {
        host_port.strip_prefix('[')?.split(']').next()?
    } else {
        host_port.split(':').next()?
    };
    host.parse::<IpAddr>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_roku_ssdp_location() {
        let resp = "HTTP/1.1 200 OK\r\n\
                    Cache-Control: max-age=3600\r\n\
                    ST: roku:ecp\r\n\
                    USN: uuid:roku:ecp:P0A070000007\r\n\
                    Ext:\r\n\
                    Server: Roku UPnP/1.0 MiniUPnPd/1.4\r\n\
                    LOCATION: http://192.168.1.42:8060/\r\n\r\n";
        let fallback = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99));
        assert_eq!(
            parse_ssdp_response(resp, fallback),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)))
        );
    }

    #[test]
    fn ignores_non_roku_ssdp_responses() {
        let resp = "HTTP/1.1 200 OK\r\n\
                    ST: upnp:rootdevice\r\n\
                    LOCATION: http://192.168.1.1:5000/\r\n\r\n";
        let fallback = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));
        assert_eq!(parse_ssdp_response(resp, fallback), None);
    }
}
