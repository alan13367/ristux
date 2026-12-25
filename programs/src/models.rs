//! What the model service and those who use it have in common.

use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
};

use serde_json::{Value, json};

use crate::describe;

/// For programs of any user. The service knows them by their user.
pub const SOCKET: &str = "/run/models/all.sock";
/// For programs in a sandbox, which need a pass.
pub const PASS_SOCKET: &str = "/run/models/pass.sock";
/// For programs that only know addresses of the network.
pub const ADDRESS: &str = "127.0.0.1:4141";
/// Stands for the model that is used when nobody has chosen one.
pub const DEFAULT: &str = "default";

/// The first lines of a request or an answer: the first one, and the fields.
pub struct Lines {
    pub first: String,
    pub fields: Vec<(String, String)>,
}

impl Lines {
    /// Nothing if the other end has no more to say.
    pub fn read(input: &mut impl BufRead) -> io::Result<Option<Self>> {
        const LONGEST: u64 = 64 << 10;
        let mut input = input.take(LONGEST);
        let mut lines: Option<Self> = None;
        loop {
            let mut line = Vec::new();
            input.read_until(b'\n', &mut line)?;
            if line.is_empty() && lines.is_none() {
                return Ok(None);
            }
            if !line.ends_with(b"\n") {
                return Err(io::Error::other(
                    "the head of a message is too long or incomplete",
                ));
            }
            let text = String::from_utf8_lossy(&line).trim_end().to_owned();
            match &mut lines {
                None => {
                    lines = Some(Self {
                        first: text,
                        fields: Vec::new(),
                    });
                }
                Some(_) if text.is_empty() => return Ok(lines),
                Some(lines) => {
                    if let Some((name, value)) = text.split_once(':') {
                        let field = (name.trim().to_ascii_lowercase(), value.trim().to_owned());
                        lines.fields.push(field);
                    }
                }
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        let mut fields = self.fields.iter();
        fields.find(|field| field.0 == name).map(|field| &*field.1)
    }
}

/// Asks the service, and returns the answer with the connection. A pass is valid until that is
/// closed.
pub fn ask(method: &str, path: &str, body: &Value) -> Result<(Value, UnixStream), String> {
    let missing = |err: io::Error| format!("the model service does not answer: {}", describe(&err));
    let broken = |err: io::Error| format!("the model service: {}", describe(&err));
    let mut stream = UnixStream::connect(SOCKET).map_err(missing)?;
    let body = body.to_string();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: models\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).map_err(broken)?;
    stream.write_all(body.as_bytes()).map_err(broken)?;
    let mut input = BufReader::new(stream);
    let lines = Lines::read(&mut input).map_err(broken)?;
    let lines = lines.ok_or("the model service has closed the connection")?;
    let mut text = Vec::new();
    match lines.get("content-length").and_then(|len| len.parse().ok()) {
        Some(len) => (&mut input).take(len).read_to_end(&mut text),
        None => read_chunks(&mut input, &mut text, u64::MAX).map(|()| text.len()),
    }
    .map_err(broken)?;
    let answer: Value = serde_json::from_slice(&text).unwrap_or(json!(null));
    let is_fine = lines.first.split(' ').nth(1) == Some("200");
    if !is_fine {
        let message = answer["error"]["message"].as_str();
        return Err(message.map_or_else(|| lines.first.clone(), str::to_owned));
    }
    Ok((answer, input.into_inner()))
}

/// Reads a body whose parts each say how long they are.
pub fn read_chunks(input: &mut impl BufRead, output: &mut Vec<u8>, most: u64) -> io::Result<()> {
    let wrong = || io::Error::other("a wrong length in a message");
    loop {
        let mut line = String::new();
        input.by_ref().take(1 << 10).read_line(&mut line)?;
        let digits = line.trim().split(';').next().unwrap_or_default();
        let len = u64::from_str_radix(digits, 16).map_err(|_| wrong())?;
        if len > most.saturating_sub(output.len() as u64) {
            return Err(io::Error::other("the message is too long"));
        }
        if input.by_ref().take(len).read_to_end(output)? as u64 != len {
            return Err(wrong());
        }
        // Behind the last one could be more fields, up to an empty line.
        loop {
            line.clear();
            input.by_ref().take(1 << 10).read_line(&mut line)?;
            if len > 0 || line.trim().is_empty() {
                break;
            }
        }
        if len == 0 {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_messages() {
        let text = b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\nA: b: c\r\n\r\n\
                     3\r\nabc\r\na;x\r\n0123456789\r\n0\r\nMore: x\r\n\r\nNEXT";
        let mut input = &text[..];
        let lines = Lines::read(&mut input).unwrap().unwrap();
        assert_eq!(lines.first, "POST /x HTTP/1.1");
        assert_eq!(lines.get("a"), Some("b: c"));
        let mut body = Vec::new();
        read_chunks(&mut input, &mut body, 100).unwrap();
        assert_eq!((&*body, input), (&b"abc0123456789"[..], &b"NEXT"[..]));
        assert!(Lines::read(&mut &b""[..]).unwrap().is_none());
        assert!(Lines::read(&mut &b"GET / HTTP/1.1\r\n"[..]).is_err());
        assert!(read_chunks(&mut &b"5\r\nabcde\r\n0\r\n\r\n"[..], &mut Vec::new(), 4).is_err());
    }
}
