//! Compressed files, and compressed parts inside an archive, read forward.

use std::cell::Cell;
use std::io::{self, BufRead, BufReader, Cursor, Read};

use bzip2::bufread::BzDecoder;
use flate2::bufread::{GzDecoder, MultiGzDecoder};
use lzma_rust2::{LzmaReader, XzReader};
use ruzstd::decoding::errors::{FrameDecoderError, FrameHeaderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};

use super::{tar, File, Parsed, Stop, Tree};
use crate::file_info::compressed::starts_tar;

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
pub(in crate::file_info) fn ended(walked: Parsed<bool>, short: &Cell<bool>) -> Parsed<bool> {
    match walked {
        Err(Stop::Invalid) if short.get() => Err(Stop::Eof),
        walked => walked,
    }
}

/// All of a file packed the way this ending says. `short` is set once its
/// end was reached, as [`ended`] wants it.
pub(in crate::file_info) fn whole<'a>(
    ending: &str,
    file: &'a mut File,
    short: &'a Cell<bool>,
) -> Parsed<Box<dyn Read + 'a>> {
    by_ending(ending.as_bytes(), Part::new(file, 0, u64::MAX, short)?)
}

/// List a file named as a packed tar, in one pass. Its first block says
/// whether it is one or a single file.
pub(super) fn walk_tar(ending: &str, mut file: File, tree: &mut Tree) -> Parsed<bool> {
    let short = Cell::new(false);
    let walked = whole(ending, &mut file, &short).and_then(|mut content| {
        let mut start = Vec::new();
        (&mut content).take(tar::BLOCK).read_to_end(&mut start)?;
        if !starts_tar(&start) {
            tree.single = true;
            return Ok(false);
        }
        let content = Cursor::new(start).chain(content);
        tar::walk(tar::Inflated::new(content, u64::MAX), tree)
    });
    ended(walked, &short)
}

/// The content of a part packed the way its name's ending says.
///
/// What a decoder keeps to look back at: gzip 32 KiB, bzip2 at most 4 MB by
/// its level, zstd the window a frame states, at most 100 MiB, and xz and LZMA
/// the dictionary they state, at most [`DECODER_KIB`]. Past that the error is
/// [`io::ErrorKind::OutOfMemory`], a limit and not damage.
pub(super) fn by_ending<'a>(ending: &[u8], part: impl Read + 'a) -> Parsed<Box<dyn Read + 'a>> {
    Ok(match ending {
        b"" => Box::new(BufReader::new(part)),
        b".gz" => Box::new(Streams {
            open: |source| Ok(Some(GzDecoder::new(source))),
            close: GzDecoder::into_inner,
            starts: |first| first == 0x1f,
            now: Some(GzDecoder::new(BufReader::new(part))),
        }),
        b".xz" => Box::new(xz(BufReader::new(part))),
        b".lzma" => Box::new(LzmaReader::new_mem_limit(
            BufReader::new(part),
            DECODER_KIB,
            None,
        )?),
        b".bz2" => Box::new(Streams {
            open: |source| Ok(Some(BzDecoder::new(source))),
            close: BzDecoder::into_inner,
            starts: |first| first == b'B',
            now: Some(BzDecoder::new(BufReader::new(part))),
        }),
        b".zst" => Box::new(Streams {
            open: zstd,
            close: |frame| frame.source,
            starts: starts_frame,
            now: zstd(BufReader::new(part))?,
        }),
        _ => return Err(Stop::Invalid),
    })
}

/// The streams of one packing that follow each other, as the one content they
/// are. Zeros may fill the space between two. Bytes behind the last stream
/// that start no other are not part of the content, as the usual tools have it.
struct Streams<R, D> {
    now: Option<D>,
    /// The decoder of the stream that starts here, if one does.
    open: fn(R) -> io::Result<Option<D>>,
    /// Gives the source back, right behind the stream.
    close: fn(D) -> R,
    /// Whether a stream starts with this byte.
    starts: fn(u8) -> bool,
}

impl<R: BufRead, D: Read> Read for Streams<R, D> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while let Some(stream) = &mut self.now {
            let count = stream.read(output)?;
            if count != 0 {
                return Ok(count);
            }
            if let Some(mut source) = self.now.take().map(self.close) {
                if follows(&mut source, self.starts)? {
                    self.now = (self.open)(source)?;
                }
            }
        }
        Ok(0)
    }
}

/// Whether another stream starts here, behind any zeros.
fn follows(source: &mut impl BufRead, starts: fn(u8) -> bool) -> io::Result<bool> {
    loop {
        let bytes = source.fill_buf()?;
        let zeros = bytes.iter().take_while(|&&byte| byte == 0).count();
        match bytes.get(zeros) {
            Some(&first) => {
                source.consume(zeros);
                return Ok(starts(first));
            }
            None if zeros == 0 => return Ok(false),
            None => source.consume(zeros),
        }
    }
}

/// A frame, or one of the kind that a decoder has to skip.
fn starts_frame(first: u8) -> bool {
    first == 0x28 || first & 0xf0 == 0x50
}

struct Frame<R> {
    source: R,
    decoder: FrameDecoder,
    /// How many bytes came out.
    given: u64,
    /// Why the frame cannot be read on, told behind what came before.
    broken: Option<io::Error>,
}

impl<R> Frame<R> {
    /// Hold all that came out against what the frame says of it.
    fn check(&self) -> io::Result<usize> {
        let stated = self.decoder.get_checksum_from_data();
        if stated.is_some() && stated != self.decoder.get_calculated_checksum() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // The decoder has zero for a size that is not stated.
        match self.decoder.content_size() {
            0 => Ok(0),
            size if self.given < size => Err(io::ErrorKind::UnexpectedEof.into()),
            size if self.given > size => Err(io::ErrorKind::InvalidData.into()),
            _ => Ok(0),
        }
    }
}

impl<R: Read> Read for Frame<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        // What a frame may still look back at is not handed out before its end.
        while self.decoder.can_collect() == 0 && !self.decoder.is_finished() {
            let some = BlockDecodingStrategy::UptoBytes(output.len());
            if let Err(error) = self.decoder.decode_blocks(&mut self.source, some) {
                // An empty last block and a checksum that is not looked at.
                // They make the decoder give what it still holds.
                const END: &[u8] = &[1, 0, 0, 0, 0, 0, 0];
                let ended = self.decoder.decode_blocks(END, BlockDecodingStrategy::All);
                self.broken = Some(io::Error::other(error));
                ended.map_err(io::Error::other)?;
            }
        }
        match self.decoder.read(output)? {
            0 => self.broken.take().map_or_else(|| self.check(), Err),
            count => {
                self.given += count as u64;
                Ok(count)
            }
        }
    }
}

/// The next zstd frame that holds content.
fn zstd<R: BufRead>(mut source: R) -> io::Result<Option<Frame<R>>> {
    // The decoder bounds the memory a frame asks for, 100 MiB, but not that of
    // its first frame. So its first is an empty one.
    const EMPTY: &[u8] = b"\x28\xb5\x2f\xfd\x20\0";
    let mut decoder = FrameDecoder::new();
    decoder.init(EMPTY).map_err(io::Error::other)?;
    loop {
        let length = match decoder.init(&mut source) {
            Ok(()) => {
                return Ok(Some(Frame {
                    source,
                    decoder,
                    given: 0,
                    broken: None,
                }))
            }
            Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                length,
                ..
            })) => u64::from(length),
            Err(
                FrameDecoderError::WindowSizeTooBig { .. }
                | FrameDecoderError::FrameHeaderError(FrameHeaderError::WindowTooBig { .. }),
            ) => return Err(io::ErrorKind::OutOfMemory.into()),
            Err(error) => return Err(io::Error::other(error)),
        };
        if io::copy(&mut (&mut source).take(length), &mut io::sink())? != length {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if !follows(&mut source, starts_frame)? {
            return Ok(None);
        }
    }
}

fn xz<R: BufRead>(source: R) -> Streams<R, XzReader<R>> {
    Streams {
        now: Some(XzReader::new_mem_limit(source, false, DECODER_KIB)),
        open: |source| Ok(Some(XzReader::new_mem_limit(source, false, DECODER_KIB))),
        close: XzReader::into_inner,
        starts: |first| first == 0xfd,
    }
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
