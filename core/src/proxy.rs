//! The way out for restricted tabs with `allow_hosts`: an HTTPS proxy (CONNECT, port 443) on
//! 127.0.0.1 that only goes to listed hosts. The sandbox closes the rest of the network, DNS
//! included, so a program that ignores the proxy settings reaches nothing.
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const MAX_HEAD: usize = 8 * 1024;
const MAX_CONNECTIONS: usize = 512;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// "github.com" allows that host only, "*.github.com" any host below it.
pub fn valid_host(entry: &str) -> bool {
    let name = entry.strip_prefix("*.").unwrap_or(entry);
    name.contains('.')
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

fn allowed(host: &str, list: &[String]) -> bool {
    let host = host.to_ascii_lowercase();
    list.iter().any(|entry| {
        let entry = entry.to_ascii_lowercase();
        match entry.strip_prefix("*.") {
            Some(parent) => host
                .strip_suffix(parent)
                .is_some_and(|sub| sub.len() > 1 && sub.ends_with('.')),
            None => host == entry,
        }
    })
}

/// A listed name that points back at this machine would open its local servers.
fn this_machine(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.is_loopback() || a.is_unspecified() || a.is_link_local(),
        IpAddr::V6(a) => a.is_loopback() || a.is_unspecified() || a.is_unicast_link_local(),
    }
}

fn resolve(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    Ok((host, port)
        .to_socket_addrs()?
        .filter(|a| !this_machine(a.ip()))
        .collect())
}

/// The port of the proxy for `hosts`: one per list, for as long as tine runs.
pub fn port_for(hosts: &[String]) -> io::Result<u16> {
    static RUNNING: Mutex<Option<HashMap<Vec<String>, u16>>> = Mutex::new(None);
    let mut running = RUNNING.lock().unwrap();
    let running = running.get_or_insert_default();
    if let Some(port) = running.get(hosts) {
        return Ok(*port);
    }
    let port = start(hosts.to_vec(), resolve)?;
    running.insert(hosts.to_vec(), port);
    Ok(port)
}

/// What makes tools use the proxy. Plain http goes there too, to be refused with a reason
/// instead of failing at DNS; local servers do not.
pub fn env(port: u16) -> Vec<(String, std::ffi::OsString)> {
    let url = format!("http://127.0.0.1:{port}");
    let none = "localhost,127.0.0.1";
    [
        ("HTTP_PROXY", url.as_str()),
        ("HTTPS_PROXY", &url),
        ("ALL_PROXY", &url),
        ("NO_PROXY", none),
        ("http_proxy", &url),
        ("https_proxy", &url),
        ("all_proxy", &url),
        ("no_proxy", none),
        // Node's own fetch looks at these variables only when told to.
        ("NODE_USE_ENV_PROXY", "1"),
    ]
    .map(|(k, v)| (k.to_string(), v.into()))
    .into()
}

type Resolve = fn(&str, u16) -> io::Result<Vec<SocketAddr>>;

fn start(hosts: Vec<String>, resolve: Resolve) -> io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let hosts = Arc::new(hosts);
    let open = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            if open.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                continue;
            }
            open.fetch_add(1, Ordering::Relaxed);
            let (hosts, open) = (hosts.clone(), open.clone());
            thread::spawn(move || {
                let _ = serve(client, &hosts, resolve);
                open.fetch_sub(1, Ordering::Relaxed);
            });
        }
    });
    Ok(port)
}

fn serve(mut client: TcpStream, hosts: &[String], resolve: Resolve) -> io::Result<()> {
    client.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    let mut head = Vec::new();
    // Byte by byte, so nothing after the blank line (the TLS hello) is swallowed.
    while !head.ends_with(b"\r\n\r\n") {
        let mut b = [0];
        if head.len() >= MAX_HEAD || client.read(&mut b)? == 0 {
            return Ok(());
        }
        head.push(b[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let mut words = head.lines().next().unwrap_or("").split(' ');
    let target = match (words.next(), words.next()) {
        (Some("CONNECT"), Some(t)) => t,
        _ => return refuse(&mut client, "only https goes through tine's proxy"),
    };
    let Some(host) = target.strip_suffix(":443") else {
        return refuse(&mut client, "only port 443 goes through tine's proxy");
    };
    if !allowed(host, hosts) {
        return refuse(&mut client, "this host is not in [sandbox] allow_hosts");
    }
    let server = resolve(host, 443)
        .unwrap_or_default()
        .iter()
        .find_map(|a| TcpStream::connect_timeout(a, CONNECT_TIMEOUT).ok());
    let Some(mut server) = server else {
        return answer(&mut client, "502 Bad Gateway", "could not connect");
    };
    client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
    client.set_read_timeout(None)?;
    let (mut from, mut to) = (client.try_clone()?, server.try_clone()?);
    let up = thread::spawn(move || {
        let _ = io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut server, &mut client);
    // Both ways: the server is done, so the thread above must not wait for the client.
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
    let _ = up.join();
    Ok(())
}

fn refuse(client: &mut TcpStream, why: &str) -> io::Result<()> {
    answer(client, "403 Forbidden", why)
}

fn answer(client: &mut TcpStream, status: &str, why: &str) -> io::Result<()> {
    write!(
        client,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\ntine: {why}\n",
        why.len() + 7
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_whole_hosts_only() {
        let list = ["github.com".to_string(), "*.npmjs.org".into()];
        for yes in [
            "github.com",
            "GitHub.com",
            "registry.npmjs.org",
            "a.b.npmjs.org",
        ] {
            assert!(allowed(yes, &list), "{yes}");
        }
        for no in [
            "api.github.com",
            "evilgithub.com",
            "github.com.evil.io",
            "npmjs.org",
            ".npmjs.org",
            "evilnpmjs.org",
            "github.com:22",
            "",
        ] {
            assert!(!allowed(no, &list), "{no}");
        }
        assert!(valid_host("*.npmjs.org") && valid_host("github.com"));
        for bad in [
            "*",
            "*.",
            "*.com",
            "https://x.y",
            "x.y:443",
            "a b.c",
            "",
            ".x.y",
            "x.y.",
        ] {
            assert!(!valid_host(bad), "{bad}");
        }
    }

    #[test]
    fn a_name_for_this_machine_is_refused() {
        for ip in [
            "127.0.0.1",
            "127.9.9.9",
            "0.0.0.0",
            "169.254.169.254",
            "::1",
            "::ffff:127.0.0.1",
            "fe80::1",
        ] {
            assert!(this_machine(ip.parse().unwrap()), "{ip}");
        }
        assert!(!this_machine("140.82.121.4".parse().unwrap()));
        assert!(resolve("localhost", 443).unwrap().is_empty());
    }

    /// Every allowed name goes to a local echo server here, whose port the test picks.
    #[test]
    fn tunnels_listed_hosts_and_refuses_the_rest() {
        static ECHO: Mutex<Option<SocketAddr>> = Mutex::new(None);
        let echo = TcpListener::bind("127.0.0.1:0").unwrap();
        *ECHO.lock().unwrap() = Some(echo.local_addr().unwrap());
        thread::spawn(move || {
            for mut c in echo.incoming().flatten() {
                let mut from = c.try_clone().unwrap();
                let _ = io::copy(&mut from, &mut c);
            }
        });
        let port = start(vec!["ok.test".into()], |_, _| {
            Ok(ECHO.lock().unwrap().iter().copied().collect())
        })
        .unwrap();
        let talk = |request: &str| {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            c.write_all(request.as_bytes()).unwrap();
            c.shutdown(Shutdown::Write).unwrap();
            let mut out = String::new();
            c.read_to_string(&mut out).unwrap();
            out
        };
        let ok = talk("CONNECT ok.test:443 HTTP/1.1\r\nHost: ok.test\r\n\r\nhello");
        assert!(
            ok.starts_with("HTTP/1.1 200 ") && ok.ends_with("\r\n\r\nhello"),
            "{ok}"
        );
        for bad in [
            "CONNECT no.test:443 HTTP/1.1\r\n\r\n",
            "CONNECT ok.test:22 HTTP/1.1\r\n\r\n",
            "GET http://ok.test/ HTTP/1.1\r\n\r\n",
        ] {
            let out = talk(bad);
            assert!(out.starts_with("HTTP/1.1 403 "), "{bad}: {out}");
        }
        assert_eq!(talk("CONNECT ok.test:443"), "");
    }
}
