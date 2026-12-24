//! Who an Android package's signature names. Nothing here checks the signature.

use sha2::{Digest as _, Sha256};

use super::super::macho::signature::{certificate_name, signer_certificate};
use super::super::macho::Fields;
use super::super::region::Region;
use super::{content, too_large, zip, zipped, Found, Malformed, Source};
use crate::api::schema::InfoRow;

const MAGIC: &[u8] = b"APK Sig Block 42";
/// The schemes that name a signer, the one that counts on the newest systems
/// first. The signer is at the same place in each.
const SCHEMES: [u32; 3] = [0x1b93_ad61, 0xf053_68c0, 0x7109_871a];
/// A real block holds a handful of parts.
const MAX_PARTS: usize = 1024;

/// Whether an entry is the signature of the oldest scheme, which signs a list
/// of the entries and not the file.
pub(super) fn is_block_file(name: &[u8]) -> bool {
    let name = name.to_ascii_uppercase();
    name.strip_prefix(b"META-INF/").is_some_and(|name| {
        !name.contains(&b'/')
            && [&b".RSA"[..], b".DSA", b".EC"]
                .iter()
                .any(|ending| name.ends_with(ending))
    })
}

/// The rows that name the signer, from the block between the entries and the
/// index or, without one, from the entry `block_file`.
pub(super) fn rows(
    source: &mut Source,
    block_file: Option<Found>,
) -> Result<Vec<InfoRow>, Malformed> {
    if let Some(certificate) = in_block(source)? {
        return Ok(name(Some(&certificate)));
    }
    let Some(block_file) = block_file else {
        return Ok(vec![InfoRow::new("Signed by", "not signed")]);
    };
    let message = content(source, block_file)?;
    Ok(name(signer_certificate(&message)))
}

fn name(certificate: Option<&[u8]>) -> Vec<InfoRow> {
    let Some(certificate) = certificate else {
        return vec![InfoRow::new("Signed by", "unreadable certificate")];
    };
    let name = certificate_name(certificate)
        .unwrap_or_else(|| "a certificate without a readable name".into());
    let hash: String = Sha256::digest(certificate)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    vec![
        InfoRow::new("Signed by", name),
        InfoRow::new("Verified", "not checked"),
        InfoRow::new("Certificate SHA-256", hash).mono(),
    ]
}

/// The first signer's certificate in the block that ends at the index.
fn in_block(source: &mut Source) -> Result<Option<Vec<u8>>, Malformed> {
    // A size before the parts, and the same size and the magic after them.
    const HEAD: u64 = 8;
    const TAIL: u64 = 24;

    let index = zipped(source, |mut zip| zip::index_start(&mut zip))?;
    let Some(tail_at) = index.checked_sub(TAIL) else {
        return Ok(None);
    };
    let tail = source.bytes(tail_at, TAIL)?;
    if &tail[8..] != MAGIC {
        return Ok(None);
    }
    let size = Fields::little(&tail).u64(0)?;
    let start = index
        .checked_sub(size)
        .and_then(|at| at.checked_sub(HEAD))
        .ok_or(Malformed)?;
    let head = source.bytes(start, HEAD)?;
    if size < TAIL || Fields::little(&head).u64(0)? != size {
        return Err(Malformed);
    }
    let mut parts = Region::new(source, start + HEAD, size - TAIL)?;
    let mut found: [Option<Region>; SCHEMES.len()] = [None; SCHEMES.len()];
    for count in 0.. {
        if parts.is_empty() {
            break;
        }
        if count == MAX_PARTS {
            return Err(too_large(source));
        }
        let head = parts.first(12)?.bytes(source)?;
        let head = Fields::little(&head);
        let part = parts.after(8)?.first(head.u64(0)?)?;
        parts = parts.after(8)?.after(head.u64(0)?)?;
        let scheme = SCHEMES.iter().position(|&scheme| Ok(scheme) == head.u32(8));
        if let Some(place) = scheme.map(|scheme| &mut found[scheme]) {
            // The first of two is the one that counts.
            place.get_or_insert(part.after(4)?);
        }
    }
    let Some(signers) = found.into_iter().flatten().next() else {
        return Ok(None);
    };
    // The signers; the first of them; the data it signs, which holds digests
    // and then certificates; the first of those.
    let (signers, _) = sized(source, signers)?;
    let (signer, _) = sized(source, signers)?;
    let (signed, _) = sized(source, signer)?;
    let (_, after_digests) = sized(source, signed)?;
    let (certificates, _) = sized(source, after_digests)?;
    let (certificate, _) = sized(source, certificates)?;
    Ok(Some(certificate.bytes(source)?))
}

/// What a region starts with, after its length, and what follows that.
fn sized(source: &mut Source, region: Region) -> Result<(Region, Region), Malformed> {
    let len = region.first(4)?.bytes(source)?;
    let len = u64::from(Fields::little(&len).u32(0)?);
    let rest = region.after(4)?;
    Ok((rest.first(len)?, rest.after(len)?))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{file, source, zip_of};
    use super::*;

    fn prefixed(bytes: &[u8]) -> Vec<u8> {
        [&(bytes.len() as u32).to_le_bytes()[..], bytes].concat()
    }

    /// The value of a scheme whose first signer has this certificate.
    fn scheme(certificate: &[u8]) -> Vec<u8> {
        let certificates = [prefixed(certificate), prefixed(b"its issuer")].concat();
        let signed = [prefixed(b"digests"), prefixed(&certificates)].concat();
        let signer = [prefixed(&signed), prefixed(b"signatures")].concat();
        let signers = [prefixed(&signer), prefixed(b"another signer")].concat();
        prefixed(&signers)
    }

    fn block(parts: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, value) in parts {
            body.extend((value.len() as u64 + 4).to_le_bytes());
            body.extend(id.to_le_bytes());
            body.extend(value);
        }
        let size = (body.len() as u64 + 24).to_le_bytes();
        [&size[..], &body, &size, MAGIC].concat()
    }

    fn found(block: &[u8]) -> Result<Option<Vec<u8>>, Malformed> {
        in_block(&mut source(zip_of(&[file("a", b"words")], block)))
    }

    #[test]
    fn the_newest_scheme_names_the_first_signer() {
        let [v31, v3, v2] = SCHEMES;
        let padding = || (0x4272_6577, vec![0; 100]);
        let all = [
            padding(),
            (v2, scheme(b"two")),
            (v3, scheme(b"three")),
            (v31, scheme(b"rotated")),
            (v31, scheme(b"a second one")),
        ];
        for (parts, certificate) in [
            (&all[..], Some(&b"rotated"[..])),
            (&all[..3], Some(b"three")),
            (&all[..2], Some(b"two")),
            (&all[..1], None),
            (&[], None),
        ] {
            assert_eq!(found(&block(parts)), Ok(certificate.map(<[u8]>::to_vec)));
        }
        assert_eq!(found(b""), Ok(None));
        assert_eq!(found(&[0; 64]), Ok(None));
    }

    #[test]
    fn a_block_that_contradicts_its_own_lengths_is_malformed() {
        const V2: u32 = SCHEMES[2];
        let whole = block(&[(V2, scheme(b"two"))]);
        // Its first size, and its last one, which leads outside the file.
        for (at, size) in [(0, 1), (whole.len() - 24, 1), (whole.len() - 24, u64::MAX)] {
            let mut damaged = whole.clone();
            damaged[at..at + 8].copy_from_slice(&size.to_le_bytes());
            assert_eq!(found(&damaged), Err(Malformed), "{at} {size}");
        }
        // Each length in it, one longer than what holds it.
        for at in [8, 20, 24, 28, 32, 43, 47] {
            let mut damaged = whole.clone();
            damaged[at..at + 2].copy_from_slice(&[0xff, 0x7f]);
            assert_eq!(found(&damaged), Err(Malformed), "{at}");
        }
    }

    #[test]
    fn a_block_of_very_many_parts_is_too_large() {
        for (count, overdrawn) in [(1024, false), (1025, true)] {
            let mut source = source(zip_of(&[], &block(&vec![(1, Vec::new()); count])));
            assert_eq!(in_block(&mut source).is_err(), overdrawn);
            assert_eq!(source.overdrawn, overdrawn);
        }
    }

    #[test]
    fn only_a_block_file_at_the_top_of_its_folder_signs() {
        for (name, signs) in [
            ("META-INF/CERT.RSA", true),
            ("meta-inf/k.ec", true),
            ("META-INF/a.dsa", true),
            ("META-INF/services/a.rsa", false),
            ("META-INF/CERT.SF", false),
            ("CERT.RSA", false),
        ] {
            assert_eq!(is_block_file(name.as_bytes()), signs, "{name}");
        }
    }

    #[test]
    fn a_certificate_no_one_can_read_is_still_told() {
        let values = |certificate| {
            let rows = name(certificate).into_iter();
            rows.map(|row| row.value).collect::<Vec<_>>()
        };
        assert_eq!(values(None), ["unreadable certificate"]);
        let told = values(Some(b"words"));
        assert_eq!(
            told[..2],
            ["a certificate without a readable name", "not checked"]
        );
        assert_eq!(told[2].len(), 64);
    }
}
