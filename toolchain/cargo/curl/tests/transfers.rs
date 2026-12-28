//! Transfers with servers that do what real ones do now and then.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use curl::{
    easy::{Easy2, Handler, List, ReadError, WriteError},
    multi::{Message, Multi},
};

#[derive(Default)]
struct Seen {
    head: String,
    content: Vec<u8>,
    sends: Vec<u8>,
    last_progress: (f64, f64),
}

impl Handler for Seen {
    fn write(&mut self, data: &[u8]) -> Result<usize, WriteError> {
        self.content.extend_from_slice(data);
        Ok(data.len())
    }

    fn read(&mut self, data: &mut [u8]) -> Result<usize, ReadError> {
        Ok(self.sends.as_slice().read(data).inspect(|count| drop(self.sends.drain(..count))).unwrap())
    }

    fn header(&mut self, line: &[u8]) -> bool {
        self.head.push_str(str::from_utf8(line).unwrap());
        true
    }

    fn progress(&mut self, total: f64, now: f64, _: f64, _: f64) -> bool {
        self.last_progress = (total, now);
        true
    }
}

/// Reads one request: its first lines, and its content.
fn request(input: &mut BufReader<TcpStream>) -> Option<(String, Vec<u8>)> {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if input.read_line(&mut head).ok()? == 0 {
            return None;
        }
    }
    let lower = head.to_lowercase();
    let mut content = Vec::new();
    if lower.contains("transfer-encoding: chunked") {
        loop {
            let mut line = String::new();
            input.read_line(&mut line).ok()?;
            let len = usize::from_str_radix(line.trim(), 16).unwrap();
            let mut chunk = vec![0; len + 2];
            input.read_exact(&mut chunk).ok()?;
            content.extend_from_slice(&chunk[..len]);
            if len == 0 {
                break;
            }
        }
    } else if let Some((_, rest)) = lower.split_once("content-length: ") {
        let len = rest.lines().next().unwrap().parse().unwrap();
        content.resize(len, 0);
        input.read_exact(&mut content).ok()?;
    }
    Some((head, content))
}

/// A server that answers each request on each connection with what the function says. The first
/// number counts connections, the second one requests on one. No answer closes the connection.
/// Returns its address and what it was asked.
fn server<F>(answer: F) -> (String, mpsc::Receiver<(String, Vec<u8>)>)
where
    F: Fn(usize, usize, &str) -> Option<Vec<u8>> + Send + Sync + Copy + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (tell, asked) = mpsc::channel();
    thread::spawn(move || {
        for (connection, stream) in listener.incoming().enumerate() {
            let tell = tell.clone();
            thread::spawn(move || {
                let mut input = BufReader::new(stream.unwrap());
                for count in 0.. {
                    let Some(asked) = request(&mut input) else { return };
                    let answer = answer(connection, count, &asked.0);
                    let _ = tell.send(asked);
                    let Some(answer) = answer else { return };
                    input.get_mut().write_all(&answer).unwrap();
                }
            });
        }
    });
    (address, asked)
}

fn ok(content: &str) -> Option<Vec<u8>> {
    let len = content.len();
    Some(format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n{content}").into_bytes())
}

fn easy(url: &str) -> Easy2<Seen> {
    let mut easy = Easy2::new(Seen::default());
    easy.url(url).unwrap();
    easy.follow_location(true).unwrap();
    easy.progress(true).unwrap();
    easy.accept_encoding("").unwrap();
    easy
}

fn fields(lines: &[&str]) -> List {
    let mut list = List::new();
    lines.iter().for_each(|line| list.append(line).unwrap());
    list
}

#[test]
fn uses_a_connection_again() {
    let (address, asked) = server(|connection, count, _| ok(&format!("{connection} {count}")));
    let mut easy = easy(&address);
    for count in 0..3 {
        easy.get_mut().content.clear();
        easy.perform().unwrap();
        assert_eq!(easy.get_ref().content, format!("0 {count}").as_bytes());
    }
    assert_eq!(easy.response_code(), Ok(200));
    assert_eq!(easy.primary_ip(), Ok(Some("127.0.0.1")));
    assert_eq!(easy.get_ref().last_progress, (3.0, 3.0));
    assert!(asked.recv().unwrap().0.starts_with("GET / HTTP/1.1\r\n"));
}

#[test]
fn asks_again_when_the_connection_was_closed() {
    let (address, _asked) = server(|connection, count, _| match count {
        0 => ok(&connection.to_string()),
        _ => None,
    });
    let mut easy = easy(&address);
    easy.perform().unwrap();
    easy.perform().unwrap();
    assert_eq!(easy.get_ref().content, b"01");
}

#[test]
fn unpacks() {
    let (address, asked) = server(|_, _, _| {
        // Two parts, as `gzip` allows.
        let mut packed = Vec::new();
        for part in ["one ", "two"] {
            let mut encoder = flate2::write::GzEncoder::new(&mut packed, Default::default());
            encoder.write_all(part.as_bytes()).unwrap();
        }
        let mut answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            packed.len()
        )
        .into_bytes();
        answer.extend(packed);
        Some(answer)
    });
    let mut easy = easy(&address);
    for _ in 0..2 {
        easy.get_mut().content.clear();
        easy.perform().unwrap();
        assert_eq!(easy.get_ref().content, b"one two");
    }
    assert!(asked.recv().unwrap().0.contains("Accept-Encoding: gzip\r\n"));
}

#[test]
fn keeps_secrets_from_other_servers() {
    let (other, asked) = server(|_, _, _| ok("there"));
    let port = other.rsplit(':').next().unwrap().parse::<u16>().unwrap();
    // The function of a server cannot hold anything, so the port travels in the request.
    let (address, _) = server(|_, _, head| {
        let port = head.split_once("/to/").unwrap().1.split(' ').next().unwrap();
        let to = format!("http://127.0.0.1:{port}/new");
        Some(format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 4\r\n\r\ngone").into())
    });
    let mut easy = easy(&format!("{address}/to/{port}"));
    easy.http_headers(fields(&["Authorization: secret", "X-Other: 1", "Expect:"])).unwrap();
    easy.perform().unwrap();
    assert_eq!(easy.get_ref().content, b"there");
    assert_eq!(easy.effective_url(), Ok(Some(format!("{other}/new").as_str())));
    let head = asked.recv().unwrap().0;
    assert!(head.contains("X-Other: 1\r\n"));
    assert!(!head.contains("secret") && !head.contains("Expect"));
    assert!(easy.get_ref().head.starts_with("HTTP/1.1 302 Found\r\n"));
    assert!(easy.get_ref().head.contains("\r\nHTTP/1.1 200 OK\r\n"));
}

#[test]
fn sends_content() {
    let (address, asked) = server(|_, _, _| ok(""));
    let mut easy = easy(&address);
    let content = "text".repeat(20_000).into_bytes();
    easy.get_mut().sends = content.clone();
    easy.post(true).unwrap();
    easy.post_field_size(content.len() as u64).unwrap();
    easy.perform().unwrap();
    let (head, seen) = asked.recv().unwrap();
    assert!(head.starts_with("POST ") && head.contains("Content-Length: 80000\r\n"));
    assert!(seen == content);

    // The field counts more than the length that is still there.
    easy.http_headers(fields(&["Transfer-Encoding: chunked"])).unwrap();
    easy.get_mut().sends = content.clone();
    easy.perform().unwrap();
    let (head, seen) = asked.recv().unwrap();
    assert_eq!(head.matches("chunked").count(), 1);
    assert!(!head.contains("Content-Length") && seen == content);
}

#[test]
fn tells_what_went_wrong() {
    let run = |url: &str| easy(url).perform().unwrap_err();
    let (cut, _a) = server(|_, count, _| {
        (count == 0).then(|| b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nhalf".to_vec())
    });
    let mut easy = easy(&cut);
    easy.low_speed_time(Duration::from_millis(200)).unwrap();
    assert!(easy.perform().unwrap_err().is_operation_timedout());
    let (silent, _b) = server(|_, _, _| None);
    assert!(run(&silent).is_recv_error());
    let (round, _c) = server(|_, _, _| {
        Some(b"HTTP/1.1 301 Moved\r\nLocation: /\r\nContent-Length: 0\r\n\r\n".to_vec())
    });
    assert_eq!(run(&round).code(), 47);
    assert!(run("http://127.0.0.1:1/").is_couldnt_connect());
    assert!(run("http://nowhere.invalid/").is_couldnt_resolve_host());
    assert_eq!(run("ftp://127.0.0.1/").code(), 1);
    assert!(easy.proxy("http://127.0.0.1:1").is_err());
}

fn wait_for_all(multi: &Multi, mut done: impl FnMut(usize, &Message)) {
    loop {
        let running = multi.perform().unwrap();
        multi.messages(|message| {
            let token = message.token().unwrap();
            done(token, &message);
        });
        if running == 0 {
            return;
        }
        multi.wait(&mut [], Duration::from_secs(1)).unwrap();
    }
}

#[test]
fn does_many_at_once() {
    static NOW: AtomicUsize = AtomicUsize::new(0);
    static MOST: AtomicUsize = AtomicUsize::new(0);
    let (address, asked) = server(|_, _, head| {
        MOST.fetch_max(NOW.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(20));
        NOW.fetch_sub(1, Ordering::SeqCst);
        ok(head.split(' ').nth(1).unwrap())
    });
    let mut multi = Multi::new();
    multi.set_max_host_connections(2).unwrap();
    multi.pipelining(false, true).unwrap();
    let mut handles: Vec<_> = (0..60)
        .map(|number| {
            let mut handle = multi.add2(easy(&format!("{address}/{number}"))).unwrap();
            handle.set_token(number).unwrap();
            Some(handle)
        })
        .collect();
    let mut count = 0;
    wait_for_all(&multi, |token, message| {
        let handle = handles[token].take().unwrap();
        assert_eq!(message.result_for2(&handle), Some(Ok(())));
        let easy = multi.remove2(handle).unwrap();
        assert_eq!(easy.get_ref().content, format!("/{token}").as_bytes());
        count += 1;
    });
    assert_eq!(count, 60);
    assert_eq!(asked.try_iter().count(), 60);
    // Instead of one connection with many requests at once.
    let most = MOST.load(Ordering::SeqCst);
    assert!((2..=6).contains(&most), "{most}");
}

#[test]
fn forgets_what_nobody_wants() {
    let (address, _asked) = server(|_, _, _| {
        thread::sleep(Duration::from_secs(5));
        None
    });
    let multi = Multi::new();
    let handle = multi.add2(easy(&address)).unwrap();
    assert_eq!(multi.perform().unwrap(), 1);
    drop(handle);
    wait_for_all(&multi, |_, _| panic!("nobody waits for this"));
}
