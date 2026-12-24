use std::io::Cursor;

use super::*;

#[path = "../../../tests/support/dmg_fixture.rs"]
#[allow(dead_code)] // The tests of the program use other parts of it.
mod fixture;

use fixture::{file, folder, hfs, zlib, RAW, SECTOR, ZERO, ZLIB};

const APFS: &[u8] = include_bytes!("../../../tests/fixtures/file-info/dmg/apfs-zlib.dmg");
const HFS: &[u8] = include_bytes!("../../../tests/fixtures/file-info/dmg/hfs-zlib.dmg");

struct Paths(Vec<(String, Option<u64>)>);

impl Sink for Paths {
    const NAME_BYTES: usize = 0;

    fn push(&mut self, entry: Entry<'_>) -> Parsed<bool> {
        let slash = if entry.dir { "/" } else { "" };
        let size = Some(entry.size).filter(|&size| size != volume::UNKNOWN);
        self.0.push((format!("{}{slash}", entry.name), size));
        Ok(true)
    }
}

fn source(bytes: &[u8]) -> Source {
    Source::new(Cursor::new(bytes.to_vec())).unwrap()
}

fn base64(text: &str) -> Vec<u8> {
    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, text).unwrap()
}

fn list(image: &[u8]) -> Parsed<Vec<(String, Option<u64>)>> {
    let mut paths = Paths(Vec::new());
    walk(source(image), &mut paths)?;
    paths.0.sort();
    Ok(paths.0)
}

fn names(image: &[u8]) -> Parsed<Vec<String>> {
    Ok(list(image)?.into_iter().map(|(name, _)| name).collect())
}

fn image(volume: &[u8]) -> Vec<u8> {
    fixture::Image::new().raw("disk", volume).finish()
}

/// The one volume of a real image, unpacked.
fn volume_of(image: &[u8]) -> Vec<u8> {
    let mut source = source(image);
    let mut image = Image::open(&mut source).unwrap();
    let index = (0..image.partitions.len())
        .find(|&index| file_system(&mut image, index).unwrap().is_some())
        .unwrap();
    let len = image.partitions[index].bytes;
    let mut bytes = Vec::new();
    while (bytes.len() as u64) < len {
        let at = bytes.len() as u64;
        bytes.extend(image.read(index, at, (len - at).min(1 << 20)).unwrap());
    }
    bytes
}

fn rows(image: &[u8]) -> Vec<(String, String, Option<String>)> {
    let info = read(&mut source(image)).unwrap();
    let InfoPart::Rows { rows, .. } = &info.parts[0] else {
        panic!("{info:?}");
    };
    let row = |row: &InfoRow| (row.label.clone(), row.value.clone(), row.to.clone());
    rows.iter().map(row).collect()
}

fn row(image: &[u8], label: &str) -> Option<String> {
    let mut rows = rows(image).into_iter();
    rows.find(|row| row.0 == label).map(|row| row.1)
}

#[test]
fn a_block_of_byte_codes_unpacks() {
    // Made by the system's own encoder, which takes this form for short texts.
    let packed = "YnZ4bjACAABQAAAA6jAgd29yZHMsIDEoCW40aBs58WgKNmgTMvFuM24z8WgKOPEwJzATaAk2+Tgu+ThCOFUwCjgmMEMwoWgcNPEoCTjX8P/wL+EgBgAAAAAAAABidngk";
    let packed = base64(packed);
    assert!(packed.starts_with(b"bvxn"));
    let words: String = (0..60).map(|n| format!("{} words, ", n * n % 23)).collect();
    assert_eq!(
        lzfse::decode(&packed, words.len()).unwrap(),
        words.as_bytes()
    );
    // More than the image's table says, and an end that is not there.
    assert_eq!(lzfse::decode(&packed, words.len() - 1), Err(Stop::Invalid));
    assert_eq!(
        lzfse::decode(&packed[..packed.len() - 4], words.len()),
        Err(Stop::Invalid)
    );
}

#[test]
fn chunks_of_every_kind_make_one_volume() {
    let volume = hfs(&[(0, vec![folder(1, "Disk", 2), file(2, "a", 20, 7, 0)])]);
    let third = volume.len() / SECTOR / 3;
    let (first, rest) = volume.split_at(third * SECTOR);
    let (second, last) = rest.split_at(third * SECTOR);
    assert!(first[..1024].iter().all(|&byte| byte == 0));
    let mut image = fixture::Image::new();
    let count = |bytes: &[u8]| (bytes.len() / SECTOR) as u64;
    image.table(
        "disk",
        count(&volume),
        &[
            (ZERO, 2, &[]),
            (ZLIB, count(first) - 2, &zlib(&first[1024..])),
            (RAW, count(second), second),
            (ZLIB, count(last), &zlib(last)),
        ],
    );
    assert_eq!(list(&image.finish()).unwrap(), [("a".into(), Some(7))]);
}

#[test]
fn a_chunk_gives_nothing_to_a_table_that_places_it_otherwise() {
    let volume = hfs(&[(0, vec![folder(1, "Disk", 2), file(2, "a", 20, 7, 0)])]);
    let sectors = (volume.len() / SECTOR) as u64;
    let packed = zlib(&volume);
    let list = |kind, len| {
        let mut image = fixture::Image::new();
        let at = image.end();
        image.table("disk", sectors, &[(ZLIB, sectors, &packed)]);
        image.table_at("disk", sectors, &[(kind, sectors, (at, len))]);
        names(&image.finish())
    };
    let len = packed.len() as u64;
    assert_eq!(
        list(ZLIB, len).unwrap(),
        ["Disk (2)/", "Disk (2)/a", "Disk/", "Disk/a"]
    );
    assert_eq!(list(ZLIB, 1), Err(Stop::Invalid));
    // Bzip2, and a kind no reader unpacks.
    for kind in [0x8000_0006, 0x8000_0004] {
        assert_eq!(list(kind, len), Err(Stop::Invalid), "{kind:x}");
    }
}

#[test]
fn a_chunk_unpacks_to_a_bounded_size() {
    let image = |sectors: u64| {
        let mut image = fixture::Image::new();
        let bytes = zlib(&vec![0; sectors as usize * SECTOR]);
        image.table("disk", sectors, &[(ZLIB, sectors, &bytes)]);
        image.finish()
    };
    const MOST: u64 = 16 * 1024 * 1024 / SECTOR as u64;
    // Read whole, and then no volume is found in it.
    assert_eq!(names(&image(MOST)), Err(Stop::Invalid));
    assert_eq!(names(&image(MOST + 1)), Err(Stop::Limit));
}

#[test]
fn a_chunk_that_needs_too_much_memory_is_a_limit() {
    // 4,096 zeros, packed with a dictionary of 64 MiB.
    let packed = base64("/Td6WFoAAAFpIt42AgAhARwAAAAQz1jM4A//ABldAABv/f//o7f/Rz5IFXI5YVG4kijmo4SeKUYAAAAAEQAcxwABMYAgAAAAeR+nHT4wDYsCAAAAAAFZWg==");
    let image = |packed: &[u8]| {
        let mut image = fixture::Image::new();
        image.table("disk", 8, &[(0x8000_0008, 8, packed)]);
        image.finish()
    };
    assert_eq!(names(&image(&packed)), Err(Stop::Limit));
    assert_eq!(names(&image(&packed[1..])), Err(Stop::Invalid));
}

#[test]
fn an_image_has_a_bounded_number_of_partitions() {
    let image = |count: usize| {
        let empty = |image: fixture::Image, _| image.raw("disk", &[]);
        (1..count).fold(fixture::Image::new(), empty).finish()
    };
    assert_eq!(names(&image(256)), Err(Stop::Invalid));
    assert_eq!(names(&image(257)), Err(Stop::Limit));
}

#[test]
fn an_image_that_lists_no_block_table_is_damage() {
    let whole = image(&hfs(&[(0, vec![folder(1, "Disk", 2)])]));
    let at = whole.windows(4).position(|part| part == b"blkx").unwrap();
    let mut other = whole.clone();
    other[at..at + 4].copy_from_slice(b"plst");
    assert!(read(&mut source(&whole)).is_ok());
    assert_eq!(read(&mut source(&other)), Err(Malformed));
    assert_eq!(names(&other), Err(Stop::Invalid));
}

#[test]
fn a_chunk_outside_the_images_data_is_damage() {
    let volume = hfs(&[(0, vec![folder(1, "Disk", 2)])]);
    let whole = image(&volume);
    assert_eq!(names(&whole), Ok(vec![]));
    // The trailer says the data is a byte shorter.
    let mut short = whole.clone();
    let at = whole.len() - 512 + 32;
    let len = u64::from_be_bytes(whole[at..at + 8].try_into().unwrap());
    short[at..at + 8].copy_from_slice(&(len - 1).to_be_bytes());
    assert_eq!(names(&short), Err(Stop::Invalid));
    assert_eq!(read(&mut source(&short)), Err(Malformed));
}

#[test]
fn an_hfs_catalog_is_read_leaf_by_leaf_and_never_twice() {
    let root = folder(1, "Disk", 2);
    let leaves = |last: u32| {
        image(&hfs(&[
            (2, vec![root.clone(), folder(2, "docs", 20)]),
            (
                3,
                vec![
                    file(2, "packed", 21, 0, 0x20),
                    file(2, ".journal", 22, 9, 0),
                ],
            ),
            (last, vec![file(20, "a/b", 23, 5, 0)]),
        ]))
    };
    assert_eq!(
        list(&leaves(0)).unwrap(),
        [
            ("docs/".into(), None),
            ("docs/a:b".into(), Some(5)),
            // Its catalog record says nothing of its size.
            ("packed".into(), None),
        ]
    );
    for back in 1..=3 {
        assert_eq!(names(&leaves(back)), Err(Stop::Invalid), "{back}");
    }
    assert_eq!(names(&leaves(4)), Err(Stop::Invalid));
}

#[test]
fn a_catalog_past_the_reading_budget_is_a_limit() {
    // Leaves without records, so that nothing but their reading adds up.
    let catalog = |count: u32| {
        let mut leaves = vec![(2, vec![folder(1, "Disk", 2)])];
        leaves.extend((3..=count).map(|next| (next, Vec::new())));
        leaves.push((0, Vec::new()));
        image(&hfs(&leaves))
    };
    const NODES: u32 = 64 * 1024 / 32;
    assert_eq!(names(&catalog(NODES - 8)), Ok(vec![]));
    assert_eq!(names(&catalog(NODES + 8)), Err(Stop::Limit));
}

#[test]
fn the_names_of_all_volumes_have_one_bound() {
    // One folder told again and again. Every record counts, and the listing
    // made from them stays small.
    let record = folder(2, &"\u{4e00}".repeat(255), 20);
    let mut leaves: Vec<_> = (0..770)
        .map(|index| (index + 3, vec![record.clone(); 52]))
        .collect();
    leaves.insert(0, (2, vec![folder(1, "Disk", 2)]));
    leaves.last_mut().unwrap().0 = 0;
    let volume = hfs(&leaves);
    let sectors = (volume.len() / SECTOR) as u64;
    let list = |volumes: usize| {
        let mut image = fixture::Image::new();
        let place = (image.end(), volume.len() as u64);
        image = image.raw("disk", &volume);
        for _ in 1..volumes {
            image.table_at("disk", sectors, &[(RAW, sectors, place)]);
        }
        names(&image.finish()).map(|names| names.len())
    };
    // 34 MiB of names each, of 64 for all.
    assert_eq!(list(1), Ok(1));
    assert_eq!(list(2), Err(Stop::Limit));
}

/// An APFS container whose map is a tree with these nodes from block 2 on: how
/// many children each has, and the block of the first.
fn container(block: usize, nodes: &[(usize, u64)]) -> Vec<u8> {
    let mut bytes = vec![0; block * (2 + nodes.len())];
    let mut put = |at: usize, number: &[u8]| bytes[at..at + number.len()].copy_from_slice(number);
    put(32, b"NXSB");
    put(36, &(block as u32).to_le_bytes());
    put(160, &1_u64.to_le_bytes());
    put(block + 24, &[0x0b]);
    put(block + 48, &2_u64.to_le_bytes());
    for (index, &(count, first)) in nodes.iter().enumerate() {
        let at = block * (2 + index);
        put(at + 24, &[3]);
        // Neither the root of a tree nor a leaf, with keys of one length.
        put(at + 32, &[4]);
        put(at + 36, &(count as u32).to_le_bytes());
        put(at + 42, &(4 * count as u16).to_le_bytes());
        for child in 0..count {
            let value = 8 * (child + 1);
            put(at + 56 + 4 * child + 2, &(value as u16).to_le_bytes());
            put(at + block - value, &(first + child as u64).to_le_bytes());
        }
    }
    bytes
}

#[test]
fn an_apfs_tree_has_a_bounded_number_of_nodes_and_levels() {
    // A leaf without records ends each of these.
    let deep = |levels: u64| {
        let mut nodes: Vec<_> = (1..levels).map(|level| (1, 2 + level)).collect();
        nodes.push((0, 0));
        image(&container(4096, &nodes))
    };
    // A container without volumes.
    assert_eq!(names(&deep(16)), Err(Stop::Invalid));
    assert_eq!(row(&deep(16), "Contents"), None);
    let too_deep = |levels| {
        let bytes = deep(levels);
        let mut source = source(&bytes);
        let mut image = Image::open(&mut source).unwrap();
        apfs::names(&mut image, 1)
    };
    assert_eq!(too_deep(16), Ok(vec![]));
    assert_eq!(too_deep(17), Err(Stop::Limit));

    // Each node names 5,000 more, none of which the volume holds.
    let wide = |count: u64| {
        let mut nodes = vec![(count as usize, 3)];
        nodes.extend((0..count).map(|index| (5000, 1000 + 5000 * index)));
        image(&container(65536, &nodes))
    };
    assert_eq!(names(&wide(52)), Err(Stop::Invalid));
    assert_eq!(names(&wide(53)), Err(Stop::Limit));

    // A node that is its own child, and two that share one.
    for nodes in [&[(1, 2)][..], &[(2, 3), (1, 5), (1, 5), (0, 0)]] {
        assert_eq!(names(&image(&container(4096, nodes))), Err(Stop::Invalid));
    }
}

#[test]
fn an_encrypted_volume_in_a_plain_image_is_told() {
    let mut volume = volume_of(APFS);
    let whole = image(&volume);
    assert_eq!(names(&whole), names(APFS));
    assert_eq!(row(&whole, "Encrypted").as_deref(), Some("no"));
    assert_eq!(row(&whole, "Contents").as_deref(), Some("Sample"));
    for block in volume.chunks_mut(4096) {
        if block[32..].starts_with(b"APSB") {
            block[264] = 0;
        }
    }
    let locked = image(&volume);
    assert_eq!(names(&locked), Err(Stop::Encrypted));
    assert_eq!(row(&locked, "Encrypted").as_deref(), Some("yes"));
    assert_eq!(row(&locked, "Contents"), None);
}

#[test]
fn the_unpacked_size_is_the_disks_own() {
    let size = |sectors| {
        let mut image = fixture::Image::new().raw("disk", &vec![7; 64 * SECTOR]);
        image.sectors = sectors;
        image.finish()
    };
    // More than the tables cover, and less.
    assert_eq!(row(&size(1000), "Unpacked size").unwrap(), "512.0 kB");
    assert_eq!(row(&size(2), "Unpacked size").unwrap(), "1.0 kB");
    assert_eq!(read(&mut source(&size(1 << 55))), Err(Malformed));
}

#[test]
fn an_image_without_a_volume_to_list_still_has_its_info() {
    let other = image(&vec![7; 64 * SECTOR]);
    assert_eq!(names(&other), Err(Stop::Invalid));
    assert_eq!(row(&other, "Unpacked size").as_deref(), Some("33.3 kB"));
    assert_eq!(row(&other, "Contents"), None);
    // One kind of chunk that no reader here unpacks.
    let mut unknown = fixture::Image::new();
    unknown.table("disk", 64, &[(0x8000_0004, 64, b"packed")]);
    let unknown = unknown.finish();
    assert_eq!(names(&unknown), Err(Stop::Invalid));
    assert_eq!(
        row(&unknown, "Compression").as_deref(),
        Some("unknown, zlib")
    );
    assert_eq!(row(&unknown, "Contents"), None);
}

#[test]
fn a_damaged_image_ends_in_an_answer() {
    let mut state = 1_u32;
    let mut next = |below: usize| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) as usize % below
    };
    for real in [APFS, HFS] {
        let volume = volume_of(real);
        // The blocks that hold something, where damage can be met.
        let used: Vec<_> = (0..volume.len() / 512)
            .filter(|block| volume[block * 512..][..512].iter().any(|&byte| byte != 0))
            .collect();
        let whole = image(&volume);
        let start = whole
            .windows(4096)
            .position(|part| part == &volume[..4096])
            .unwrap();
        for _ in 0..500 {
            let mut damaged = whole.clone();
            for _ in 0..4 {
                let at = start + used[next(used.len())] * 512 + next(512);
                damaged[at] = [0, 1, 0x7f, 0xff][next(4)];
            }
            let _ = names(&damaged);
            let _ = read(&mut source(&damaged));
        }
    }
}

#[test]
fn a_size_is_told_with_one_decimal() {
    for (bytes, text) in [
        (0, "0 bytes"),
        (999, "999 bytes"),
        (1000, "1.0 kB"),
        (999_949, "999.9 kB"),
        (999_950, "1.0 MB"),
        (10_622_976, "10.6 MB"),
        (u64::MAX, "18.4 EB"),
    ] {
        assert_eq!(size_text(bytes), text);
    }
}
