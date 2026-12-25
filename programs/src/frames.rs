//! Messages between a program and its service: a letter that says what it is, the length, and the
//! data.

use std::io::{self, Read, Write};

/// Longer ones are a mistake.
const LONGEST: u32 = 64 << 20;

pub fn send(output: &mut impl Write, kind: u8, data: &[u8]) -> io::Result<()> {
    let mut message = Vec::with_capacity(data.len() + 5);
    message.push(kind);
    message.extend((data.len() as u32).to_le_bytes());
    message.extend(data);
    output.write_all(&message)
}

pub fn receive(input: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 5];
    input.read_exact(&mut head)?;
    let [kind, len @ ..] = head;
    let len = u32::from_le_bytes(len);
    if len > LONGEST {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = Vec::new();
    if input.take(len.into()).read_to_end(&mut data)? != len as usize {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok((kind, data))
}

/// Takes the first message out of what has arrived so far, if it is complete.
pub fn take(bytes: &mut Vec<u8>) -> io::Result<Option<(u8, Vec<u8>)>> {
    let Some([kind, len @ ..]) = bytes.first_chunk::<5>().copied() else {
        return Ok(None);
    };
    let len = u32::from_le_bytes(len);
    if len > LONGEST {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let end = 5 + len as usize;
    if bytes.len() < end {
        return Ok(None);
    }
    let data = bytes[5..end].to_vec();
    bytes.drain(..end);
    Ok(Some((kind, data)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_arrive() {
        let mut bytes = Vec::new();
        send(&mut bytes, b'o', b"text").unwrap();
        send(&mut bytes, b'x', &[3]).unwrap();
        let mut input = &bytes[..];
        assert_eq!(receive(&mut input).unwrap(), (b'o', b"text".to_vec()));
        assert_eq!(receive(&mut input).unwrap(), (b'x', vec![3]));
        assert!(receive(&mut input).is_err());
        assert!(receive(&mut &bytes[..7]).is_err());

        let mut part = bytes[..7].to_vec();
        assert!(take(&mut part).unwrap().is_none());
        assert_eq!(take(&mut bytes).unwrap(), Some((b'o', b"text".to_vec())));
        assert_eq!(take(&mut bytes).unwrap(), Some((b'x', vec![3])));
        assert!(take(&mut bytes).unwrap().is_none());
        assert!(take(&mut vec![b'o', 255, 255, 255, 255]).is_err());
    }
}
