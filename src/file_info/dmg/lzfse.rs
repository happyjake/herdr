//! LZFSE, and the LZVN blocks inside it. The format has no specification but
//! Apple's reference implementation, whose names are used here.

use super::{field, le16, le32, le64, Parsed, Stop};

const L_STATES: usize = 64;
const M_STATES: usize = 64;
const D_STATES: usize = 256;
const LITERAL_STATES: usize = 1024;
const L_EXTRA: [u8; 20] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 5, 8];
const M_EXTRA: [u8; 20] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 5, 8, 11];
const D_SYMBOLS: usize = 64;
const SYMBOLS: usize = L_EXTRA.len() + M_EXTRA.len() + D_SYMBOLS + 256;

/// At most `len` bytes; a stream that holds more is damaged.
pub(super) fn decode(mut packed: &[u8], len: usize) -> Parsed<Vec<u8>> {
    let mut out = Output {
        bytes: Vec::with_capacity(len),
        limit: len,
    };
    loop {
        let raw = |packed| le32(packed, 4).map(|len| len as usize);
        match &field::<4>(packed, 0)? {
            b"bvx$" => return Ok(out.bytes),
            b"bvx-" => {
                let (block, rest) = cut(packed, 8, raw(packed)?)?;
                out.literals(block)?;
                packed = rest;
            }
            b"bvxn" => {
                let start = out.bytes.len();
                let (block, rest) = cut(packed, 12, le32(packed, 8)? as usize)?;
                lzvn(block, &mut out)?;
                out.grew(start, raw(packed)?)?;
                packed = rest;
            }
            b"bvx2" => {
                let start = out.bytes.len();
                let rest = fse(packed, &mut out)?;
                out.grew(start, raw(packed)?)?;
                packed = rest;
            }
            _ => return Err(Stop::Invalid),
        }
    }
}

/// The `len` bytes after the first `skip`, and what follows them.
fn cut(bytes: &[u8], skip: usize, len: usize) -> Parsed<(&[u8], &[u8])> {
    bytes
        .get(skip..)
        .and_then(|bytes| bytes.split_at_checked(len))
        .ok_or(Stop::Invalid)
}

struct Output {
    bytes: Vec<u8>,
    limit: usize,
}

impl Output {
    fn literals(&mut self, literals: &[u8]) -> Parsed<()> {
        if literals.len() > self.limit - self.bytes.len() {
            return Err(Stop::Invalid);
        }
        self.bytes.extend(literals);
        Ok(())
    }

    /// Repeat `len` bytes from `distance` back, which may run into the new ones.
    fn matched(&mut self, len: usize, distance: usize) -> Parsed<()> {
        if len == 0 {
            return Ok(());
        }
        let from = self.bytes.len().checked_sub(distance);
        let from = from.filter(|_| distance != 0).ok_or(Stop::Invalid)?;
        if len > self.limit - self.bytes.len() {
            return Err(Stop::Invalid);
        }
        let mut left = len;
        while left != 0 {
            // The repeated part doubles each time.
            let piece = left.min(self.bytes.len() - from);
            self.bytes.extend_from_within(from..from + piece);
            left -= piece;
        }
        Ok(())
    }

    fn grew(&self, start: usize, by: usize) -> Parsed<()> {
        (self.bytes.len() - start == by)
            .then_some(())
            .ok_or(Stop::Invalid)
    }
}

/// A block of finite state entropy codes. Gives what follows it.
fn fse<'a>(block: &'a [u8], out: &mut Output) -> Parsed<&'a [u8]> {
    let packed = |index: usize| le64(block, 8 + 8 * index);
    let (first, second, third) = (packed(0)?, packed(1)?, packed(2)?);
    let bits = |fields: u64, at: u32, count: u32| (fields >> at & ((1 << count) - 1)) as usize;

    let (frequencies, rest) = cut(
        block,
        32,
        bits(third, 0, 32).checked_sub(32).ok_or(Stop::Invalid)?,
    )?;
    let (literals, rest) = cut(rest, 0, bits(first, 20, 20))?;
    let (matches, rest) = cut(rest, 0, bits(second, 40, 20))?;

    let frequencies = read_frequencies(frequencies)?;
    let (l, others) = frequencies.split_at(L_EXTRA.len());
    let (m, others) = others.split_at(M_EXTRA.len());
    let (d, literal) = others.split_at(D_SYMBOLS);
    let d_extra: Vec<_> = (0..D_SYMBOLS as u8).map(|symbol| symbol / 4).collect();
    let l = states(l, &L_EXTRA, L_STATES)?;
    let m = states(m, &M_EXTRA, M_STATES)?;
    let d = states(d, &d_extra, D_STATES)?;
    let literal = states(literal, &[0; 256], LITERAL_STATES)?;

    let mut stream = Bits::new(literals, bits(first, 60, 3))?;
    let mut at = [0, 10, 20, 30].map(|start| bits(second, start, 10));
    let count = bits(first, 0, 20);
    let mut literals = Vec::with_capacity(count);
    for index in 0..count {
        literals.push(stream.next(&literal, &mut at[index % 4])? as u8);
    }

    let mut stream = Bits::new(matches, bits(second, 60, 3))?;
    let (mut l_at, mut m_at, mut d_at) = (
        bits(third, 32, 10),
        bits(third, 42, 10),
        bits(third, 52, 10),
    );
    let mut literals = &literals[..];
    let mut distance = 0;
    for _ in 0..bits(first, 40, 20) {
        let (copied, left) = cut(literals, 0, stream.next(&l, &mut l_at)?)?;
        literals = left;
        let len = stream.next(&m, &mut m_at)?;
        // Zero stands for the distance before.
        match stream.next(&d, &mut d_at)? {
            0 => {}
            new => distance = new,
        }
        out.literals(copied)?;
        out.matched(len, distance)?;
    }
    Ok(rest)
}

/// How often each symbol of the four alphabets occurs, in codes of 2 to 14 bits.
fn read_frequencies(packed: &[u8]) -> Parsed<[u16; SYMBOLS]> {
    let mut frequencies = [0; SYMBOLS];
    if packed.is_empty() {
        return Ok(frequencies);
    }
    let mut packed = packed.iter();
    let (mut bits, mut count) = (0_u32, 0);
    for frequency in &mut frequencies {
        while count <= 24 {
            let Some(&byte) = packed.next() else { break };
            bits |= u32::from(byte) << count;
            count += 8;
        }
        let (value, len) = match bits & 0b11111 {
            code if code & 0b11 == 0b00 => (0, 2),
            code if code & 0b11 == 0b10 => (1, 2),
            code if code & 0b111 == 0b001 => (2, 3),
            code if code & 0b111 == 0b101 => (3, 3),
            code if code & 0b111 == 0b011 => (4 + (code >> 3), 5),
            code if code & 0b1111 == 0b0111 => (8 + (bits >> 4 & 0xf), 8),
            _ => (24 + (bits >> 4 & 0x3ff), 14),
        };
        if len > count {
            return Err(Stop::Invalid);
        }
        *frequency = value as u16;
        bits >>= len;
        count -= len;
    }
    Ok(frequencies)
}

#[derive(Clone, Copy, Default)]
struct State {
    /// How many bits lead to the next state, and what is added to them.
    bits: u32,
    next: usize,
    /// How many bits after those are added to the symbol's value.
    extra: u32,
    value: usize,
}

fn states(frequencies: &[u16], extra: &[u8], count: usize) -> Parsed<Vec<State>> {
    let mut states = Vec::with_capacity(count);
    let mut value = 0;
    for (&frequency, &extra) in frequencies.iter().zip(extra) {
        let frequency = usize::from(frequency);
        if frequency > count - states.len() {
            return Err(Stop::Invalid);
        }
        if frequency != 0 {
            let bits = count.ilog2() - frequency.ilog2();
            let longer = ((2 * count) >> bits) - frequency;
            for index in 0..frequency {
                let (bits, next) = if index < longer {
                    (bits, ((frequency + index) << bits) - count)
                } else {
                    (bits - 1, (index - longer) << (bits - 1))
                };
                states.push(State {
                    bits,
                    next,
                    extra: extra.into(),
                    value,
                });
            }
        }
        value += 1 << extra;
    }
    Ok(states)
}

/// A stream of bits read from its end.
struct Bits {
    bytes: Vec<u8>,
    left: usize,
}

impl Bits {
    /// `last` is the header's 3 bits: how many of the last byte's are in use,
    /// less one.
    fn new(bytes: &[u8], last: usize) -> Parsed<Self> {
        let left = (bytes.len() * 8).checked_sub(7 - last);
        let mut bytes = bytes.to_vec();
        // So that eight can be taken from any place.
        bytes.extend([0; 8]);
        Ok(Self {
            bytes,
            left: left.unwrap_or(0),
        })
    }

    fn take(&mut self, count: u32) -> Parsed<usize> {
        self.left = self.left.checked_sub(count as usize).ok_or(Stop::Invalid)?;
        let word = le64(&self.bytes, self.left / 8)?;
        Ok((word >> (self.left % 8) & ((1 << count) - 1)) as usize)
    }

    /// The value of the state at `at`, which moves on.
    fn next(&mut self, states: &[State], at: &mut usize) -> Parsed<usize> {
        let state = states.get(*at).ok_or(Stop::Invalid)?;
        *at = state.next + self.take(state.bits)?;
        Ok(state.value + self.take(state.extra)?)
    }
}

/// A block of byte codes. It ends with a code of its own.
fn lzvn(mut block: &[u8], out: &mut Output) -> Parsed<()> {
    let mut distance = 0;
    loop {
        let code = usize::from(*block.first().ok_or(Stop::Invalid)?);
        let word = |at| le16(block, at).map(usize::from);
        let long = |code: usize| -> Parsed<_> {
            match code & 0xf {
                0 => Ok((usize::from(*block.get(1).ok_or(Stop::Invalid)?) + 16, 2)),
                short => Ok((short, 1)),
            }
        };
        let (size, literals, len) = match code {
            0x06 => return Ok(()),
            0x0e | 0x16 => (1, 0, 0),
            0x1e | 0x26 | 0x2e | 0x36 | 0x3e | 0x70..=0x7f | 0xd0..=0xdf => {
                return Err(Stop::Invalid);
            }
            0xa0..=0xbf => {
                let word = word(1)?;
                distance = word >> 2;
                (3, code >> 3 & 3, ((code & 7) << 2 | word & 3) + 3)
            }
            0xe0..=0xef => {
                let (literals, size) = long(code)?;
                (size, literals, 0)
            }
            0xf0..=0xff => {
                let (len, size) = long(code)?;
                (size, 0, len)
            }
            _ => {
                let size = match code & 7 {
                    6 => 1,
                    7 => {
                        distance = word(1)?;
                        3
                    }
                    high => {
                        distance = high << 8 | usize::from(*block.get(1).ok_or(Stop::Invalid)?);
                        2
                    }
                };
                (size, code >> 6, (code >> 3 & 7) + 3)
            }
        };
        let (copied, rest) = cut(block, size, literals)?;
        out.literals(copied)?;
        out.matched(len, distance)?;
        block = rest;
    }
}
