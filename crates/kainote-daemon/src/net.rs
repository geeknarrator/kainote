#[cfg(test)]
use std::cell::Cell;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};
use ureq::ResponseExt;

const USER_AGENT: &str = concat!("kainote/", env!("CARGO_PKG_VERSION"));

#[cfg(test)]
thread_local! {
    static ALLOW_TEST_LOOPBACK: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
struct TestLoopbackGuard {
    prev: bool,
}

#[cfg(test)]
impl Drop for TestLoopbackGuard {
    fn drop(&mut self) {
        ALLOW_TEST_LOOPBACK.with(|c| c.set(self.prev));
    }
}

#[cfg(test)]
pub fn with_test_loopback_allowed<F, T>(f: F) -> T
where
    F: FnOnce() -> T,
{
    let prev = ALLOW_TEST_LOOPBACK.with(|c| {
        let old = c.get();
        c.set(true);
        old
    });
    let _guard = TestLoopbackGuard { prev };
    f()
}

#[derive(Debug, Clone, Copy)]
pub struct FetchLimits {
    pub timeout: Duration,
    pub max_bytes: usize,
    pub max_redirects: u32,
}

impl Default for FetchLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(20),
            max_bytes: 10 * 1024 * 1024,
            max_redirects: 5,
        }
    }
}

// `final_url`, `status`, and `content_type` are consumed by the Phase 2/4 reader & figure pipeline.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct FetchResponse {
    pub final_url: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub bytes: Vec<u8>,
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    // 0.0.0.0/8 ("this" network / unspecified)
    if octets[0] == 0 {
        return false;
    }
    // 127.0.0.0/8 (loopback)
    if v4.is_loopback() {
        return false;
    }
    // 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16 (RFC 1918 private)
    if v4.is_private() {
        return false;
    }
    // 169.254.0.0/16 (RFC 3927 link-local / cloud metadata)
    if v4.is_link_local() {
        return false;
    }
    // 100.64.0.0/10 (RFC 6598 CGNAT / shared address space)
    if octets[0] == 100 && (octets[1] & 0xc0) == 64 {
        return false;
    }
    // 192.0.0.0/24 (RFC 6890 IETF protocol assignments)
    if octets[0] == 192 && octets[1] == 0 && octets[2] == 0 {
        return false;
    }
    // 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24 (RFC 5737 documentation)
    if v4.is_documentation() {
        return false;
    }
    // 198.18.0.0/15 (RFC 2544 benchmarking)
    if octets[0] == 198 && (octets[1] & 0xfe) == 18 {
        return false;
    }
    // 224.0.0.0/4 (multicast)
    if v4.is_multicast() {
        return false;
    }
    // 240.0.0.0/4 (reserved) and 255.255.255.255 (broadcast)
    if (octets[0] & 0xf0) == 240 || v4.is_broadcast() {
        return false;
    }
    true
}

fn is_public_ipv6(v6: Ipv6Addr) -> bool {
    if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
        return false;
    }
    // IPv4-mapped (`::ffff:a.b.c.d`) and IPv4-compatible (`::a.b.c.d`) addresses
    if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
        return is_public_ipv4(v4);
    }
    let segments = v6.segments();
    // fc00::/7 (RFC 4193 unique-local)
    if (segments[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // fe80::/10 (unicast link-local)
    if (segments[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    // 2001:db8::/32 (RFC 3849 documentation)
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return false;
    }
    true
}

fn is_allowed_ip(ip: IpAddr) -> bool {
    #[cfg(test)]
    if ALLOW_TEST_LOOPBACK.with(Cell::get) && ip.is_loopback() {
        return true;
    }
    is_public_ip(ip)
}

fn validate_uri(uri: &Uri) -> std::result::Result<(), String> {
    let Some(scheme) = uri.scheme_str() else {
        return Err("missing URL scheme (only http and https are allowed)".into());
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(format!(
            "disallowed URL scheme `{scheme}` (only http and https are allowed)"
        ));
    }
    let Some(authority) = uri.authority() else {
        return Err("URL is missing host authority".into());
    };
    if authority.as_str().contains('@') {
        return Err("credentials in URL are not allowed".into());
    }
    if authority.host().is_empty() {
        return Err("URL host is empty".into());
    }
    Ok(())
}

fn validate_url_str(url: &str) -> Result<Uri> {
    let trimmed = url.trim();
    let lower_prefix = trimmed.get(..8).unwrap_or(trimmed).to_ascii_lowercase();
    if !lower_prefix.starts_with("http://") && !lower_prefix.starts_with("https://") {
        bail!("disallowed URL `{url}`: only http:// and https:// URLs are permitted");
    }
    let uri: Uri = trimmed
        .parse()
        .with_context(|| format!("invalid URL `{url}`"))?;
    if let Err(reason) = validate_uri(&uri) {
        bail!("invalid URL `{url}`: {reason}");
    }
    Ok(uri)
}

#[derive(Debug, Default)]
struct SsrfGuardResolver {
    inner: DefaultResolver,
}

impl Resolver for SsrfGuardResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
        if let Err(reason) = validate_uri(uri) {
            return Err(ureq::Error::BadUri(reason));
        }
        let addrs = self.inner.resolve(uri, config, timeout)?;
        if addrs.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        for sock_addr in &addrs {
            if !is_allowed_ip(sock_addr.ip()) {
                return Err(ureq::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "SSRF guard blocked non-public IP {} for `{uri}`",
                        sock_addr.ip()
                    ),
                )));
            }
        }
        Ok(addrs)
    }
}

pub fn fetch(url: &str, limits: FetchLimits) -> Result<FetchResponse> {
    let uri = validate_url_str(url)?;
    let config = Config::builder()
        .user_agent(USER_AGENT)
        .timeout_global(Some(limits.timeout))
        .max_redirects(limits.max_redirects)
        .max_redirects_will_error(true)
        .http_status_as_error(false)
        .build();
    let agent = ureq::Agent::with_parts(
        config,
        DefaultConnector::default(),
        SsrfGuardResolver::default(),
    );

    let resp = agent
        .get(uri)
        .call()
        .with_context(|| format!("GET {url} failed"))?;

    let final_uri = resp.get_uri().clone();
    if let Err(reason) = validate_uri(&final_uri) {
        bail!("disallowed final URL `{final_uri}` from {url}: {reason}");
    }
    let final_url = final_uri.to_string();
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        bail!("GET {url} failed with HTTP status {status}");
    }

    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let read_limit = (limits.max_bytes as u64).saturating_add(1);
    let bytes = match resp
        .into_body()
        .into_with_config()
        .limit(read_limit)
        .read_to_vec()
    {
        Ok(buf) => buf,
        Err(ureq::Error::BodyExceedsLimit(_)) => {
            bail!(
                "response from {url} exceeded max size {} bytes",
                limits.max_bytes
            );
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed reading response body from {url}"));
        }
    };
    if bytes.len() > limits.max_bytes {
        bail!(
            "response from {url} exceeded max size {} bytes",
            limits.max_bytes
        );
    }

    Ok(FetchResponse {
        final_url,
        status,
        content_type,
        bytes,
    })
}

pub fn fetch_text(url: &str, limits: FetchLimits) -> Result<String> {
    let resp = fetch(url, limits)?;
    match String::from_utf8(resp.bytes) {
        Ok(s) => Ok(s),
        Err(err) => Ok(String::from_utf8_lossy(err.as_bytes()).into_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn public_ip_classifier_rejects_all_reserved_and_mapped_ranges() {
        let blocked = [
            // IPv4 unspecified / loopback / RFC1918 / link-local / CGNAT / doc / multicast / broadcast
            "0.0.0.0",
            "0.12.34.56",
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.0.1",
            "192.168.255.254",
            "169.254.169.254",
            "169.254.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "198.18.0.1",
            "198.19.255.254",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
            // IPv6 loopback / unspecified / multicast / ULA / link-local / doc / IPv4-mapped
            "::1",
            "::",
            "ff02::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "fe80::1",
            "febf::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "::ffff:100.64.0.1",
            "::127.0.0.1",
        ];
        for s in blocked {
            let ip: IpAddr = s.parse().unwrap();
            assert!(!is_public_ip(ip), "expected {s} ({ip}) to be rejected");
        }

        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.0.1.1",
            "198.17.255.255",
            "198.20.0.1",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:1.1.1.1",
        ];
        for s in allowed {
            let ip: IpAddr = s.parse().unwrap();
            assert!(is_public_ip(ip), "expected {s} ({ip}) to be allowed");
        }
    }

    #[test]
    fn rejects_disallowed_schemes_bare_paths_and_credentials() {
        for bad in [
            "file:///etc/passwd",
            "ftp://1.1.1.1/pub/file.txt",
            "/etc/passwd",
            "javascript:alert(1)",
            "http://user:pass@1.1.1.1/secret",
            "https://token@example.com/feed.xml",
            "http:///no-host",
        ] {
            let err = fetch(bad, FetchLimits::default()).unwrap_err();
            assert!(
                !err.to_string().is_empty(),
                "expected error for disallowed URL `{bad}`"
            );
        }
    }

    #[test]
    fn blocks_loopback_ssrf_by_default() {
        let err = fetch("http://127.0.0.1:9/secret", FetchLimits::default()).unwrap_err();
        let chain = format!("{err:#}");
        assert!(
            chain.contains("SSRF guard blocked non-public IP"),
            "expected SSRF guard rejection, got: {chain}"
        );
    }

    fn spawn_one_shot_server<F>(max_accepts: usize, handler: F) -> (String, thread::JoinHandle<()>)
    where
        F: Fn(usize, &str) -> Vec<u8> + Send + 'static,
    {
        let listener =
            TcpListener::bind("127.0.0.1:0").expect("failed to bind local 127.0.0.1 test server");
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let handle = thread::spawn(move || {
            for idx in 0..max_accepts {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                // Read request line and drain headers so client receives clean response without RST.
                let _ = reader.read_line(&mut req_line);
                loop {
                    let mut hdr = String::new();
                    let n = reader.read_line(&mut hdr).unwrap_or(0);
                    if n == 0 || hdr.trim().is_empty() {
                        break;
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                let resp = handler(idx, path);
                // Client may close early when enforcing body size limit; broken pipe is expected.
                let _ = stream.write_all(&resp);
                // Flush error on early client close is harmless in test fixture server.
                let _ = stream.flush();
            }
        });
        (base_url, handle)
    }

    #[test]
    fn local_server_fetches_ok_and_enforces_size_redirect_and_ssrf_redirect_guards() {
        // 1. Successful fetch + User-Agent + Content-Type + 1 redirect allowed
        let (base_ok, h_ok) = spawn_one_shot_server(2, |idx, path| {
            if idx == 0 {
                assert_eq!(path, "/start");
                b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            } else {
                assert_eq!(path, "/final");
                b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 12\r\nConnection: close\r\n\r\nhello world!"
                    .to_vec()
            }
        });
        let resp = with_test_loopback_allowed(|| {
            fetch(&format!("{base_ok}/start"), FetchLimits::default()).unwrap()
        });
        h_ok.join().unwrap();
        assert_eq!(resp.status, 200);
        assert!(resp.final_url.ends_with("/final"));
        assert_eq!(
            resp.content_type.as_deref(),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(resp.bytes, b"hello world!");

        // 2. Without `with_test_loopback_allowed`, the exact same local loopback server is rejected!
        let (base_block, _h_block) = spawn_one_shot_server(0, |_, _| Vec::new());
        let err_no_guard = fetch(&format!("{base_block}/x"), FetchLimits::default()).unwrap_err();
        assert!(format!("{err_no_guard:#}").contains("SSRF guard blocked non-public IP"));

        // 3. Body size cap (`max_bytes = 64` rejects 128-byte body)
        let (base_big, h_big) = spawn_one_shot_server(1, |_, _| {
            let payload = vec![b'X'; 128];
            let mut raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            )
            .into_bytes();
            raw.extend_from_slice(&payload);
            raw
        });
        let err_big = with_test_loopback_allowed(|| {
            fetch(
                &format!("{base_big}/big"),
                FetchLimits {
                    timeout: Duration::from_secs(5),
                    max_bytes: 64,
                    max_redirects: 5,
                },
            )
            .unwrap_err()
        });
        h_big.join().unwrap();
        assert!(
            err_big.to_string().contains("exceeded max size 64 bytes"),
            "unexpected size cap error: {err_big:#}"
        );

        // 4. Redirect cap (`max_redirects = 2` rejects 3-hop redirect chain)
        let (base_redir, h_redir) = spawn_one_shot_server(3, |idx, _| {
            let next = format!("/hop{}", idx + 1);
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {next}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .into_bytes()
        });
        let err_redir = with_test_loopback_allowed(|| {
            fetch(
                &format!("{base_redir}/hop0"),
                FetchLimits {
                    timeout: Duration::from_secs(5),
                    max_bytes: 1024,
                    max_redirects: 2,
                },
            )
            .unwrap_err()
        });
        h_redir.join().unwrap();
        assert!(
            format!("{err_redir:#}")
                .to_ascii_lowercase()
                .contains("redirect"),
            "unexpected redirect error: {err_redir:#}"
        );

        // 5. SSRF redirect to blocked cloud metadata IP `http://169.254.169.254/` MUST fail even when test loopback is allowed!
        let (base_ssrf, h_ssrf) = spawn_one_shot_server(1, |_, _| {
            b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec()
        });
        let err_ssrf = with_test_loopback_allowed(|| {
            fetch(&format!("{base_ssrf}/bounce"), FetchLimits::default()).unwrap_err()
        });
        h_ssrf.join().unwrap();
        assert!(
            format!("{err_ssrf:#}").contains("SSRF guard blocked non-public IP 169.254.169.254"),
            "expected SSRF guard on redirect to 169.254.169.254, got: {err_ssrf:#}"
        );

        // 6. Non-2xx HTTP status (e.g. 503) returns Err with status code
        let (base_503, h_503) = spawn_one_shot_server(1, |_, _| {
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy"
                .to_vec()
        });
        let err_503 = with_test_loopback_allowed(|| {
            fetch(&format!("{base_503}/down"), FetchLimits::default()).unwrap_err()
        });
        h_503.join().unwrap();
        assert!(
            err_503.to_string().contains("503"),
            "expected HTTP status 503 error, got: {err_503:#}"
        );
    }
}
