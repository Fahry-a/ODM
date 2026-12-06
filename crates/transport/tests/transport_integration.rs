//! Port of internal/transport/transport_test.go (Go): probe/get_range tests
//! against in-process mini HTTP servers and an in-process SOCKS5 relay.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use transport::{new_client, ClientConfig};

// --- helpers: minimal HTTP/1.1 servers ---

fn read_headers(s: &mut TcpStream) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        match s.read(&mut tmp) {
            Ok(0) => return buf,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.windows(2).any(|w| w == b"\n\n")
                {
                    return buf;
                }
            }
            Err(_) => return buf,
        }
    }
}

fn method_of(head: &[u8]) -> String {
    String::from_utf8_lossy(head)
        .split_whitespace()
        .nth(0)
        .unwrap_or("")
        .to_string()
}

fn header_of(head: &[u8], key: &str) -> String {
    let head = String::from_utf8_lossy(head).to_string();
    for line in head.split("\r\n") {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case(key) {
                return v.trim().to_string();
            }
        }
    }
    String::new()
}

/// `serve_range` is a tiny handler supporting "Range: bytes=a-b" (206) and a
/// plain 200 for non-range requests (mirrors the Go test's serveRange).
fn serve_range(payload: &[u8], block_head: bool) -> String {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", ln.local_addr().unwrap());
    let payload = payload.to_vec();
    std::thread::spawn(move || {
        for stream in ln.incoming() {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            let payload = payload.clone();
            std::thread::spawn(move || {
                let head = read_headers(&mut s);
                if block_head && method_of(&head) == "HEAD" {
                    let _ = s.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
                    return;
                }
                let rng = header_of(&head, "range");
                if !rng.is_empty() {
                    if let Some((start, end)) = parse_client_range(&rng, payload.len()) {
                        let resp = format!(
                            "HTTP/1.1 206 Partial Content\r\nConnection: close\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\n\r\n",
                            start,
                            end,
                            payload.len(),
                            end - start + 1
                        );
                        let _ = s.write_all(resp.as_bytes());
                        let _ = s.write_all(&payload[start..=end]);
                        return;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.write_all(&payload);
            });
        }
    });
    url
}

/// Server that ignores Range and always serves 200 with full body.
fn serve_no_range(payload: &[u8]) -> String {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", ln.local_addr().unwrap());
    let payload = payload.to_vec();
    std::thread::spawn(move || {
        for stream in ln.incoming() {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            let payload = payload.clone();
            std::thread::spawn(move || {
                let _head = read_headers(&mut s);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.write_all(&payload);
            });
        }
    });
    url
}

/// Server that ignores Range and sends only the first KiB of a larger
/// declared body, then keeps the connection open.
fn serve_no_range_stalled_body(total: usize) -> String {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", ln.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in ln.incoming() {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            let total = total;
            std::thread::spawn(move || {
                let _head = read_headers(&mut s);
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n\r\n");
                if s.write_all(resp.as_bytes()).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
                if s.write_all(&vec![0u8; 1024]).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(5));
            });
        }
    });
    url
}

/// Server that answers HEAD with 200 and GET with 200 + "hello" (no
/// Content-Length).
fn serve_sizeless() -> String {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", ln.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in ln.incoming() {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            std::thread::spawn(move || {
                let head = read_headers(&mut s);
                if method_of(&head) == "HEAD" {
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                    return;
                }
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\nhello");
                let _ = s.shutdown(Shutdown::Write);
            });
        }
    });
    url
}

/// Redirect-loop server: every request gets a 302 to "/".
fn serve_redirect_loop() -> String {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", ln.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in ln.incoming() {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            std::thread::spawn(move || {
                let _head = read_headers(&mut s);
                let _ =
                    s.write_all(b"HTTP/1.1 302 Found\r\nLocation: /\r\nContent-Length: 0\r\n\r\n");
            });
        }
    });
    url
}

fn parse_client_range(h: &str, total: usize) -> Option<(usize, usize)> {
    // "bytes=4-7"
    let (_, rng) = h.split_once('=')?;
    let (sstr, estr) = rng.split_once('-')?;
    let mut e = atoi(estr);
    let s = atoi(sstr);
    if e < 0 || e >= total as i64 {
        e = total as i64 - 1;
    }
    Some((s as usize, e as usize))
}

fn atoi(s: &str) -> i64 {
    let mut n = 0i64;
    for c in s.chars() {
        if c < '0' || c > '9' {
            break;
        }
        n = n * 10 + (c as i64 - '0' as i64);
    }
    n
}

// --- tests ---

#[tokio::test]
async fn test_probe_conditional_not_modified() {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", ln.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(String::new()));
    let seen_server = seen.clone();
    std::thread::spawn(move || {
        if let Ok(mut s) = ln.incoming().next().unwrap() {
            let head = read_headers(&mut s);
            *seen_server.lock().unwrap() = header_of(&head, "If-Modified-Since");
            let _ = s.write_all(
                b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\nContent-Length: 0\r\n\r\n",
            );
        }
    });

    let c = new_client(ClientConfig::default()).unwrap();
    let pr = c.probe_with_options(&url, 1_445_412_480).await.unwrap();
    assert!(pr.not_modified, "304 must be preserved: {pr:?}");
    assert_eq!(pr.status_code, 304);
    assert_eq!(pr.last_modified, 1_445_412_480);
    assert_eq!(*seen.lock().unwrap(), "Wed, 21 Oct 2015 07:28:00 GMT");
}

#[tokio::test]
async fn test_probe_head_accepts_ranges() {
    let url = serve_range(&vec![0u8; 1000], false);
    let c = new_client(ClientConfig {
        max_redirect: 5,
        check_certificate: true,
        ..Default::default()
    })
    .unwrap();
    let pr = c.probe(&url).await.unwrap();
    assert!(pr.supports_range, "want range support, got {pr:?}");
    assert_eq!(pr.total_size, 1000);
    assert!(!pr.single_stream, "should not be single-stream");
}

#[tokio::test]
async fn test_probe_head_blocked_falls_back_to_range_get() {
    let url = serve_range(&vec![0u8; 500], true /* block HEAD */);
    let c = new_client(ClientConfig {
        max_redirect: 5,
        ..Default::default()
    })
    .unwrap();
    let pr = c.probe(&url).await.unwrap();
    assert!(
        pr.supports_range,
        "range probe fallback must succeed, got {pr:?}"
    );
    assert_eq!(pr.total_size, 500);
}

#[tokio::test]
async fn test_probe_no_range_support_single_stream() {
    let url = serve_no_range(&vec![0u8; 256]);
    let c = new_client(ClientConfig {
        max_redirect: 5,
        ..Default::default()
    })
    .unwrap();
    let pr = c.probe(&url).await.unwrap();
    assert!(!pr.supports_range, "must report no range support");
    assert!(pr.single_stream, "want single-stream, got {pr:?}");
    assert_eq!(pr.total_size, 256);
}

#[tokio::test]
async fn test_probe_does_not_drain_full_no_range_body() {
    let url = serve_no_range_stalled_body(1024 * 1024);
    let c = new_client(ClientConfig {
        max_redirect: 5,
        ..Default::default()
    })
    .unwrap();
    let pr = tokio::time::timeout(Duration::from_secs(1), c.probe(&url))
        .await
        .expect("probe must not wait for the entire non-Range body")
        .expect("probe must succeed");
    assert!(pr.single_stream, "want single-stream, got {pr:?}");
    assert_eq!(pr.total_size, 1024 * 1024);
}

#[tokio::test]
async fn test_probe_sizeless_stream() {
    let url = serve_sizeless();
    let c = new_client(ClientConfig {
        max_redirect: 5,
        ..Default::default()
    })
    .unwrap();
    let pr = c.probe(&url).await.unwrap();
    assert_eq!(pr.total_size, -1, "want sizeless (-1)");
    assert!(pr.single_stream, "sizeless must be single-stream");
}

#[tokio::test]
async fn test_get_range_partial_content() {
    let url = serve_range(b"0123456789ABCDEF", false);
    let c = new_client(ClientConfig {
        max_redirect: 5,
        ..Default::default()
    })
    .unwrap();
    let resp = c.get_range(&url, 4, 7, "").await.unwrap();
    assert_eq!(resp.status().as_u16(), 206);
    let got = resp.bytes().await.unwrap();
    assert_eq!(&got[..], b"4567");
}

#[tokio::test]
async fn test_redirect_limit() {
    let url = serve_redirect_loop();
    let c = new_client(ClientConfig {
        max_redirect: 2,
        ..Default::default()
    })
    .unwrap();
    assert!(c.probe(&url).await.is_err());
}

/// Redirects once to a final 200 with a body.
fn serve_one_redirect() -> String {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", ln.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in ln.incoming() {
            let Ok(mut s) = stream else { break };
            let head = read_headers(&mut s);
            let path = String::from_utf8_lossy(&head)
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            if path == "/final" {
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
                );
            } else {
                let _ = s.write_all(b"HTTP/1.1 302 Found\r\nLocation: /final\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
            }
        }
    });
    url
}

/// Redirects twice to a final 200 with a body.
fn serve_two_redirects() -> String {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", ln.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in ln.incoming() {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            std::thread::spawn(move || {
                let head = read_headers(&mut s);
                let path = String::from_utf8_lossy(&head)
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                if path == "/final" {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
                    );
                } else {
                    let target = if path == "/" { "/one" } else { "/final" };
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {target}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                    );
                    let _ = s.write_all(resp.as_bytes());
                }
            });
        }
    });
    url
}

#[tokio::test]
async fn test_redirect_limit_allows_configured_hops() {
    let c = new_client(ClientConfig {
        max_redirect: 1,
        ..Default::default()
    })
    .unwrap();
    let one = serve_one_redirect();
    let resp = c.new_get_request(&one).send().await.unwrap();
    assert_eq!(
        resp.status().as_u16(),
        200,
        "max_redirect=1 must allow one hop"
    );
    assert_eq!(&resp.bytes().await.unwrap()[..], b"ok");

    let two = serve_two_redirects();
    assert!(
        c.new_get_request(&two).send().await.is_err(),
        "second hop must be rejected with max_redirect=1"
    );
}

#[tokio::test]
async fn test_redirect_budget_is_per_request_not_per_client() {
    let url = serve_two_redirects();
    let c = new_client(ClientConfig {
        max_redirect: 3,
        ..Default::default()
    })
    .unwrap();
    // With a shared counter, the third request has already spent the budget
    // (2+2 redirects) and fails; the budget must reset per redirect chain.
    for _ in 0..4 {
        let resp = match c.new_get_request(&url).send().await {
            Ok(r) => r,
            Err(e) => panic!("redirect request failed: {e:?}"),
        };
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(&resp.bytes().await.unwrap()[..], b"ok");
    }
}

// --- SOCKS5 proxy tests ---

const SOCKS_ATYP_IPV4: u8 = 0x01;
const SOCKS_ATYP_IPV6: u8 = 0x04;
const SOCKS_ATYP_FQDN: u8 = 0x03;

/// One CONNECT request the proxy received.
#[derive(Clone, Debug)]
struct SocksReq {
    atyp: u8,     // address type as sent by the client
    host: String, // target host as sent by the client (IP literal or FQDN)
    #[allow(dead_code)]
    port: u16, // target port as sent by the client
}

/// Minimal in-process SOCKS5 server (RFC 1928): greeting + method negotiation,
/// a CONNECT request, then a plain bidirectional TCP relay. Records every
/// CONNECT. map_host lets the "proxy" resolve hostnames the client cannot
/// (e.g. fake-proxy-only.invalid → 127.0.0.1).
struct TestSocksServer {
    ln: TcpListener,
    map_host: HashMap<String, String>,
    reqs: Arc<Mutex<Vec<SocksReq>>>,
}

impl TestSocksServer {
    fn new(map_host: HashMap<String, String>) -> Arc<TestSocksServer> {
        let ln = TcpListener::bind("127.0.0.1:0").unwrap();
        let s = Arc::new(TestSocksServer {
            ln,
            map_host,
            reqs: Arc::new(Mutex::new(Vec::new())),
        });
        let s2 = Arc::clone(&s);
        std::thread::spawn(move || s2.accept_loop());
        s
    }

    fn addr(&self) -> String {
        self.ln.local_addr().unwrap().to_string()
    }

    fn requests(&self) -> Vec<SocksReq> {
        self.reqs.lock().unwrap().clone()
    }

    fn accept_loop(self: Arc<Self>) {
        for stream in self.ln.incoming() {
            if let Ok(c) = stream {
                let s = Arc::clone(&self);
                std::thread::spawn(move || s.handle_conn(c));
            }
        }
    }

    fn handle_conn(self: Arc<Self>, mut c: TcpStream) {
        let _ = c.set_read_timeout(Some(Duration::from_secs(10)));

        // Greeting: VER(5) NMETHODS METHODS...
        let mut hdr = [0u8; 2];
        if c.read_exact(&mut hdr).is_err() || hdr[0] != 5 {
            return;
        }
        let mut methods = vec![0u8; hdr[1] as usize];
        if c.read_exact(&mut methods).is_err() {
            return;
        }
        let _ = c.write_all(&[5, 0]);

        // CONNECT request: VER(5) CMD(1) RSV(0) ATYP ADDR PORT.
        let mut req = [0u8; 4];
        if c.read_exact(&mut req).is_err() || req[0] != 5 || req[1] != 1 || req[2] != 0 {
            return;
        }
        let host = match read_socks_addr(&mut c, req[3]) {
            Some(h) => h,
            None => return,
        };
        let mut portb = [0u8; 2];
        if c.read_exact(&mut portb).is_err() {
            return;
        }
        let port = u16::from_be_bytes(portb);
        self.reqs.lock().unwrap().push(SocksReq {
            atyp: req[3],
            host: host.clone(),
            port,
        });

        // Resolve the target: an explicit mapping wins; loopback goes to
        // 127.0.0.1 (the origin listens on IPv4 loopback only; the client may
        // legitimately resolve "localhost" to ::1).
        let resolved = self
            .map_host
            .get(&host)
            .cloned()
            .or_else(|| {
                if let Ok(ip) = host.parse::<IpAddr>() {
                    if ip.is_loopback() {
                        return Some("127.0.0.1".to_string());
                    }
                }
                None
            })
            .unwrap_or(host);
        let mut target = match TcpStream::connect((resolved.as_str(), port)) {
            Ok(t) => t,
            Err(_) => {
                let _ = c.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
                return;
            }
        };
        let _ = c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        let _ = c.set_read_timeout(None);

        // Plain TCP relay in both directions; half-close so both sides see
        // EOF.
        let mut tc = target.try_clone().unwrap();
        let mut cc = c.try_clone().unwrap();
        std::thread::spawn(move || {
            let _ = io::copy(&mut tc, &mut cc);
            let _ = cc.shutdown(Shutdown::Write);
        });
        let _ = io::copy(&mut c, &mut target);
        let _ = target.shutdown(Shutdown::Write);
    }
}

fn read_socks_addr(c: &mut TcpStream, atyp: u8) -> Option<String> {
    match atyp {
        SOCKS_ATYP_IPV4 => {
            let mut b = [0u8; 4];
            c.read_exact(&mut b)
                .ok()
                .map(|_| Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string())
        }
        SOCKS_ATYP_IPV6 => {
            let mut b = [0u8; 16];
            c.read_exact(&mut b)
                .ok()
                .map(|_| Ipv6Addr::from(b).to_string())
        }
        SOCKS_ATYP_FQDN => {
            let mut l = [0u8; 1];
            c.read_exact(&mut l).ok()?;
            let mut b = vec![0u8; l[0] as usize];
            c.read_exact(&mut b).ok()?;
            Some(String::from_utf8_lossy(&b).into_owned())
        }
        _ => None,
    }
}

/// socksOrigin serves payload with Range support and sets Connection: close
/// so the relay terminates deterministically once the response is delivered.
fn socks_origin(payload: &[u8]) -> String {
    let ln = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", ln.local_addr().unwrap());
    let payload = payload.to_vec();
    std::thread::spawn(move || {
        for stream in ln.incoming() {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            let payload = payload.clone();
            std::thread::spawn(move || {
                let head = read_headers(&mut s);
                let rng = header_of(&head, "range");
                let mut resp = String::from(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nAccept-Ranges: bytes\r\n",
                );
                if rng.is_empty() {
                    resp.push_str(&format!("Content-Length: {}\r\n\r\n", payload.len()));
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.write_all(&payload);
                    return;
                }
                let (start, end) = match parse_client_range(&rng, payload.len()) {
                    Some((s_, mut e)) => {
                        if rng.ends_with('-') {
                            e = payload.len() - 1;
                        }
                        (s_, e)
                    }
                    None => {
                        let _ = s.write_all(
                            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n",
                        );
                        return;
                    }
                };
                resp = resp.replacen("HTTP/1.1 200 OK", "HTTP/1.1 206 Partial Content", 1);
                resp.push_str(&format!(
                    "Content-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\n\r\n",
                    start,
                    end,
                    payload.len(),
                    end - start + 1
                ));
                let _ = s.write_all(resp.as_bytes());
                let _ = s.write_all(&payload[start..=end]);
            });
        }
    });
    url
}

#[tokio::test]
async fn test_socks5_proxy_download() {
    let payload = b"0123456789abcdef-socks5-through-the-proxy".to_vec();
    let origin = socks_origin(&payload);
    let px = TestSocksServer::new(HashMap::new());
    let c = new_client(ClientConfig {
        proxy: format!("socks5://{}", px.addr()),
        max_redirect: 5,
        check_certificate: true,
        timeout: Duration::from_secs(10),
        ..Default::default()
    })
    .unwrap();

    // Target the origin by hostname: with socks5 the client must resolve it
    // locally and send an IP address to the proxy.
    let target = origin.replacen("127.0.0.1", "localhost", 1);
    let resp = c.get_range(&target, 0, -1, "").await.unwrap();
    assert_eq!(resp.status().as_u16(), 206);
    let got = resp.bytes().await.unwrap();
    assert_eq!(&got[..], payload.as_slice());

    let reqs = px.requests();
    assert!(!reqs.is_empty(), "proxy saw no CONNECT requests");
    for r in reqs {
        assert!(
            r.atyp == SOCKS_ATYP_IPV4 || r.atyp == SOCKS_ATYP_IPV6,
            "socks5 must send an IP to the proxy, got atyp={} host={:?}",
            r.atyp,
            r.host
        );
    }
}

#[tokio::test]
async fn test_socks5h_proxy_side_dns() {
    let payload = b"socks5h-resolves-at-the-proxy".to_vec();
    let origin = socks_origin(&payload);
    let port = origin
        .rsplit(':')
        .next()
        .unwrap()
        .trim_end_matches('/')
        .to_string();

    // fake-proxy-only.invalid is unresolvable on the client side; only the
    // proxy knows how to reach it. With socks5h the client must send the
    // hostname and let the proxy resolve it.
    let fake_host = "fake-proxy-only.invalid";
    let mut map = HashMap::new();
    map.insert(fake_host.to_string(), "127.0.0.1".to_string());
    let px = TestSocksServer::new(map);
    let c = new_client(ClientConfig {
        proxy: format!("socks5h://{}", px.addr()),
        max_redirect: 5,
        timeout: Duration::from_secs(10),
        ..Default::default()
    })
    .unwrap();

    let target = format!("http://{fake_host}:{port}/");
    let resp = c
        .get_range(&target, 0, payload.len() as i64 - 1, "")
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 206);
    let got = resp.bytes().await.unwrap();
    assert_eq!(&got[..], payload.as_slice());

    let found = px
        .requests()
        .iter()
        .any(|r| r.atyp == SOCKS_ATYP_FQDN && r.host == fake_host);
    assert!(
        found,
        "proxy never saw a CONNECT for {fake_host:?} (proxy-side DNS not used)"
    );
}

#[test]
fn test_http_proxy_still_wired_via_transport_proxy() {
    // Go: tr.Proxy != nil with http user:pass proxy. reqwest: construction
    // succeeds; asserting the internal transport pointer is not possible on
    // reqwest's API, so we pin "valid construction + URL accepted".
    let c = new_client(ClientConfig {
        proxy: "http://user:pass@127.0.0.1:3128".into(),
        max_redirect: 5,
        ..Default::default()
    });
    assert!(c.is_ok(), "http proxy must be accepted");
}

/// Termux has no CA bundle at the paths openssl-probe checks. Simulate an
/// empty platform store with SSL_CERT_FILE/DIR: reqwest's platform verifier
/// then fails with a bare "builder error" unless fallback roots are supplied.
#[test]
fn test_client_builds_without_system_ca_store() {
    static ENV_LOCK: Mutex<()> = Mutex::new(());
    let _guard = ENV_LOCK.lock().unwrap();

    let dir = std::env::temp_dir().join(format!("odm-empty-ca-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("empty.pem");
    std::fs::write(&file, b"").unwrap();

    let old_file = std::env::var_os("SSL_CERT_FILE");
    let old_dir = std::env::var_os("SSL_CERT_DIR");
    std::env::set_var("SSL_CERT_FILE", &file);
    std::env::set_var("SSL_CERT_DIR", &dir);

    let built = new_client(ClientConfig {
        check_certificate: true,
        ..Default::default()
    });

    match old_file {
        Some(v) => std::env::set_var("SSL_CERT_FILE", v),
        None => std::env::remove_var("SSL_CERT_FILE"),
    }
    match old_dir {
        Some(v) => std::env::set_var("SSL_CERT_DIR", v),
        None => std::env::remove_var("SSL_CERT_DIR"),
    }

    assert!(
        built.is_ok(),
        "client must build with no system CA store: {:?}",
        built.err()
    );
}

#[test]
fn test_socks5_proxy_invalid_url() {
    for u in [
        "socks5://",                // missing host
        "socks5://:1080",           // empty host
        "socks5://127.0.0.1:0",     // port out of range
        "socks5://127.0.0.1:99999", // port out of range
        "socks5h://[::1",           // url parse rejects
        "socks5://host:notaport",   // url parse rejects
        "ftp://example.com",        // unsupported scheme
    ] {
        assert!(
            new_client(ClientConfig {
                proxy: u.to_string(),
                ..Default::default()
            })
            .is_err(),
            "NewClient(Proxy={u:?}): expected an error, got nil"
        );
    }
}
