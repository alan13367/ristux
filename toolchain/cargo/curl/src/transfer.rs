//! Sends a request and passes the answer on.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use flate2::bufread::MultiGzDecoder;
use ristux_http::{self as http, Body, Connection, Head, Times, Way, describe, tls::Trust, url::Url};

use crate::{
    ABORTED, Error, NOT_READ, NOT_REPEATABLE, NOT_SENT, NOT_TAKEN, TOO_MANY_REDIRECTS,
    easy::{Answer, Handler, InfoType, Request},
};

const MOST_REDIRECTS: usize = 30;
/// Servers close connections that nobody uses, usually after a longer time.
const LONGEST_UNUSED: Duration = Duration::from_secs(50);
const PART: usize = 32 * 1024;

/// Connections that can be used again, by server.
#[derive(Default)]
pub struct Pool(Mutex<HashMap<String, Vec<(Instant, BufReader<Connection>)>>>);

impl Pool {
    fn take(&self, place: &str) -> Option<BufReader<Connection>> {
        let mut all = self.0.lock().unwrap();
        let unused = all.get_mut(place)?;
        unused.retain(|(since, _)| since.elapsed() < LONGEST_UNUSED);
        unused.pop().map(|(_, input)| input)
    }

    fn put(&self, place: &str, input: BufReader<Connection>) {
        let mut all = self.0.lock().unwrap();
        let unused = all.entry(place.to_owned()).or_default();
        unused.push((Instant::now(), input));
    }
}

/// The name and value of a field such as `Accept: text/plain`. One without a value is only there
/// to leave out what would be sent otherwise.
fn field(text: &str) -> Option<(&str, &str)> {
    let (name, value) = text.split_once(':')?;
    Some((name.trim(), value.trim()))
}

/// What changes when the answer is elsewhere.
struct Step {
    url: Url,
    method: String,
    sends_content: bool,
    /// Whether this is still the server that the secrets are for.
    is_trusted: bool,
}

struct Transfer<'a, H> {
    request: &'a Request,
    handler: &'a mut H,
    pool: &'a Pool,
    is_unwanted: &'a AtomicBool,
    /// Whether some of the content was sent, which cannot be read again.
    has_read: bool,
}

pub fn run<H: Handler>(
    request: &Request,
    handler: &mut H,
    answer: &mut Answer,
    pool: &Pool,
    is_unwanted: &AtomicBool,
) -> Result<(), Error> {
    let url = Url::parse(&request.url).map_err(|text| Error::with(3, text))?;
    let mut step = Step {
        url,
        method: request.method.clone(),
        sends_content: request.sends_content,
        is_trusted: true,
    };
    let mut transfer = Transfer {
        request,
        handler,
        pool,
        is_unwanted,
        has_read: false,
    };
    for _ in 0..=MOST_REDIRECTS {
        match transfer.exchange(&step, answer)? {
            None => return Ok(()),
            Some(next) => step = next,
        }
    }
    let text = format!("Maximum ({MOST_REDIRECTS}) redirects followed");
    Err(Error::with(TOO_MANY_REDIRECTS, text))
}

impl<H: Handler> Transfer<'_, H> {
    /// Makes one request. If the answer is elsewhere, this says where.
    fn exchange(&mut self, step: &Step, answer: &mut Answer) -> Result<Option<Step>, Error> {
        if !matches!(step.url.scheme.as_str(), "http" | "https") {
            let text = format!("Protocol \"{}\" not supported", step.url.scheme);
            return Err(Error::with(1, text));
        }
        let authorities = self.request.authorities.as_ref();
        let place = format!(
            "{}://{} {} {authorities:?}",
            step.url.scheme,
            step.url.place(),
            self.request.accepts_all
        );
        let (input, head) = loop {
            // The server can close an unused connection at any time, also while we use it again.
            if let Some(mut input) = self.pool.take(&place) {
                match self.ask(&mut input, step) {
                    Ok(head) => break (input, head),
                    Err(_) if !self.has_read && !self.is_unwanted() => continue,
                    Err(err) => return Err(err),
                }
            }
            let mut input = self.connect(step)?;
            let head = self.ask(&mut input, step)?;
            break (input, head);
        };
        answer.status = head.status.into();
        answer.url = Some(step.url.to_string());
        answer.address = input
            .get_ref()
            .remote
            .map(|address| address.ip().to_string());

        for line in head.text.split_inclusive(|byte| *byte == b'\n') {
            if self.request.is_verbose {
                self.handler.debug(InfoType::HeaderIn, line);
            }
            if !self.handler.header(line) {
                return Err(Error::with(NOT_TAKEN, "Failed writing header"));
            }
        }
        let has_none = step.method == "HEAD" || matches!(head.status, 204 | 304);
        let body = Body::new(input, &head, has_none);
        let next = self.next(step, &head)?;
        let body = match &next {
            Some(_) => skip(body),
            None => Some(self.receive(body, &head)?),
        };
        let stays = head.version != "1.0"
            && !head
                .get("connection")
                .is_some_and(|value| value.eq_ignore_ascii_case("close"));
        if stays && let Some(input) = body.and_then(Body::into_connection) {
            self.pool.put(&place, input);
        }
        Ok(next)
    }

    fn is_unwanted(&self) -> bool {
        self.is_unwanted.load(Ordering::Relaxed)
    }

    fn connect(&self, step: &Step) -> Result<BufReader<Connection>, Error> {
        let request = self.request;
        let authorities = request.authorities.as_ref();
        let way = Way {
            connect_time: request.connect_time,
            idle_time: request.idle_time,
            trust: Trust {
                accepts_all: request.accepts_all,
                authorities: authorities.map(|path| path.to_string_lossy().into_owned()),
                certificate: None,
            },
            ..Way::default()
        };
        let connection = http::connect(&step.url, &way, Instant::now(), &mut Times::default())?;
        Ok(BufReader::with_capacity(PART, connection))
    }

    /// Sends the request, and reads the first lines of the answer.
    fn ask(&mut self, input: &mut BufReader<Connection>, step: &Step) -> Result<Head, Error> {
        let request = self.request;
        let given = || request.fields.iter().filter_map(|text| field(text));
        let is_given = |name: &str| given().any(|(other, _)| other.eq_ignore_ascii_case(name));
        let is_in_chunks = step.sends_content
            && (request.len.is_none()
                || given().any(|(name, value)| {
                    name.eq_ignore_ascii_case("transfer-encoding")
                        && value.eq_ignore_ascii_case("chunked")
                }));

        let mut text = format!("{} {} HTTP/1.1\r\n", step.method, step.url.path);
        let mut add = |name: &str, value: &str| {
            text.push_str(&format!("{name}: {value}\r\n"));
        };
        if !is_given("host") {
            add("Host", &step.url.place());
        }
        if let Some(name) = request.user_agent.as_deref().filter(|_| !is_given("user-agent")) {
            add("User-Agent", name);
        }
        if !is_given("accept") {
            add("Accept", "*/*");
        }
        let takes_packed = request.takes_packed && !is_given("accept-encoding");
        if takes_packed {
            add("Accept-Encoding", "gzip");
        }
        if is_in_chunks {
            add("Transfer-Encoding", "chunked");
        } else if step.sends_content {
            add("Content-Length", &request.len.unwrap_or(0).to_string());
        }
        for (name, value) in given().filter(|(_, value)| !value.is_empty()) {
            let is = |other: &str| name.eq_ignore_ascii_case(other);
            let is_ours = is("transfer-encoding") || is("content-length");
            let is_secret = is("authorization") || is("cookie");
            if !(is_ours || is_secret && !step.is_trusted) {
                add(name, value);
            }
        }
        text.push_str("\r\n");
        if request.is_verbose {
            self.handler.debug(InfoType::HeaderOut, text.as_bytes());
        }

        let sent = input.get_mut().write_all(text.as_bytes());
        sent.map_err(|err| Error::with(NOT_SENT, describe(&err)))?;
        if step.sends_content {
            let len = request.len.filter(|_| !is_in_chunks);
            // A server can answer before it has everything, for example that it wants nothing.
            if let Err(err) = self.send(input.get_mut(), len)
                && (err.code() != NOT_SENT || input.fill_buf().is_err())
            {
                return Err(err);
            }
        }
        let flushed = input.get_mut().flush();
        flushed.map_err(|err| Error::with(NOT_SENT, describe(&err)))?;
        loop {
            let head = Head::read(input)?;
            // The others only say that the answer is still to come.
            if head.status >= 200 {
                return Ok(head);
            }
        }
    }

    /// Sends the content, in chunks if its length is not known.
    fn send(&mut self, output: &mut Connection, len: Option<u64>) -> Result<(), Error> {
        if self.has_read {
            return Err(Error::new(NOT_REPEATABLE));
        }
        let failed = |err| Error::with(NOT_SENT, describe(&err));
        let mut part = vec![0; PART];
        let mut left = len;
        while left != Some(0) {
            let max = left.map_or(PART, |left| left.min(PART as u64) as usize);
            self.has_read = true;
            let count = self.handler.read(&mut part[..max]);
            let count = count.map_err(|_| Error::new(ABORTED))?;
            if self.is_unwanted() {
                return Err(Error::new(ABORTED));
            }
            match &mut left {
                None => {
                    // In one piece, so that it is one packet if it is small.
                    let mut chunk = format!("{count:x}\r\n").into_bytes();
                    chunk.extend_from_slice(&part[..count]);
                    chunk.extend_from_slice(b"\r\n");
                    output.write_all(&chunk).map_err(failed)?;
                    output.flush().map_err(failed)?;
                    if count == 0 {
                        return Ok(());
                    }
                }
                Some(_) if count == 0 => {
                    return Err(Error::with(NOT_READ, "the content ended early"));
                }
                Some(left) => {
                    output.write_all(&part[..count]).map_err(failed)?;
                    *left -= count as u64;
                }
            }
        }
        Ok(())
    }

    /// Where to go on, if the answer says so and this is wanted.
    fn next(&self, step: &Step, head: &Head) -> Result<Option<Step>, Error> {
        let is_moved = matches!(head.status, 301 | 302 | 303 | 307 | 308);
        let Some(to) = head
            .get("location")
            .filter(|_| is_moved && self.request.follows)
        else {
            return Ok(None);
        };
        let url = step.url.join(to).map_err(|text| Error::with(3, text))?;
        let is_same = |a: &Url, b: &Url| {
            a.scheme == b.scheme && a.host.eq_ignore_ascii_case(&b.host) && a.port() == b.port()
        };
        // The content is only for the first server, unless this one asks to repeat everything.
        let becomes_get = !self.request.is_custom
            && match head.status {
                301 | 302 => step.method == "POST",
                303 => step.method != "HEAD",
                _ => false,
            };
        Ok(Some(Step {
            is_trusted: step.is_trusted && is_same(&step.url, &url),
            url,
            method: match becomes_get {
                true => "GET".into(),
                false => step.method.clone(),
            },
            sends_content: step.sends_content && !becomes_get && head.status != 303,
        }))
    }

    /// Passes the content on, and gives the rest of it back.
    fn receive(&mut self, body: Body, head: &Head) -> Result<Body, Error> {
        let is_packed = self.request.takes_packed
            && head
                .get("content-encoding")
                .is_some_and(|kind| kind.eq_ignore_ascii_case("gzip"));
        let total = body.left();
        if !is_packed || total == Some(0) {
            let mut body = body;
            self.pass_on(&mut body, total, |body| body)?;
            return Ok(body);
        }
        let mut unpacked = MultiGzDecoder::new(BufReader::with_capacity(PART, body));
        self.pass_on(&mut unpacked, total, |unpacked| unpacked.get_ref().get_ref())?;
        let mut packed = unpacked.into_inner();
        let end = packed.fill_buf().map_err(|err| Error::receiving(&err))?;
        if !end.is_empty() {
            return Err(Error::with(61, "there is something behind the packed content"));
        }
        Ok(packed.into_inner())
    }

    fn pass_on<R: Read>(
        &mut self,
        content: &mut R,
        total: Option<u64>,
        body: impl Fn(&R) -> &Body,
    ) -> Result<(), Error> {
        let mut part = vec![0; PART];
        loop {
            if self.request.shows_progress {
                let total = total.unwrap_or(0);
                let done = total - body(content).left().unwrap_or(0).min(total);
                if !self.handler.progress(total as f64, done as f64, 0.0, 0.0) {
                    return Err(Error::new(ABORTED));
                }
            }
            if self.is_unwanted() {
                return Err(Error::new(ABORTED));
            }
            let count = content
                .read(&mut part)
                .map_err(|err| Error::receiving(&err))?;
            if count == 0 {
                return Ok(());
            }
            if !matches!(self.handler.write(&part[..count]), Ok(taken) if taken == count) {
                return Err(Error::with(NOT_TAKEN, "Failure writing output to destination"));
            }
        }
    }
}

/// Reads content that nobody wants, unless making a new connection is quicker.
fn skip(mut body: Body) -> Option<Body> {
    let mut rest = (&mut body).take(PART as u64);
    std::io::copy(&mut rest, &mut std::io::sink()).ok()?;
    Some(body)
}
