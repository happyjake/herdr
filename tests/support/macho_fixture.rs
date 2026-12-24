/// A thin arm64 executable that loads `count` libraries with long names.
pub fn with_links(count: usize) -> Vec<u8> {
    let mut commands = Vec::new();
    for index in 0..count {
        let mut name = format!("@rpath/{index:05}-{}.dylib", "n".repeat(120)).into_bytes();
        name.resize((name.len() / 8 + 1) * 8, 0);
        for word in [0xc, 24 + name.len() as u32, 24, 0, 0, 0] {
            commands.extend_from_slice(&word.to_le_bytes());
        }
        commands.extend_from_slice(&name);
    }
    let header = [
        0xfeed_facf_u32,
        0x0100_000c,
        0,
        2,
        count as u32,
        commands.len() as u32,
        0,
        0,
    ];
    let mut file: Vec<u8> = header.iter().flat_map(|word| word.to_le_bytes()).collect();
    file.extend(commands);
    file
}
