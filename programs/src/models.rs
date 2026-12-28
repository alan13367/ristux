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

/// Asks a model something, with a picture (PNG) if it can see, and returns the text of its answer.
/// The API that its provider speaks makes no difference. Without `thinks`, models that think before
/// they answer are asked not to, which is much faster.
pub fn chat(
    model: Option<&str>,
    system: Option<&str>,
    text: &str,
    picture: Option<&[u8]>,
    thinks: bool,
) -> Result<String, String> {
    let (list, _) = ask("GET", "/v1/models", &json!({}))?;
    let name = model.unwrap_or(DEFAULT);
    let is_it = |model: &&Value| match name {
        DEFAULT => model["is_default"] == json!(true),
        _ => model["id"] == json!(name),
    };
    let mut list = list["data"].as_array().into_iter().flatten();
    let is_anthropic = list.find(is_it).is_some_and(|it| it["api"] == "anthropic");
    let picture = picture.map(ristux_http::base64);
    let content = match (&picture, is_anthropic) {
        (None, _) => json!(text),
        (Some(data), true) => json!([
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}},
            {"type": "text", "text": text},
        ]),
        (Some(data), false) => json!([
            {"type": "text", "text": text},
            {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{data}")}},
        ]),
    };
    let mut messages = vec![json!({"role": "user", "content": content})];
    if is_anthropic {
        /// This API wants to know it.
        const LONGEST: u32 = 8192;
        let mut body = json!({"model": name, "max_tokens": LONGEST, "messages": messages});
        if let Some(system) = system {
            body["system"] = json!(system);
        }
        let (answer, _) = ask("POST", "/v1/messages", &body)?;
        let parts = answer["content"].as_array().into_iter().flatten();
        return Ok(parts.filter_map(|part| part["text"].as_str()).collect());
    }
    if let Some(system) = system {
        messages.insert(0, json!({"role": "system", "content": system}));
    }
    let body = json!({"model": name, "messages": messages});
    let mut quick = body.clone();
    if !thinks {
        // The names of nibble, and of llama.cpp, vLLM, and others.
        quick["enable_thinking"] = json!(false);
        quick["chat_template_kwargs"] = json!({"enable_thinking": false});
    }
    let answer = ask("POST", "/v1/chat/completions", &quick);
    // Some providers refuse what they do not know.
    let is_refused = |error: &str| error.contains("thinking") || error.contains("chat_template");
    let (answer, _) = match answer {
        Err(error) if !thinks && is_refused(&error) => ask("POST", "/v1/chat/completions", &body)?,
        answer => answer?,
    };
    let content = answer["choices"][0]["message"]["content"].as_str();
    Ok(content.unwrap_or_default().to_owned())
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
