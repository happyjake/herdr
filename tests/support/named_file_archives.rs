use std::io::Write;

pub fn zip(names: &[&[u8]], comment_bytes: u16) -> Vec<u8> {
    let entries: Vec<_> = names.iter().map(|&name| (name, 0, &[][..])).collect();
    zip_with_metadata(&entries, comment_bytes)
}

pub fn zip_with_metadata(entries: &[(&[u8], u16, &[u8])], comment_bytes: u16) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut directory = Vec::new();
    for &(name, flags, extra) in entries {
        let dir = name.ends_with(b"/");
        let size = if dir { 0u32 } else { 3u32 };
        let crc = if dir { 0u32 } else { 0x3524_41c2u32 }; // CRC-32 of abc
        let offset = bytes.len() as u32;
        let len = name.len() as u16;
        let mut local = [0; 30];
        local[..4].copy_from_slice(b"PK\x03\x04");
        local[4] = 20;
        local[6..8].copy_from_slice(&flags.to_le_bytes());
        local[12] = 0x21; // 1980-01-01
        local[14..18].copy_from_slice(&crc.to_le_bytes());
        local[18..22].copy_from_slice(&size.to_le_bytes());
        local[22..26].copy_from_slice(&size.to_le_bytes());
        local[26..28].copy_from_slice(&len.to_le_bytes());
        bytes.extend(local);
        bytes.extend(name);
        if !dir {
            bytes.extend(b"abc");
        }

        let mut central = [0; 46];
        central[..4].copy_from_slice(b"PK\x01\x02");
        central[4] = 20;
        central[6..28].copy_from_slice(&local[4..26]);
        central[28..30].copy_from_slice(&len.to_le_bytes());
        central[30..32].copy_from_slice(&(extra.len() as u16).to_le_bytes());
        central[32..34].copy_from_slice(&comment_bytes.to_le_bytes());
        central[42..46].copy_from_slice(&offset.to_le_bytes());
        directory.extend(central);
        directory.extend(name);
        directory.extend(extra);
        directory.resize(directory.len() + usize::from(comment_bytes), b'-');
    }
    let offset = bytes.len() as u32;
    let size = directory.len() as u32;
    let count = entries.len() as u16;
    bytes.extend(directory);
    bytes.extend(b"PK\x05\x06\0\0\0\0");
    bytes.extend(count.to_le_bytes());
    bytes.extend(count.to_le_bytes());
    bytes.extend(size.to_le_bytes());
    bytes.extend(offset.to_le_bytes());
    bytes.extend([0; 2]);
    bytes
}

pub fn tar_header(name: &[u8], size: u64, ty: u8) -> [u8; 512] {
    let mut block = [0; 512];
    block[..name.len()].copy_from_slice(name);
    block[100..108].copy_from_slice(b"0000644\0");
    block[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    block[136..148].copy_from_slice(b"14524770400\0"); // 1700000000
    block[156] = ty;
    block[257..265].copy_from_slice(b"ustar\x0000");
    tar_checksum(&mut block);
    block
}

pub fn tar_checksum(block: &mut [u8; 512]) {
    block[148..156].fill(b' ');
    let sum: u32 = block.iter().map(|&byte| u32::from(byte)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

pub fn tar_entry(bytes: &mut Vec<u8>, name: &[u8], ty: u8, body: &[u8]) {
    bytes.extend(tar_header(name, body.len() as u64, ty));
    bytes.extend(body);
    bytes.resize(bytes.len().next_multiple_of(512), 0);
}

pub fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(bytes).unwrap();
    gzip.finish().unwrap()
}
