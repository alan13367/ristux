#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::vec::Vec;
use ristux_userland::{io, net, sys};

/// The host with its port as it is written, the host, the port, and the path.
fn parse_target(target: &[u8]) -> Option<(&[u8], &[u8], u16, &[u8])> {
    let rest = target.strip_prefix(b"http://").unwrap_or(target);
    let slash = rest.iter().position(|byte| *byte == b'/');
    let (site, path) = rest.split_at(slash.unwrap_or(rest.len()));
    let path = if path.is_empty() { b"/" } else { path };
    let (host, port) = match site.iter().position(|byte| *byte == b':') {
        Some(colon) => (&site[..colon], net::parse_port(&site[colon + 1..])?),
        None => (site, 80),
    };
    Some((site, host, port, path))
}

fn main(args: &[&[u8]]) -> i32 {
    let [_, target] = *args else {
        let _ = sys::write(2, b"usage: curl_lite [http://]HOST[:PORT][/PATH]\n");
        return 2;
    };
    let Some((site, host, port, path)) = parse_target(target) else {
        let _ = sys::write(2, b"curl_lite: bad URL\n");
        return 1;
    };
    let Some(ip) = net::lookup_or_say("curl_lite", host) else {
        return 1;
    };

    let fd = sys::socket(sys::AF_INET, sys::SOCK_STREAM, 0);
    if fd < 0 {
        let _ = sys::write(2, b"curl_lite: socket failed\n");
        return 1;
    }
    let addr = sys::SockAddrIn::new(ip, port);
    if sys::connect(fd as i32, &addr) < 0 {
        let _ = sys::write(2, b"curl_lite: connect failed\n");
        return 1;
    }

    let mut request = Vec::new();
    request.extend_from_slice(b"GET ");
    request.extend_from_slice(path);
    request.extend_from_slice(b" HTTP/1.0\r\nHost: ");
    request.extend_from_slice(site);
    request.extend_from_slice(b"\r\n\r\n");
    if sys::sendto(fd as i32, &request, 0) < 0 {
        let _ = sys::write(2, b"curl_lite: send failed\n");
        return 1;
    }

    // The server closes the connection after an HTTP/1.0 response.
    let mut buffer = [0u8; 4096];
    loop {
        let n = sys::recvfrom(fd as i32, &mut buffer, 0);
        if n < 0 {
            let _ = sys::write(2, b"curl_lite: recv failed\n");
            return 1;
        }
        if n == 0 {
            return 0;
        }
        if io::write_all(1, &buffer[..n as usize]) < 0 {
            return 1;
        }
    }
}

ristux_userland::program_main!(main);
