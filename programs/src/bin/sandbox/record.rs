//! Writes down what the programs in a sandbox do, with a JSON object on each line.

use std::{
    collections::HashSet,
    fs::File,
    io::{self, BufWriter, Read, Write},
    path::Path,
    thread::{self, JoinHandle},
};

use ristux_programs::{
    changes::Kind,
    sandbox::{Entry, Event, Sandbox},
};

use super::layers::Layer;

/// Writes a record until all programs have ended.
pub struct Recorder(JoinHandle<io::Result<BufWriter<File>>>);

impl Recorder {
    pub fn start(sandbox: &Sandbox, output: File) -> io::Result<Self> {
        let input = sandbox.record()?;
        let output = BufWriter::new(output);
        Ok(Self(thread::spawn(move || copy(input, output))))
    }

    /// Waits for the last entries, and adds what is different in a layer.
    pub fn finish(self, layer: Option<&Layer>) -> Result<(), String> {
        let failed = |err: io::Error| format!("the record: {}", ristux_programs::describe(&err));
        let output = self.0.join().map_err(|_| "the record is incomplete")?;
        let mut output = output.map_err(failed)?;
        for part in layer.iter().flat_map(|layer| &layer.parts) {
            for change in part.changes()? {
                let kind = match change.kind {
                    Kind::Added => "added",
                    Kind::Modified => "modified",
                    Kind::Deleted => "deleted",
                    Kind::Moved => "moved",
                };
                let place = |path: &Path| text(&path_bytes(&part.real.join(path)));
                let path = place(&change.path);
                let from = match change.kind {
                    Kind::Moved => format!(r#","from":{}"#, place(&change.old)),
                    _ => String::new(),
                };
                writeln!(
                    output,
                    r#"{{"event":"change","kind":"{kind}","path":{path}{from}}}"#
                )
                .map_err(failed)?;
            }
        }
        output.flush().map_err(failed)
    }
}

fn path_bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_encoded_bytes().to_vec()
}

fn copy(mut input: File, mut output: BufWriter<File>) -> io::Result<BufWriter<File>> {
    let mut buffer = vec![0; 65536];
    // Copies of a program that never became another one are only part of it.
    let mut started = HashSet::new();
    loop {
        let len = input.read(&mut buffer)?;
        if len == 0 {
            return Ok(output);
        }
        for entry in Entry::all(&buffer[..len]) {
            match entry.event {
                Event::Start { .. } => {
                    started.insert(entry.pid);
                }
                Event::End { .. } if !started.remove(&entry.pid) => continue,
                _ => {}
            }
            writeln!(output, "{}", line(&entry))?;
        }
        // Somebody may follow it while the programs run.
        output.flush()?;
    }
}

fn line(entry: &Entry) -> String {
    let seconds = entry.time / 1_000_000_000;
    let millis = entry.time / 1_000_000 % 1000;
    let pid = entry.pid;
    let start = format!(r#"{{"time":{seconds}.{millis:03},"event""#);
    match &entry.event {
        Event::Start {
            parent,
            program,
            args,
        } => {
            let args: Vec<_> = args.iter().map(|arg| text(arg)).collect();
            let (program, args) = (text(program), args.join(","));
            format!(
                r#"{start}:"start","pid":{pid},"parent":{parent},"program":{program},"args":[{args}]}}"#
            )
        }
        Event::End { status } => match status & 0x7f {
            0 => format!(r#"{start}:"end","pid":{pid},"status":{}}}"#, status >> 8),
            signal => format!(r#"{start}:"end","pid":{pid},"signal":{signal}}}"#),
        },
        Event::Connection {
            protocol,
            is_refused,
            address,
        } => {
            let (protocol, address) = (text(protocol.as_bytes()), text(address));
            format!(
                r#"{start}:"connection","pid":{pid},"protocol":{protocol},"address":{address},"refused":{is_refused}}}"#
            )
        }
        Event::Lost { count } => format!(r#"{start}:"lost","count":{count}}}"#),
    }
}

/// A string in JSON.
fn text(bytes: &[u8]) -> String {
    let mut found = String::from('"');
    for char in String::from_utf8_lossy(bytes).chars() {
        match char {
            '"' | '\\' => found.extend(['\\', char]),
            '\n' => found += "\\n",
            '\t' => found += "\\t",
            char if char.is_control() => found += &format!("\\u{:04x}", char as u32),
            char => found.push(char),
        }
    }
    found.push('"');
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: u32, pid: u32, value: u32, data: &[u8]) -> Vec<u8> {
        let mut entry = 1_500_000_000_u64.to_le_bytes().to_vec();
        for word in [kind, pid, value, data.len() as u32] {
            entry.extend(word.to_le_bytes());
        }
        entry.extend(data);
        entry.resize(entry.len().next_multiple_of(8), 0);
        entry
    }

    #[test]
    fn lines() {
        let mut data = entry(1, 7, 3, b"/bin/echo\0echo\0a \"b\"\n");
        data.extend(entry(2, 7, 0x100, b""));
        data.extend(entry(2, 8, 9, b""));
        data.extend(entry(3, 7, 6 | 1 << 16, b"1.2.3.4:80"));
        data.extend(entry(4, 0, 5, b""));
        data.extend(entry(99, 0, 5, b"unknown"));
        let lines: Vec<_> = Entry::all(&data).map(|entry| line(&entry)).collect();
        let expected = [
            r#"{"time":1.500,"event":"start","pid":7,"parent":3,"program":"/bin/echo","args":["echo","a \"b\"\n"]}"#,
            r#"{"time":1.500,"event":"end","pid":7,"status":1}"#,
            r#"{"time":1.500,"event":"end","pid":8,"signal":9}"#,
            r#"{"time":1.500,"event":"connection","pid":7,"protocol":"tcp","address":"1.2.3.4:80","refused":true}"#,
            r#"{"time":1.500,"event":"lost","count":5}"#,
        ];
        assert_eq!(lines, expected);
    }
}
