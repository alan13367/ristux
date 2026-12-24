//! Writes the certificates of the authorities that Mozilla trusts, as a file for programs
//! such as `curl`. Runs when the images are built.

use std::io::{self, Write};

fn main() -> io::Result<()> {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = io::stdout().lock();
    for certificate in webpki_root_certs::TLS_SERVER_ROOT_CERTS {
        writeln!(out, "-----BEGIN CERTIFICATE-----")?;
        // 48 bytes make a line of 64 characters.
        for line in certificate.chunks(48) {
            for chunk in line.chunks(3) {
                let at = |index: usize| u32::from(chunk.get(index).copied().unwrap_or(0));
                let bits = at(0) << 16 | at(1) << 8 | at(2);
                for digit in 0..4 {
                    let is_there = digit <= chunk.len();
                    let byte = DIGITS[(bits >> (18 - 6 * digit) & 63) as usize];
                    out.write_all(&[if is_there { byte } else { b'=' }])?;
                }
            }
            writeln!(out)?;
        }
        writeln!(out, "-----END CERTIFICATE-----")?;
    }
    Ok(())
}
