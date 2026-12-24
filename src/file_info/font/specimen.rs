//! The scripts a font covers, and a line of text drawn in it.

use std::sync::mpsc;
use std::time::Duration;

use ab_glyph_rasterizer::{point, Point, Rasterizer};
use base64::Engine as _;
use ttf_parser::cmap::{Format, Subtable};
use ttf_parser::{Face, GlyphId, OutlineBuilder, PlatformId, RawFaceTables};

use super::{Tables, Tag};
use crate::api::schema::InfoPart;

struct Script {
    name: &'static str,
    /// A font covers the script when it has every letter here. They are drawn
    /// one by one, so for a script whose letters join or stack they are an
    /// alphabet and not words.
    sample: &'static str,
    right_to_left: bool,
}

const fn script(name: &'static str, sample: &'static str) -> Script {
    Script {
        name,
        sample,
        right_to_left: false,
    }
}

const fn right_to_left(name: &'static str, sample: &'static str) -> Script {
    Script {
        name,
        sample,
        right_to_left: true,
    }
}

/// The scripts a font is asked about. The specimen is in the first it covers.
const SCRIPTS: &[Script] = &[
    script("Latin", "The quick brown fox jumps over the lazy dog"),
    script("Greek", "αβγδεζηθικλμνξοπρστυφχψω"),
    script("Cyrillic", "абвгдежзийклмнопрстуфхцчшщъыьэюя"),
    script("Armenian", "աբգդեզէըթժիլխծկհձղճմյնշոչպ"),
    script("Georgian", "აბგდევზთიკლმნოპჟრსტუფქღყშჩცძწჭხჯჰ"),
    right_to_left("Hebrew", "אבגדהוזחטיכלמנסעפצקרשת"),
    right_to_left("Arabic", "ابتثجحخدذرزسشصضطظعغفقكلمنهوي"),
    script("Devanagari", "अआइईउऊएऐओऔकखगघचछजझटठडढतथदध"),
    script("Bengali", "অআইঈউঊএঐকখগঘচছজঝটঠডঢতথদধ"),
    script("Gurmukhi", "ਅਆਇਈਉਊਏਐਕਖਗਘਚਛਜਝਟਠਡਢਤਥਦਧ"),
    script("Gujarati", "અઆઇઈઉઊએઐકખગઘચછજઝટઠડઢતથદધ"),
    script("Oriya", "ଅଆଇଈଉଊଏଐକଖଗଘଚଛଜଝଟଠଡଢତଥଦଧ"),
    script("Tamil", "அஆஇஈஉஊஎஏஐகஙசஞடணதநபமயரலவ"),
    script("Telugu", "అఆఇఈఉఊఎఏఐకఖగఘచఛజటఠడఢతథదధ"),
    script("Kannada", "ಅಆಇಈಉಊಎಏಐಕಖಗಘಚಛಜಟಠಡಢತಥದಧ"),
    script("Malayalam", "അആഇഈഉഊഎഏഐകഖഗഘചഛജടഠഡഢതഥദധ"),
    script("Sinhala", "අආඇඈඉඊඋඌඑඒකඛගඝචඡජටඨඩඪතථදධ"),
    script("Thai", "กขคฆงจฉชซฌญฎฏฐณดตถทธนบปผฝพฟภมยรลวศษสหฬอฮ"),
    script("Lao", "ກຂຄງຈສຊຍດຕຖທນບປຜຝພຟມຢຣລວຫອຮ"),
    script("Tibetan", "ཀཁགངཅཆཇཉཏཐདནཔཕབམ"),
    script("Myanmar", "ကခဂဃငစဆဇညဋဌဍဎဏတထဒဓနပ"),
    script("Khmer", "កខគឃងចឆជឈញដឋឌឍណតថទធន"),
    script("Ethiopic", "ሀለሐመሠረሰሸቀበተቸኀነኘአከኸወዐዘዠየደጀገ"),
    script("Hiragana", "あいうえおかきくけこさしすせそたちつてと"),
    script("Katakana", "アイウエオカキクケコサシスセソタチツテト"),
    script("Han", "天地人山水火木日月上下大小"),
    script("Hangul", "가나다라마바사아자차카타파하"),
];

/// The longest a picture may take, of the five seconds a whole request has.
const TIME_LIMIT: Duration = Duration::from_secs(1);
/// How many glyphs stand in for a line of text in a font of no script above.
const LOOSE_GLYPHS: usize = 16;
const WIDTH: usize = 640;
const MARGIN: f32 = 8.0;
/// The most a line's ink is drawn high.
const MAX_INK: f32 = 96.0;
/// The most lines and curves a specimen has. One glyph may name others many
/// times over, so a small font can ask for any number.
const MAX_STROKES: usize = 1_000_000;
const INK: f32 = 0x33 as f32;

impl Script {
    /// The glyphs of the sample, a space as None, when the font has them all.
    fn glyphs(&self, face: &Face) -> Option<Vec<Option<GlyphId>>> {
        let mut glyphs = self
            .sample
            .chars()
            .map(|ch| match ch {
                ' ' => Some(None),
                _ => glyph(face, ch).map(Some),
            })
            .collect::<Option<Vec<_>>>()?;
        if self.right_to_left {
            glyphs.reverse();
        }
        Some(glyphs)
    }
}

/// The glyph a font has for a letter.
fn glyph(face: &Face, ch: char) -> Option<GlyphId> {
    let maps = face.tables().cmap?.subtables;
    let is_unicode = |map: &Subtable| {
        let has_letters = !matches!(
            map.format,
            Format::MixedCoverage | Format::UnicodeVariationSequences(_)
        );
        map.is_unicode() && has_letters
    };
    let has_unicode = maps.into_iter().any(|map| is_unicode(&map));
    maps.into_iter()
        .filter(|map| {
            if has_unicode {
                // A map of many letters to one glyph is a last resort's, which
                // shows that a letter is missing.
                is_unicode(map) && !matches!(map.format, Format::ManyToOneRangeMappings(_))
            } else {
                // Old fonts for the Mac alone map its own characters, ASCII
                // first. Beside a Unicode map these slots hold other signs.
                (map.platform_id, map.encoding_id) == (PlatformId::Macintosh, 0) && ch.is_ascii()
            }
        })
        .filter_map(|map| map.glyph_index(ch.into()))
        // The first glyph stands for a missing one.
        .find(|glyph| (1..face.number_of_glyphs()).contains(&glyph.0))
}

pub(super) fn scripts(face: &Face) -> Vec<&'static str> {
    SCRIPTS
        .iter()
        .filter(|script| script.glyphs(face).is_some())
        .map(|script| script.name)
        .collect()
}

/// A line in the font's own glyphs, drawn aside. None when the font has no
/// outlines, and when drawing takes too long or panics: a font made for that,
/// or a damaged one, still has its rows.
pub(super) fn draw(tables: Tables, name: String) -> Option<InfoPart> {
    let (send, drawn) = mpsc::channel();
    let work = move || {
        // The receiver may be gone by now.
        let _ = send.send(draw_line(&tables, &name));
    };
    // A thread past its time ends with this process.
    crate::thread_spawn::spawn_named("herdr-file-helper-specimen", work).ok()?;
    drawn.recv_timeout(TIME_LIMIT).ok()?
}

fn draw_line(tables: &Tables, name: &str) -> Option<InfoPart> {
    let table = |tag: &Tag| tables.get(tag).map(Vec::as_slice);
    let face = &super::face(RawFaceTables {
        hmtx: table(b"hmtx"),
        // Without its axes a variable font is drawn at the end of all of them.
        fvar: table(b"fvar"),
        loca: table(b"loca"),
        glyf: table(b"glyf"),
        cff: table(b"CFF "),
        cff2: table(b"CFF2"),
        ..super::raw_tables(tables).ok()?
    })
    .ok()?;
    let covered = SCRIPTS
        .iter()
        .find_map(|script| Some((script.sample, script.glyphs(face)?)));
    let mut line = Line::default();
    let what = match covered {
        Some((sample, glyphs)) => {
            let space = f32::from(face.units_per_em()) / 4.0;
            for glyph in glyphs {
                match glyph {
                    Some(glyph) => {
                        line.add(face, glyph);
                    }
                    None => line.at += space,
                }
            }
            sample.to_owned()
        }
        None => {
            let drawn = (1..face.number_of_glyphs())
                .filter(|&glyph| line.add(face, GlyphId(glyph)))
                .take(LOOSE_GLYPHS)
                .count();
            match drawn {
                1 => "1 glyph".to_owned(),
                count => format!("{count} glyphs"),
            }
        }
    };
    let ([width, height], pixels) = line.pixels()?;
    let png = encode(width, height, &pixels)?;
    let alt = match name {
        "" => what,
        name => format!("{what}, in {name}"),
    };
    Some(InfoPart::Picture {
        media_type: "image/png".into(),
        b64: base64::engine::general_purpose::STANDARD.encode(png),
        px: [width, height],
        alt,
    })
}

enum Stroke {
    Line([Point; 2]),
    Quad([Point; 3]),
    Cubic([Point; 4]),
}

impl Stroke {
    fn points(&self) -> &[Point] {
        match self {
            Self::Line(points) => points,
            Self::Quad(points) => points,
            Self::Cubic(points) => points,
        }
    }
}

/// Glyphs side by side, in the font's own units.
#[derive(Default)]
struct Line {
    strokes: Vec<Stroke>,
    /// Where the next glyph starts.
    at: f32,
    /// Where the contour being drawn started, and where it is.
    start: Option<Point>,
    pen: Point,
    overdrawn: bool,
}

impl Line {
    /// Put a glyph at the end of the line. False when it has no outline.
    fn add(&mut self, face: &Face, glyph: GlyphId) -> bool {
        let before = self.strokes.len();
        let bounds = face.outline_glyph(glyph, self);
        self.close();
        if self.strokes.len() == before {
            return false;
        }
        let advance = face.glyph_hor_advance(glyph).filter(|&advance| advance > 0);
        self.at += match (advance, bounds) {
            (Some(advance), _) => advance.into(),
            (None, Some(bounds)) => bounds.x_max.max(0).into(),
            (None, None) => 0.0,
        };
        true
    }

    fn push(&mut self, stroke: Stroke, end: Point) {
        if self.strokes.len() < MAX_STROKES {
            self.strokes.push(stroke);
        } else {
            self.overdrawn = true;
        }
        self.pen = end;
    }

    /// The line scaled to the picture: its size and a byte for each pixel.
    fn pixels(&self) -> Option<([u32; 2], Vec<u8>)> {
        let mut points = self.strokes.iter().flat_map(Stroke::points);
        let first = points.next().filter(|_| !self.overdrawn)?;
        let (mut low, mut high) = (*first, *first);
        for at in points {
            if !(at.x.is_finite() && at.y.is_finite()) {
                return None;
            }
            low = point(low.x.min(at.x), low.y.min(at.y));
            high = point(high.x.max(at.x), high.y.max(at.y));
        }
        let ink = point(high.x - low.x, high.y - low.y);
        let scale = ((WIDTH as f32 - 2.0 * MARGIN) / ink.x).min(MAX_INK / ink.y);
        if !scale.is_finite() {
            return None;
        }
        let height = (ink.y * scale + 2.0 * MARGIN).ceil() as usize;
        let place = |at: Point| {
            point(
                (at.x - low.x) * scale + MARGIN,
                (high.y - at.y) * scale + MARGIN,
            )
        };
        let mut picture = Rasterizer::new(WIDTH, height);
        for stroke in &self.strokes {
            match *stroke {
                Stroke::Line([a, b]) => picture.draw_line(place(a), place(b)),
                Stroke::Quad([a, b, c]) => picture.draw_quad(place(a), place(b), place(c)),
                Stroke::Cubic([a, b, c, d]) => {
                    picture.draw_cubic(place(a), place(b), place(c), place(d));
                }
            }
        }
        let mut pixels = vec![0xff; WIDTH * height];
        picture.for_each_pixel(|at, covered| {
            pixels[at] = (255.0 - covered.min(1.0) * (255.0 - INK)).round() as u8;
        });
        if pixels.iter().all(|&pixel| pixel >= 0x80) {
            return None;
        }
        Some(([WIDTH as u32, height as u32], pixels))
    }

    fn place(&self, x: f32, y: f32) -> Point {
        point(self.at + x, y)
    }
}

impl OutlineBuilder for Line {
    fn move_to(&mut self, x: f32, y: f32) {
        // A contour left open would spill its ink over the rest of the row.
        self.close();
        self.pen = self.place(x, y);
        self.start = Some(self.pen);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let end = self.place(x, y);
        self.push(Stroke::Line([self.pen, end]), end);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let end = self.place(x, y);
        self.push(Stroke::Quad([self.pen, self.place(x1, y1), end]), end);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let end = self.place(x, y);
        let (first, second) = (self.place(x1, y1), self.place(x2, y2));
        self.push(Stroke::Cubic([self.pen, first, second, end]), end);
    }

    fn close(&mut self) {
        if let Some(start) = self.start.take() {
            if start != self.pen {
                self.push(Stroke::Line([self.pen, start]), start);
            }
        }
    }
}

fn encode(width: u32, height: u32, pixels: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(pixels).ok()?;
    writer.finish().ok()?;
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_of_too_many_strokes_or_of_none_has_no_pixels() {
        let line = |strokes: usize| {
            let mut line = Line::default();
            line.move_to(0.0, 0.0);
            for at in 1..strokes {
                line.line_to((at % 2 * 500) as f32, (at % 3 * 300) as f32);
            }
            line.close();
            line.pixels().map(|([width, _], _)| width)
        };
        assert_eq!(line(0), None);
        assert_eq!(line(4), Some(640));
        assert_eq!(line(MAX_STROKES + 2), None);
    }

    #[test]
    fn a_line_of_no_height_or_no_measure_has_no_pixels() {
        for end in [0.0, f32::INFINITY, f32::NAN] {
            let mut line = Line::default();
            line.move_to(0.0, 0.0);
            line.line_to(100.0, end);
            line.close();
            assert!(line.pixels().is_none(), "{end}");
        }
    }
}
