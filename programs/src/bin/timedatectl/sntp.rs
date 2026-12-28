//! Asks a server for the time, with the simple form of NTP (RFC 4330 and RFC 5905).

use std::{
    io::{self, Read},
    net::{SocketAddr, UdpSocket},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const PORT: u16 = 123;
const SIZE: usize = 48;
const PATIENCE: Duration = Duration::from_secs(4);
/// From 1900, where NTP begins, to 1970.
const OFFSET: i64 = 2_208_988_800;
const SECOND: i64 = 1_000_000_000;
/// The numbers of NTP begin anew in 2036. Smaller ones than this are from then, because it is the
/// time when this program was written.
const FIRST: u32 = 3_976_214_400;
/// A server that is further from a real clock is of no use.
const FURTHEST: i64 = 5 * SECOND;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// How far this clock is behind that of the server, in nanoseconds.
    pub offset: i64,
    /// How long the question and the answer were on their way.
    pub delay: i64,
    /// By how much all of this can be wrong.
    pub error: i64,
    pub stratum: u8,
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_nanos() as i64)
}

/// Nanoseconds since 1970.
fn time(bytes: &[u8]) -> i64 {
    let part =
        |at: usize| u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let seconds = i64::from(part(0)) + if part(0) < FIRST { 1 << 32 } else { 0 };
    (seconds - OFFSET) * SECOND + (i64::from(part(4)) * SECOND >> 32)
}

/// A short time, such as the distance to a real clock.
fn duration(bytes: &[u8]) -> i64 {
    let value = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    i64::from(value) * SECOND >> 16
}

/// Reads an answer. `sent` and `received` are times of this clock.
fn read(answer: &[u8], secret: &[u8; 8], sent: i64, received: i64) -> Result<Sample, &'static str> {
    if answer.len() < SIZE || answer[0] & 7 != 4 {
        return Err("this is no answer of a time server");
    }
    // Only the server has seen the secret, or somebody on the way.
    if &answer[24..32] != secret {
        return Err("the answer is for another question");
    }
    let stratum = answer[1];
    if stratum == 0 {
        return Err("the server wants no questions now");
    }
    if stratum > 15 || answer[0] >> 6 == 3 {
        return Err("the server does not know the time itself");
    }
    let (arrived, left) = (time(&answer[32..40]), time(&answer[40..48]));
    let delay = (received - sent) - (left - arrived);
    if left < arrived || delay < 0 {
        return Err("the times in the answer make no sense");
    }
    let distance = duration(&answer[4..8]) / 2 + duration(&answer[8..12]);
    if distance > FURTHEST {
        return Err("the server is too far from a real clock");
    }
    Ok(Sample {
        offset: (arrived - sent) / 2 + (left - received) / 2,
        delay,
        error: distance + delay / 2,
        stratum,
    })
}

pub fn ask(server: SocketAddr) -> Result<Sample, String> {
    let failed = |err: io::Error| ristux_programs::describe(&err);
    let any = if server.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(any).map_err(failed)?;
    socket.connect(server).map_err(failed)?;
    let mut secret = [0; 8];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut secret))
        .map_err(failed)?;
    let mut question = [0; SIZE];
    // Version 4, from a client. Its time is nobody's business, so this has the secret instead.
    question[0] = 4 << 3 | 3;
    question[40..].copy_from_slice(&secret);
    let (sent, start) = (now(), Instant::now());
    socket.send(&question).map_err(failed)?;
    loop {
        let left = PATIENCE.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Err("no answer".into());
        }
        socket.set_read_timeout(Some(left)).map_err(failed)?;
        let mut answer = [0; 512];
        let len = match socket.recv(&mut answer) {
            Ok(len) => len,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(err) => return Err(failed(err)),
        };
        // The clock can be set meanwhile, but this one goes on.
        let received = sent + start.elapsed().as_nanos() as i64;
        match read(&answer[..len], &secret, sent, received) {
            // Somebody else could send wrong ones to make this one give up.
            Err("the answer is for another question") => {}
            result => return result.map_err(str::to_owned),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    /// The end of 2026.
    const START: i64 = 1_798_225_524;

    fn stamp(nanos: i64) -> [u8; 8] {
        let seconds = (nanos.div_euclid(SECOND) + OFFSET) as u32;
        let part = ((nanos.rem_euclid(SECOND) as i128) << 32) / i128::from(SECOND);
        [seconds.to_be_bytes(), (part as u32).to_be_bytes()]
            .concat()
            .try_into()
            .unwrap()
    }

    fn answer(arrived: i64, left: i64) -> [u8; SIZE] {
        let mut answer = [0; SIZE];
        answer[0] = 4 << 3 | 4;
        answer[1] = 2;
        answer[24..32].copy_from_slice(&SECRET);
        answer[32..40].copy_from_slice(&stamp(arrived));
        answer[40..48].copy_from_slice(&stamp(left));
        answer
    }

    #[test]
    fn offsets() {
        let start = START * SECOND;
        // An hour behind, with 20 ms on the way there, 10 ms at the server, and 20 ms back.
        let hour = 3600 * SECOND;
        let milli = SECOND / 1000;
        let answer = answer(start + hour + 20 * milli, start + hour + 30 * milli);
        let sample = read(&answer, &SECRET, start, start + 50 * milli).unwrap();
        assert!((sample.offset - hour).abs() < 10, "{sample:?}");
        assert!((sample.delay - 40 * milli).abs() < 10 && sample.stratum == 2);
        // After the numbers have begun anew.
        assert!((time(&stamp(2_100_000_000 * SECOND)) - 2_100_000_000 * SECOND).abs() < 10);
    }

    #[test]
    fn refused() {
        let start = START * SECOND;
        let right = answer(start, start);
        assert!(read(&right, &SECRET, start, start).is_ok());
        assert!(read(&right[..47], &SECRET, start, start).is_err());
        for (at, value) in [(0, 0xe4), (0, 0x23), (1, 0), (1, 16), (24, 9), (4, 1)] {
            let mut wrong = right;
            wrong[at] = value;
            assert!(read(&wrong, &SECRET, start, start).is_err(), "{at} {value}");
        }
        assert!(read(&answer(start, start - SECOND), &SECRET, start, start).is_err());
        assert!(read(&answer(start, start + SECOND), &SECRET, start, start + 5).is_err());
    }
}
