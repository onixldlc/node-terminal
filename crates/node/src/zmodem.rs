//! The sending half of ZMODEM: as much as it takes to hand a file to `rz`
//! (lrzsz) on the far side of an interactive ssh session.
//!
//! This module only encodes frames and picks the receiver's answers out of
//! the terminal output; `upload.rs` drives the conversation.

pub const ZRINIT: u8 = 1;
pub const ZACK: u8 = 3;
pub const ZFILE: u8 = 4;
pub const ZSKIP: u8 = 5;
pub const ZNAK: u8 = 6;
pub const ZABORT: u8 = 7;
pub const ZFIN: u8 = 8;
pub const ZRPOS: u8 = 9;
pub const ZDATA: u8 = 10;
pub const ZEOF: u8 = 11;
pub const ZFERR: u8 = 12;
pub const ZCAN: u8 = 16;

/// Subpacket terminators.
pub const ZCRCE: u8 = b'h'; // frame ends, a header follows, no answer
pub const ZCRCG: u8 = b'i'; // frame goes on, no answer
pub const ZCRCQ: u8 = b'j'; // frame goes on, receiver answers ZACK
pub const ZCRCW: u8 = b'k'; // frame ends, receiver answers ZACK

/// ZFILE conversion option: binary, no newline conversion.
pub const ZCBIN: u8 = 1;
/// ZRINIT capabilities: the receiver checks 32-bit CRCs; it wants every
/// control character escaped.
const CANFC32: u8 = 0x20;
const ESCCTL: u8 = 0x40;

const ZPAD: u8 = b'*';
const ZDLE: u8 = 0x18;
const ZBIN: u8 = b'A';
const ZHEX: u8 = b'B';
const ZBIN32: u8 = b'C';
const XON: u8 = 0x11;
const CAN: u8 = 0x18;

/// What `sz` sends to abort: ten CANs, then backspaces to erase them in
/// case a shell rather than `rz` reads them.
pub const ABORT: &[u8] = b"\x18\x18\x18\x18\x18\x18\x18\x18\x18\x18\x08\x08\x08\x08\x08\x08\x08\x08\x08\x08";

// ---- CRCs ----------------------------------------------------------------

const CRC16_TABLE: [u16; 256] = {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

const CRC32_TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// CRC-16/XMODEM, as ZMODEM uses it.
fn crc16(parts: &[&[u8]]) -> u16 {
    let mut crc = 0u16;
    for part in parts {
        for &b in *part {
            crc = (crc << 8) ^ CRC16_TABLE[usize::from((crc >> 8) as u8 ^ b)];
        }
    }
    crc
}

/// The usual CRC-32 (IEEE).
fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for part in parts {
        for &b in *part {
            crc = CRC32_TABLE[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
        }
    }
    !crc
}

// ---- encoding --------------------------------------------------------------

/// How frames are encoded for a particular receiver.
#[derive(Clone, Copy, Debug)]
pub struct Encoding {
    pub crc32: bool,
    /// Escape every control character, not just the necessary ones.
    pub all_controls: bool,
}

impl Encoding {
    pub fn for_receiver(zrinit: [u8; 4]) -> Encoding {
        Encoding { crc32: zrinit[3] & CANFC32 != 0, all_controls: zrinit[3] & ESCCTL != 0 }
    }
}

/// Bytes that are always escaped: ZDLE and the flow-control characters
/// ZMODEM requires, plus CR and LF. Over ssh a raw newline followed by `~`
/// would be read as an ssh escape sequence (`~.` disconnects).
const fn must_escape() -> [bool; 256] {
    let mut t = [false; 256];
    let list = [ZDLE, 0x10, 0x90, 0x11, 0x91, 0x13, 0x93, b'\r', b'\n', 0x8d, 0x8a];
    let mut i = 0;
    while i < list.len() {
        t[list[i] as usize] = true;
        i += 1;
    }
    t
}
const MUST_ESCAPE: [bool; 256] = must_escape();

/// Appends `b`, escaped if needed.
fn put(out: &mut Vec<u8>, b: u8, enc: Encoding) {
    if MUST_ESCAPE[usize::from(b)] || (enc.all_controls && b & 0x60 == 0) {
        out.push(ZDLE);
        out.push(b ^ 0x40);
    } else {
        out.push(b);
    }
}

/// A position as header bytes (ZMODEM positions are 32-bit little-endian).
pub fn pos_hdr(pos: u64) -> [u8; 4] {
    (pos as u32).to_le_bytes()
}

pub fn hdr_pos(hdr: [u8; 4]) -> u64 {
    u64::from(u32::from_le_bytes(hdr))
}

/// A hex header, the kind receivers send and senders use for ZFIN.
pub fn hex_header(kind: u8, hdr: [u8; 4]) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let body = [kind, hdr[0], hdr[1], hdr[2], hdr[3]];
    let crc = crc16(&[&body]).to_be_bytes();
    let mut out = vec![ZPAD, ZPAD, ZDLE, ZHEX];
    for b in body.iter().chain(&crc) {
        out.push(HEX[usize::from(b >> 4)]);
        out.push(HEX[usize::from(b & 15)]);
    }
    out.extend_from_slice(b"\r\x8a");
    if kind != ZFIN && kind != ZACK {
        out.push(XON);
    }
    out
}

/// A binary header, used for ZFILE, ZDATA and ZEOF.
pub fn bin_header(out: &mut Vec<u8>, kind: u8, hdr: [u8; 4], enc: Encoding) {
    let body = [kind, hdr[0], hdr[1], hdr[2], hdr[3]];
    out.extend_from_slice(&[ZPAD, ZDLE, if enc.crc32 { ZBIN32 } else { ZBIN }]);
    for &b in &body {
        put(out, b, enc);
    }
    if enc.crc32 {
        for b in crc32(&[&body]).to_le_bytes() {
            put(out, b, enc);
        }
    } else {
        for b in crc16(&[&body]).to_be_bytes() {
            put(out, b, enc);
        }
    }
}

/// A data subpacket ending in `end` (one of the ZCRC* terminators).
pub fn subpacket(out: &mut Vec<u8>, data: &[u8], end: u8, enc: Encoding) {
    out.reserve(data.len() + data.len() / 16 + 16);
    for &b in data {
        put(out, b, enc);
    }
    out.push(ZDLE);
    out.push(end);
    if enc.crc32 {
        for b in crc32(&[data, &[end]]).to_le_bytes() {
            put(out, b, enc);
        }
    } else {
        for b in crc16(&[data, &[end]]).to_be_bytes() {
            put(out, b, enc);
        }
    }
    if end == ZCRCW {
        out.push(XON);
    }
}

// ---- decoding the receiver's answers ---------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub enum Item {
    /// Output that is not part of the protocol (shell echo, messages).
    Text(Vec<u8>),
    Header(u8, [u8; 4]),
    /// The other side sent a run of CANs: it gave up.
    Cancelled,
}

/// Picks hex headers out of a byte stream. Receivers only ever send hex
/// headers, which keeps this simple.
#[derive(Default)]
pub struct Reader {
    buf: Vec<u8>,
    cans: usize,
    cancelled: bool,
    /// A header ended; drop the CR/LF/XON that follow it, even if they only
    /// arrive with the next read.
    trailer: bool,
}

impl Reader {
    pub fn push(&mut self, data: &[u8]) {
        for &b in data {
            if b == CAN {
                self.cans += 1;
                if self.cans >= 5 {
                    self.cancelled = true;
                }
            } else {
                self.cans = 0;
            }
        }
        self.buf.extend_from_slice(data);
    }

    pub fn next(&mut self) -> Option<Item> {
        if self.trailer {
            let n = self.buf.iter().take_while(|&&b| matches!(b, b'\r' | b'\n' | 0x8a | XON)).count();
            self.buf.drain(..n);
            if !self.buf.is_empty() {
                self.trailer = false;
            }
        }
        if self.buf.is_empty() {
            return None;
        }
        if self.cancelled {
            self.cancelled = false;
            self.buf.clear();
            return Some(Item::Cancelled);
        }
        let Some(start) = self.buf.iter().position(|&b| b == ZPAD) else {
            return Some(Item::Text(std::mem::take(&mut self.buf)));
        };
        if start > 0 {
            return Some(Item::Text(self.buf.drain(..start).collect()));
        }
        // buf starts with '*': "*" "*"? ZDLE 'B' + 14 hex digits.
        let pads = self.buf.iter().take_while(|&&b| b == ZPAD).count();
        let rest = &self.buf[pads..];
        let need = 2 + 14;
        if rest.len() < need {
            // Possibly a header still on its way; give it a moment, but
            // don't hold on to plain text forever.
            if (rest.len() < 2 || (rest[0] == ZDLE && rest[1] == ZHEX)) && self.buf.len() < 64 {
                return None;
            }
            return Some(Item::Text(self.buf.drain(..pads).collect()));
        }
        if rest[0] != ZDLE || rest[1] != ZHEX {
            return Some(Item::Text(self.buf.drain(..pads).collect()));
        }
        let parsed = parse_hex(&rest[2..need]);
        match parsed {
            Some((kind, hdr)) => {
                self.buf.drain(..pads + need);
                self.trailer = true;
                Some(Item::Header(kind, hdr))
            }
            None => Some(Item::Text(self.buf.drain(..pads).collect())),
        }
    }

    /// Whatever is left, as text.
    pub fn rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }
}

fn parse_hex(digits: &[u8]) -> Option<(u8, [u8; 4])> {
    fn nib(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    let mut bytes = [0u8; 7];
    for (i, pair) in digits.chunks(2).enumerate() {
        bytes[i] = nib(pair[0])? << 4 | nib(pair[1])?;
    }
    let body = &bytes[..5];
    if crc16(&[body]).to_be_bytes() != [bytes[5], bytes[6]] {
        return None;
    }
    Some((bytes[0], [bytes[1], bytes[2], bytes[3], bytes[4]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_check_values() {
        assert_eq!(crc16(&[b"123456789"]), 0x31C3);
        assert_eq!(crc32(&[b"123456789"]), 0xCBF4_3926);
        assert_eq!(crc32(&[b"1234", b"56789"]), 0xCBF4_3926);
    }

    #[test]
    fn hex_headers_match_lrzsz() {
        // What `rz` prints on start, and `sz`'s ZRQINIT.
        assert_eq!(hex_header(ZRINIT, [0, 0, 0, 0x23]), b"**\x18B0100000023be50\r\x8a\x11");
        assert_eq!(hex_header(0, [0; 4]), b"**\x18B00000000000000\r\x8a\x11");
    }

    #[test]
    fn reader_splits_text_and_headers() {
        let mut r = Reader::default();
        r.push(b"rz waiting to receive.**\x18B0100000023be50\r");
        assert_eq!(r.next(), Some(Item::Text(b"rz waiting to receive.".to_vec())));
        assert_eq!(r.next(), Some(Item::Header(ZRINIT, [0, 0, 0, 0x23])));
        assert_eq!(r.next(), None);
        // The rest of the trailer arrives later and is dropped.
        r.push(b"\x8a\x11$ ");
        assert_eq!(r.next(), Some(Item::Text(b"$ ".to_vec())));
        // A header split across reads.
        r.push(b"**\x18B09");
        assert_eq!(r.next(), None);
        let mut h = hex_header(ZRPOS, pos_hdr(1234));
        h.drain(..6);
        r.push(&h);
        assert_eq!(r.next(), Some(Item::Header(ZRPOS, pos_hdr(1234))));
        // Bad CRC: just text.
        r.push(b"**\x18B0100000023be51\r\n");
        assert!(matches!(r.next(), Some(Item::Text(_))));
        while r.next().is_some() {}
        r.push(b"abc\x18\x18\x18");
        r.push(b"\x18\x18\x08\x08");
        assert_eq!(r.next(), Some(Item::Cancelled));
        assert_eq!(r.next(), None);
    }

    #[test]
    fn escaping_round_trips() {
        let data: Vec<u8> = (0..=255u8).collect();
        for all_controls in [false, true] {
            let enc = Encoding { crc32: true, all_controls };
            let mut out = Vec::new();
            subpacket(&mut out, &data, ZCRCG, enc);
            for (i, &b) in out.iter().enumerate() {
                let bad = if all_controls { b & 0x60 == 0 && b != ZDLE } else { MUST_ESCAPE[usize::from(b)] && b != ZDLE };
                assert!(!bad, "raw byte {b:#x} at {i}");
            }
            assert_eq!(decode(&out), data);
        }
    }

    fn decode(out: &[u8]) -> Vec<u8> {
        // Every ZDLE is followed by something the receiver understands.
        let mut i = 0;
        let mut decoded = Vec::new();
        while i < out.len() {
            if out[i] == ZDLE {
                let c = out[i + 1];
                if (b'h'..=b'k').contains(&c) {
                    break;
                }
                assert_eq!(c & 0x60, 0x40);
                decoded.push(c ^ 0x40);
                i += 2;
            } else {
                decoded.push(out[i]);
                i += 1;
            }
        }
        decoded
    }
}
