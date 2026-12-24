//! Compressed parts inside an archive, read forward.

use std::cell::Cell;
use std::io::{self, BufReader, Cursor, Read};

use bzip2::read::MultiBzDecoder;
use flate2::bufread::MultiGzDecoder;
use lzma_rust2::{LzmaReader, XzReader};
use ruzstd::decoding::{errors::FrameDecoderError, FrameDecoder, StreamingDecoder};

use super::{File, Parsed, Stop};

/// The most memory a decoder may take for what it looks back at. The largest
/// preset of the usual tools takes a quarter of it.
const DECODER_KIB: u32 = 256 * 1024;
/// The longest piece of a [`Pieces`] payload. Its writers pack 16 MiB at a time.
const PIECE_BYTES: u64 = 32 * 1024 * 1024;

/// A part of the file, read forward from its start.
pub(super) struct Part<'a> {
    file: &'a mut File,
    left: u64,
    /// Set when the file ends before the part does.
    short: &'a Cell<bool>,
}

impl<'a> Part<'a> {
    pub(super) fn new(
        file: &'a mut File,
        at: u64,
        len: u64,
        short: &'a Cell<bool>,
    ) -> Parsed<Self> {
        file.seek_to(at)?;
        let left = len;
        Ok(Self { file, left, short })
    }
}

impl Read for Part<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let wanted = self.left.min(output.len() as u64) as usize;
        if wanted == 0 {
            return Ok(0);
        }
        let count = self.file.read(&mut output[..wanted])?;
        // An error here would cost what a decoder unpacked and still holds.
        if count == 0 {
            self.short.set(true);
        }
        self.left -= count as u64;
        Ok(count)
    }
}

/// How the walk of a [`Part`] ended. A decoder can report a file that ends
/// early as damage, so the part says which it was.
pub(super) fn ended(walked: Parsed<bool>, short: &Cell<bool>) -> Parsed<bool> {
    match walked {
        Err(Stop::Invalid) if short.get() => Err(Stop::Eof),
        walked => walked,
    }
}

/// The content of a part packed the way its name's ending says.
pub(super) fn by_ending<'a>(ending: &[u8], part: impl Read + 'a) -> Parsed<Box<dyn Read + 'a>> {
    Ok(match ending {
        b"" => Box::new(BufReader::new(part)),
        b".gz" => Box::new(MultiGzDecoder::new(BufReader::new(part))),
        b".xz" => Box::new(xz(BufReader::new(part))),
        b".lzma" => Box::new(LzmaReader::new_mem_limit(
            BufReader::new(part),
            DECODER_KIB,
            None,
        )?),
        b".bz2" => Box::new(MultiBzDecoder::new(part)),
        b".zst" => Box::new(zstd(BufReader::new(part))?),
        _ => return Err(Stop::Invalid),
    })
}

fn zstd<R: Read>(part: R) -> Parsed<StreamingDecoder<R, FrameDecoder>> {
    // The decoder bounds the memory a frame asks for, 100 MiB, but not that of
    // its first frame. So its first is an empty one.
    const EMPTY: &[u8] = b"\x28\xb5\x2f\xfd\x20\0";
    let mut decoder = FrameDecoder::new();
    decoder.init(EMPTY).map_err(|_| Stop::Invalid)?;
    StreamingDecoder::new_with_decoder(part, decoder).map_err(|error| match error {
        FrameDecoderError::WindowSizeTooBig { .. } => Stop::Limit,
        _ => Stop::Invalid,
    })
}

fn xz<R: Read>(part: R) -> XzReader<R> {
    XzReader::new_mem_limit(part, true, DECODER_KIB)
}

/// The content of an installer's payload, by its first bytes.
pub(super) fn payload<'a>(mut part: impl Read + 'a) -> Parsed<Box<dyn Read + 'a>> {
    let mut magic = [0; 4];
    part.read_exact(&mut magic)?;
    if magic == *b"pbzx" {
        // How much each piece but the last holds, which the pieces say too.
        part.read_exact(&mut [0; 8])?;
        return Ok(Box::new(Pieces {
            part,
            piece: Box::new(io::empty()),
        }));
    }
    let whole = BufReader::new(Cursor::new(magic).chain(part));
    Ok(if magic.starts_with(b"\x1f\x8b") {
        Box::new(MultiGzDecoder::new(whole))
    } else {
        Box::new(whole)
    })
}

/// A payload in pieces, each an xz stream or stored as it is.
struct Pieces<R> {
    part: R,
    piece: Box<dyn Read>,
}

impl<R: Read> Read for Pieces<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            let count = self.piece.read(output)?;
            if count != 0 {
                return Ok(count);
            }
            // Its length unpacked, then its length here.
            let mut lengths = [0; 16];
            if self.part.read(&mut lengths[..1])? == 0 {
                return Ok(0);
            }
            self.part.read_exact(&mut lengths[1..])?;
            let len = u64::from_be_bytes(lengths[8..].try_into().map_err(io::Error::other)?);
            if len > PIECE_BYTES {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            let mut piece = Vec::new();
            (&mut self.part).take(len).read_to_end(&mut piece)?;
            if piece.len() as u64 != len {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.piece = if piece.starts_with(b"\xfd7zXZ\0") {
                Box::new(xz(Cursor::new(piece)))
            } else {
                Box::new(Cursor::new(piece))
            };
        }
    }
}
