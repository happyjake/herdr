#[derive(Clone, Copy)]
pub(crate) struct ExifOrientation(u16);

impl Default for ExifOrientation {
    fn default() -> Self {
        Self(1)
    }
}

impl ExifOrientation {
    /// Orientation is a single SHORT stored inline in the first TIFF directory.
    pub(crate) fn from_tiff(data: &[u8]) -> Option<Self> {
        let little = match data.get(..4)? {
            b"II\x2a\x00" => true,
            b"MM\x00\x2a" => false,
            _ => return None,
        };
        let short = if little {
            u16::from_le_bytes
        } else {
            u16::from_be_bytes
        };
        let long = if little {
            u32::from_le_bytes
        } else {
            u32::from_be_bytes
        };
        let offset = long(data.get(4..8)?.try_into().ok()?) as usize;
        if offset < 8 {
            return None;
        }
        let directory = data.get(offset..)?;
        let count = short(directory.get(..2)?.try_into().ok()?) as usize;
        let entries_end = 2 + count * 12;
        let next = long(
            directory
                .get(entries_end..entries_end + 4)?
                .try_into()
                .ok()?,
        ) as usize;
        // Inspect the link for a malformed offset without traversing it.
        if next != 0
            && (next < 8
                || (offset..offset + entries_end + 4).contains(&next)
                || data.get(next..)?.len() < 2)
        {
            return None;
        }
        for entry in directory[2..entries_end].chunks_exact(12) {
            if short(entry[..2].try_into().ok()?) != 0x0112 {
                continue;
            }
            if short(entry[2..4].try_into().ok()?) != 3 || long(entry[4..8].try_into().ok()?) != 1 {
                return None;
            }
            let value = short(entry[8..10].try_into().ok()?);
            return (1..=8).contains(&value).then_some(Self(value));
        }
        None
    }

    pub(crate) fn dimensions(self, [width, height]: [u32; 2]) -> [u32; 2] {
        if self.0 >= 5 {
            [height, width]
        } else {
            [width, height]
        }
    }

    pub(crate) fn apply(
        self,
        [width, height]: [u32; 2],
        data: Vec<u8>,
        channels: usize,
    ) -> ([u32; 2], Vec<u8>) {
        if self.0 == 1 {
            return ([width, height], data);
        }
        let [out_w, out_h] = self.dimensions([width, height]);
        let mut oriented = Vec::with_capacity(data.len());
        for y in 0..out_h {
            for x in 0..out_w {
                let (src_x, src_y) = match self.0 {
                    2 => (width - 1 - x, y),
                    3 => (width - 1 - x, height - 1 - y),
                    4 => (x, height - 1 - y),
                    5 => (y, x),
                    6 => (y, height - 1 - x),
                    7 => (width - 1 - y, height - 1 - x),
                    8 => (width - 1 - y, x),
                    _ => (x, y),
                };
                let start = (src_y * width + src_x) as usize * channels;
                oriented.extend_from_slice(&data[start..start + channels]);
            }
        }
        ([out_w, out_h], oriented)
    }
}
