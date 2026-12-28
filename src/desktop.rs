//! Framed GUI ↔ worker pipes. Only these records can cross into the encrypted
//! desktop lanes. Terminal bytes, logs and local file paths never use this port.
#[cfg(feature = "gui")]
use std::io::{self, Read, Write};

pub const STATE: u8 = 12;
pub const OFFER: u8 = 13;
pub const CREDIT: u8 = 14;
pub const DATA: u8 = 15;
pub const FINISH: u8 = 16;
pub const SAVED: u8 = 17;
pub const CANCEL: u8 = 18;

pub const FILE: u8 = 0;
pub const TEXT: u8 = 1;
pub const PNG: u8 = 2;
pub const CHUNK: usize = 4096;
pub const WINDOW: usize = 256 * 1024;
#[cfg(feature = "gui")]
const MAX: usize = CHUNK + 9;

pub fn id(frame: &[u8]) -> u64 {
    u64::from_be_bytes(frame[1..9].try_into().unwrap())
}
#[cfg(any(feature = "gui", test))]
pub fn frame(kind: u8, id: u64, body: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(9 + body.len());
    data.push(kind);
    data.extend(id.to_be_bytes());
    data.extend_from_slice(body);
    data
}
pub fn valid(data: &[u8]) -> bool {
    if data.len() < 9 || id(data) == 0 {
        return false;
    }
    let p = &data[9..];
    match data[0] {
        STATE => matches!(p, [0 | 1]),
        OFFER if p.len() >= 9 => match p[8] {
            FILE => (10..=264).contains(&p.len()),
            TEXT | PNG => p.len() == 17,
            _ => false,
        },
        CREDIT => {
            p.len() == 4 && (1..=WINDOW as u32).contains(&u32::from_be_bytes(p.try_into().unwrap()))
        }
        DATA => (1..=CHUNK).contains(&p.len()),
        FINISH => p.len() == 32,
        SAVED => p.is_empty(),
        CANCEL => matches!(p, [1..=6]),
        _ => false,
    }
}

#[cfg(feature = "gui")]
pub fn read(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0; 2];
    input.read_exact(&mut len)?;
    let n = u16::from_be_bytes(len) as usize;
    if !(9..=MAX).contains(&n) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; n];
    input.read_exact(&mut data)?;
    if !valid(&data) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(data)
}
#[cfg(feature = "gui")]
pub fn write(output: &mut impl Write, data: &[u8]) -> io::Result<()> {
    if !valid(data) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    output.write_all(&(data.len() as u16).to_be_bytes())?;
    output.write_all(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_requires_an_epoch_and_one_boolean() {
        assert!(valid(&frame(STATE, 1, &[0])));
        assert!(valid(&frame(STATE, 2, &[1])));
        assert!(!valid(&frame(STATE, 0, &[1])));
        assert!(!valid(&frame(STATE, 1, &[])));
        assert!(!valid(&frame(STATE, 1, &[2])));
        assert!(!valid(&frame(STATE, 1, &[0, 1])));
    }
}
