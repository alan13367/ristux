#[cfg(not(target_os = "ristux"))]
pub use flate2::{Decompress, Status};
pub use flate2::FlushDecompress;

#[cfg(target_os = "ristux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    BufError,
    StreamEnd,
}

#[cfg(target_os = "ristux")]
#[derive(Debug, thiserror::Error)]
pub enum DecompressError {
    #[error("invalid zlib header")]
    InvalidHeader,
    #[error("Ristux's bootstrap decoder only supports stored deflate blocks")]
    UnsupportedBlockType,
    #[error("invalid stored deflate block length")]
    InvalidStoredLength,
}

#[cfg(target_os = "ristux")]
#[derive(Debug, Clone, Copy)]
enum Phase {
    ZlibHeader { bytes: [u8; 2], used: usize },
    BlockHeader,
    StoredLength { bytes: [u8; 4], used: usize },
    StoredData { remaining: usize },
    Adler32 { remaining: usize },
    Done,
}

#[cfg(target_os = "ristux")]
pub struct Decompress {
    phase: Phase,
    final_block: bool,
    total_in: u64,
    total_out: u64,
}

#[cfg(target_os = "ristux")]
impl Decompress {
    pub fn new(zlib_header: bool) -> Self {
        Self {
            phase: if zlib_header {
                Phase::ZlibHeader {
                    bytes: [0; 2],
                    used: 0,
                }
            } else {
                Phase::BlockHeader
            },
            final_block: false,
            total_in: 0,
            total_out: 0,
        }
    }

    pub fn reset(&mut self, zlib_header: bool) {
        *self = Self::new(zlib_header);
    }

    pub fn total_in(&self) -> u64 {
        self.total_in
    }

    pub fn total_out(&self) -> u64 {
        self.total_out
    }

    pub fn decompress(
        &mut self,
        mut input: &[u8],
        mut output: &mut [u8],
        _flush: FlushDecompress,
    ) -> Result<Status, DecompressError> {
        let before_in = self.total_in;
        let before_out = self.total_out;

        loop {
            match self.phase {
                Phase::ZlibHeader {
                    mut bytes,
                    mut used,
                } => {
                    while used < bytes.len() && !input.is_empty() {
                        bytes[used] = input[0];
                        input = &input[1..];
                        used += 1;
                        self.total_in += 1;
                    }
                    if used < bytes.len() {
                        self.phase = Phase::ZlibHeader { bytes, used };
                        break;
                    }
                    let header = u16::from(bytes[0]) * 256 + u16::from(bytes[1]);
                    if bytes[0] & 0x0f != 8 || header % 31 != 0 || bytes[1] & 0x20 != 0 {
                        return Err(DecompressError::InvalidHeader);
                    }
                    self.phase = Phase::BlockHeader;
                }
                Phase::BlockHeader => {
                    let Some((&header, rest)) = input.split_first() else {
                        break;
                    };
                    input = rest;
                    self.total_in += 1;
                    self.final_block = header & 1 != 0;
                    if (header >> 1) & 0x03 != 0 {
                        return Err(DecompressError::UnsupportedBlockType);
                    }
                    self.phase = Phase::StoredLength {
                        bytes: [0; 4],
                        used: 0,
                    };
                }
                Phase::StoredLength {
                    mut bytes,
                    mut used,
                } => {
                    while used < bytes.len() && !input.is_empty() {
                        bytes[used] = input[0];
                        input = &input[1..];
                        used += 1;
                        self.total_in += 1;
                    }
                    if used < bytes.len() {
                        self.phase = Phase::StoredLength { bytes, used };
                        break;
                    }
                    let len = u16::from_le_bytes([bytes[0], bytes[1]]);
                    let inverse = u16::from_le_bytes([bytes[2], bytes[3]]);
                    if len != !inverse {
                        return Err(DecompressError::InvalidStoredLength);
                    }
                    self.phase = Phase::StoredData {
                        remaining: usize::from(len),
                    };
                }
                Phase::StoredData { mut remaining } => {
                    if remaining == 0 {
                        self.phase = if self.final_block {
                            Phase::Adler32 { remaining: 4 }
                        } else {
                            Phase::BlockHeader
                        };
                        continue;
                    }
                    if input.is_empty() || output.is_empty() {
                        self.phase = Phase::StoredData { remaining };
                        break;
                    }
                    let count = remaining.min(input.len()).min(output.len());
                    output[..count].copy_from_slice(&input[..count]);
                    input = &input[count..];
                    output = &mut output[count..];
                    remaining -= count;
                    self.total_in += count as u64;
                    self.total_out += count as u64;
                    self.phase = Phase::StoredData { remaining };
                }
                Phase::Adler32 { mut remaining } => {
                    let count = remaining.min(input.len());
                    input = &input[count..];
                    remaining -= count;
                    self.total_in += count as u64;
                    if remaining == 0 {
                        self.phase = Phase::Done;
                    } else {
                        self.phase = Phase::Adler32 { remaining };
                        break;
                    }
                }
                Phase::Done => return Ok(Status::StreamEnd),
            }
        }

        if matches!(self.phase, Phase::Done) {
            Ok(Status::StreamEnd)
        } else if self.total_in == before_in && self.total_out == before_out {
            Ok(Status::BufError)
        } else {
            Ok(Status::Ok)
        }
    }
}

pub mod inflate {
    #[derive(Debug, thiserror::Error)]
    #[allow(missing_docs)]
    pub enum Error {
        #[error("Could not write all bytes when decompressing content")]
        WriteInflated(#[from] std::io::Error),
        #[cfg(not(target_os = "ristux"))]
        #[error("Could not decode zip stream, status was '{0:?}'")]
        Inflate(#[from] flate2::DecompressError),
        #[cfg(target_os = "ristux")]
        #[error("Could not decode stored zip stream: {0}")]
        Inflate(#[from] super::DecompressError),
        #[error("The zlib status indicated an error, status was '{0:?}'")]
        Status(super::Status),
    }
}

pub struct Inflate {
    pub state: Decompress,
}

impl Default for Inflate {
    fn default() -> Self {
        Inflate {
            state: Decompress::new(true),
        }
    }
}

impl Inflate {
    pub fn once(&mut self, input: &[u8], out: &mut [u8]) -> Result<(Status, usize, usize), inflate::Error> {
        let before_in = self.state.total_in();
        let before_out = self.state.total_out();
        let status = self.state.decompress(input, out, FlushDecompress::None)?;
        Ok((
            status,
            (self.state.total_in() - before_in) as usize,
            (self.state.total_out() - before_out) as usize,
        ))
    }

    pub fn reset(&mut self) {
        self.state.reset(true);
    }
}

pub mod stream;
