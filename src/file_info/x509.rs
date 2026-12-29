//! X.509 certificates, in DER or as PEM blocks. Nothing here checks one.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use sha1::Sha1;
use sha2::{Digest as _, Sha256};

use super::ber::Element;
use super::{display, pem, Malformed, Names, Source, MAX_INFO_BYTES};
use crate::api::schema::{FormatInfo, InfoCell, InfoPage, InfoPart, InfoRow};

const SEQUENCE: u8 = 0x30;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const OBJECT_ID: u8 = 0x06;
/// A field of its own number inside a certificate or a name, `[n]`.
const FIELD: u8 = 0xa0;

/// The largest file of certificates, which is read whole.
pub(super) const MAX_BYTES: u64 = super::MAX_READ_BYTES;
/// How many certificates of one file are described in full.
const MAX_GROUPS: u64 = 10;
/// How many other kinds of block are named.
const MAX_LABELS: usize = 4;

pub(super) fn matches(head: &[u8]) -> bool {
    is_der(head) || head.split(|&byte| byte == b'\n').any(is_first_line)
}

/// The first line of a certificate's PEM block.
fn is_first_line(line: &[u8]) -> bool {
    [
        &b"-----BEGIN CERTIFICATE-----"[..],
        b"-----BEGIN TRUSTED CERTIFICATE-----",
    ]
    .contains(&line.trim_ascii_end())
}

fn is_certificate(label: &[u8]) -> bool {
    [&b"CERTIFICATE"[..], b"TRUSTED CERTIFICATE"].contains(&label)
}

/// A certificate starts with two sequences and then its version or, without
/// one, its serial number. A private key starts with one and a number.
fn is_der(head: &[u8]) -> bool {
    let sequence = |bytes: &[u8]| -> Option<usize> {
        match bytes {
            [SEQUENCE, 0..=0x80, ..] => Some(2),
            [SEQUENCE, length @ 0x81..=0x84, ..] => Some(2 + usize::from(length & 0x7f)),
            _ => None,
        }
    };
    let inside = || {
        let certificate = head.get(sequence(head)?..)?;
        certificate.get(sequence(certificate)?).copied()
    };
    matches!(inside(), Some(FIELD | INTEGER))
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let bytes = source.bytes(0, source.size)?;
    let mut certificates = Certificates::default();
    let mut notes = Vec::new();
    if is_der(&bytes) {
        let whole = certificates.push(&bytes)?;
        let after = &bytes[whole..];
        for block in pem::blocks(after) {
            refuse_key(block.map_err(|_| Malformed)?.label)?;
        }
        if !after.is_empty() {
            let value = format!("{} bytes after the certificate", after.len());
            notes.push(InfoRow::new("Other data", value));
        }
    } else {
        let mut others: Vec<String> = Vec::new();
        for block in pem::blocks(&bytes) {
            let block = block.map_err(|_| Malformed)?;
            if is_certificate(block.label) {
                certificates.push(&decode(block.body)?)?;
                continue;
            }
            refuse_key(block.label)?;
            let label = display(block.label);
            if others.len() <= MAX_LABELS && !others.contains(&label) {
                others.push(label);
            }
        }
        if others.len() > MAX_LABELS {
            others[MAX_LABELS] = "…".into();
        }
        if !others.is_empty() {
            notes.push(InfoRow::new("Other blocks", others.join(" · ")));
        }
    }
    let title = match certificates.total {
        0 => return Err(Malformed),
        1 => "X.509 certificate".into(),
        count => format!("{count} X.509 certificates"),
    };
    let mut pages = BTreeMap::new();
    let mut parts = certificates.into_parts(&mut pages);
    if !notes.is_empty() {
        parts.push(InfoPart::Rows {
            title: Some("Also in the file".into()),
            rows: notes,
        });
    }
    Ok(FormatInfo {
        format: String::new(),
        title,
        parts,
        pages,
        media: None,
    })
}

/// A file that holds a key as well says nothing about either.
fn refuse_key(label: &[u8]) -> Result<(), Malformed> {
    if display(label).contains("PRIVATE KEY") {
        return Err(Malformed);
    }
    Ok(())
}

fn decode(body: &[u8]) -> Result<Vec<u8>, Malformed> {
    let digits: Vec<u8> = body
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    STANDARD.decode(digits).map_err(|_| Malformed)
}

/// The certificates of one file on their way into its info. The first are kept
/// whole, more only as rows of a table, and past its limit they are counted.
#[derive(Default)]
pub(super) struct Certificates {
    first: Vec<Certificate>,
    table: Vec<[String; 3]>,
    table_bytes: usize,
    pub(super) total: u64,
}

impl Certificates {
    /// Take the certificate `der` starts with, and give its length.
    pub(super) fn push(&mut self, der: &[u8]) -> Result<usize, Malformed> {
        let element = Element::first(der).ok_or(Malformed)?;
        let certificate = Certificate::read(element)?;
        let row = [
            &certificate.subject,
            &certificate.issuer,
            &certificate.until,
        ];
        // Quotes, commas and brackets count too.
        self.table_bytes += row.iter().map(|text| text.len() + 4).sum::<usize>();
        if self.table_bytes <= MAX_INFO_BYTES {
            self.table.push(row.map(Clone::clone));
        }
        if self.total < MAX_GROUPS {
            self.first.push(certificate);
        }
        self.total += 1;
        Ok(element.whole.len())
    }

    /// A group of rows for each certificate, with their longer lists as pages.
    pub(super) fn into_parts(self, pages: &mut BTreeMap<String, InfoPage>) -> Vec<InfoPart> {
        let mut parts = Vec::new();
        for (number, certificate) in (1..).zip(self.first) {
            parts.push(InfoPart::Rows {
                title: (self.total > 1).then(|| format!("Certificate {number}")),
                rows: certificate.into_rows(number, pages),
            });
        }
        if self.total > MAX_GROUPS {
            parts.push(InfoPart::Table {
                title: Some("All certificates".into()),
                columns: ["Subject", "Issuer", "Valid until"].map(Into::into).into(),
                total: (self.total > self.table.len() as u64).then_some(self.total),
                cut: false,
                rows: self
                    .table
                    .into_iter()
                    .map(|row| row.map(|text| Some(InfoCell::Text(text))).into())
                    .collect(),
            });
        }
        parts
    }
}

struct Certificate {
    subject: String,
    issuer: String,
    from: String,
    until: String,
    key: String,
    names: Names,
    sha256: String,
    sha1: String,
}

impl Certificate {
    fn read(certificate: Element) -> Result<Self, Malformed> {
        let [body, _, _] = fields(certificate)?[..] else {
            return Err(Malformed);
        };
        let body = fields(body)?;
        // The version is left out of a version 1 certificate.
        let body = match body.first() {
            Some(field) if field.tag == FIELD => &body[1..],
            _ => &body[..],
        };
        let [serial, _, issuer, validity, subject, key, rest @ ..] = body else {
            return Err(Malformed);
        };
        if serial.tag != INTEGER {
            return Err(Malformed);
        }
        let [from, until] = fields(*validity)?[..] else {
            return Err(Malformed);
        };
        let mut names = Names::default();
        // Two older fields may stand before the extensions.
        if let Some(extensions) = rest.iter().find(|field| field.tag == FIELD + 3) {
            let extensions = Element::first(extensions.body).ok_or(Malformed)?;
            read_names(extensions, &mut names)?;
        }
        Ok(Self {
            subject: name(*subject)?,
            issuer: name(*issuer)?,
            from: time(from)?,
            until: time(until)?,
            key: key_kind(*key)?,
            names,
            sha256: fingerprint(&Sha256::digest(certificate.whole)),
            sha1: fingerprint(&Sha1::digest(certificate.whole)),
        })
    }

    fn into_rows(self, number: u64, pages: &mut BTreeMap<String, InfoPage>) -> Vec<InfoRow> {
        let mut rows = vec![
            InfoRow::new("Subject", self.subject),
            InfoRow::new("Issuer", self.issuer),
        ];
        // A name alone would read as a promise that its signature holds. Once
        // is enough for the certificates of one page.
        if number == 1 {
            rows.push(InfoRow::new("Verified", "not checked"));
        }
        rows.extend([
            InfoRow::new("Valid from", self.from),
            InfoRow::new("Valid until", self.until),
            InfoRow::new("Key", self.key),
        ]);
        match (self.names.total, self.names.kept.first()) {
            (0, _) => {}
            (1, Some(name)) => rows.push(InfoRow::new("Name", name)),
            (count, _) => {
                let key = format!("names-{number}");
                rows.push(InfoRow::new("Names", format!("{count} names")).to(&key));
                let page = InfoPage {
                    title: "Names".into(),
                    parts: vec![self.names.into_list(None)],
                };
                pages.insert(key, page);
            }
        }
        rows.extend([
            InfoRow::new("SHA-256", self.sha256).mono(),
            InfoRow::new("SHA-1", self.sha1).mono(),
        ]);
        rows
    }
}

fn fields(sequence: Element) -> Result<Vec<Element>, Malformed> {
    if sequence.tag != SEQUENCE {
        return Err(Malformed);
    }
    sequence.children().ok_or(Malformed)
}

/// Capital hexadecimal with colons, as other tools print it.
fn fingerprint(digest: &[u8]) -> String {
    let bytes: Vec<_> = digest.iter().map(|byte| format!("{byte:02X}")).collect();
    bytes.join(":")
}

/// A distinguished name, its most specific part first.
pub(super) fn name(name: Element) -> Result<String, Malformed> {
    let mut parts = Vec::new();
    for part in fields(name)? {
        let attributes = part.children().ok_or(Malformed)?;
        let attributes: Vec<_> = attributes
            .into_iter()
            .map(|attribute| {
                let [kind, value] = fields(attribute)?[..] else {
                    return Err(Malformed);
                };
                let known = match object_id(kind)?.as_str() {
                    "2.5.4.3" => "CN",
                    "2.5.4.5" => "serialNumber",
                    "2.5.4.6" => "C",
                    "2.5.4.7" => "L",
                    "2.5.4.8" => "ST",
                    "2.5.4.10" => "O",
                    "2.5.4.11" => "OU",
                    "0.9.2342.19200300.100.1.1" => "UID",
                    "0.9.2342.19200300.100.1.25" => "DC",
                    "1.2.840.113549.1.9.1" => "emailAddress",
                    other => return Ok(format!("{other}={}", escaped(&value.text()))),
                };
                Ok(format!("{known}={}", escaped(&value.text())))
            })
            .collect::<Result<_, _>>()?;
        parts.push(attributes.join(" + "));
    }
    // Issuers write a name from either end. Its country is the far one.
    if !parts.last().is_some_and(|part| part.starts_with("C=")) {
        parts.reverse();
    }
    Ok(if parts.is_empty() {
        "none".into()
    } else {
        parts.join(", ")
    })
}

/// A value in which nothing can pass for the start of the next part.
fn escaped(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, ',' | '+' | '\\') {
            text.push('\\');
        }
        text.push(ch);
    }
    text
}

fn object_id(element: Element) -> Result<String, Malformed> {
    // A real one has about ten bytes.
    if element.tag != OBJECT_ID || !(1..=64).contains(&element.body.len()) {
        return Err(Malformed);
    }
    let mut numbers = Vec::new();
    let mut number: u64 = 0;
    for byte in element.body {
        number = number.checked_mul(128).ok_or(Malformed)? + u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            if numbers.is_empty() {
                // The first two numbers share one.
                let first = (number / 40).min(2);
                numbers.push(first);
                number -= first * 40;
            }
            numbers.push(number);
            number = 0;
        }
    }
    if element.body.last().is_some_and(|byte| byte & 0x80 != 0) {
        return Err(Malformed);
    }
    let numbers: Vec<_> = numbers.iter().map(u64::to_string).collect();
    Ok(numbers.join("."))
}

fn time(element: Element) -> Result<String, Malformed> {
    const UTC_TIME: u8 = 0x17;
    const GENERALIZED_TIME: u8 = 0x18;
    let text = element.text();
    let digits = text.strip_suffix('Z').unwrap_or_default();
    let (century, digits) = match (element.tag, digits.len()) {
        // Two digits of a year stand for 1950 to 2049.
        (UTC_TIME, 12) if digits < "50" => ("20", digits),
        (UTC_TIME, 12) => ("19", digits),
        (GENERALIZED_TIME, 14) => digits.split_at_checked(2).ok_or(Malformed)?,
        // An unusual form is shown as it is.
        (UTC_TIME | GENERALIZED_TIME, _) => return Ok(text),
        _ => return Err(Malformed),
    };
    if !digits
        .bytes()
        .chain(century.bytes())
        .all(|byte| byte.is_ascii_digit())
    {
        return Ok(text);
    }
    let pair = |at: usize| &digits[at..at + 2];
    Ok(format!(
        "{century}{}-{}-{} {}:{}:{} UTC",
        pair(0),
        pair(2),
        pair(4),
        pair(6),
        pair(8),
        pair(10)
    ))
}

/// What kind of public key it is, and its size.
fn key_kind(key: Element) -> Result<String, Malformed> {
    let [algorithm, bits] = fields(key)?[..] else {
        return Err(Malformed);
    };
    let algorithm = fields(algorithm)?;
    let kind = object_id(*algorithm.first().ok_or(Malformed)?)?;
    Ok(match kind.as_str() {
        "1.2.840.113549.1.1.1" | "1.2.840.113549.1.1.10" => {
            // The first byte counts the unused bits.
            let key = bits.body.get(1..).filter(|_| bits.tag == BIT_STRING);
            let key = fields(key.and_then(Element::first).ok_or(Malformed)?)?;
            let modulus = key.first().filter(|modulus| modulus.tag == INTEGER);
            format!("RSA, {} bits", bit_length(modulus.ok_or(Malformed)?.body))
        }
        "1.2.840.10045.2.1" => match algorithm.get(1) {
            Some(curve) if curve.tag == OBJECT_ID => match object_id(*curve)?.as_str() {
                "1.2.840.10045.3.1.7" => "EC, P-256".into(),
                "1.3.132.0.33" => "EC, P-224".into(),
                "1.3.132.0.34" => "EC, P-384".into(),
                "1.3.132.0.35" => "EC, P-521".into(),
                "1.3.132.0.10" => "EC, secp256k1".into(),
                other => format!("EC, curve {other}"),
            },
            _ => "EC, a curve of its own".into(),
        },
        "1.2.840.10040.4.1" => "DSA".into(),
        "1.3.101.110" => "X25519".into(),
        "1.3.101.111" => "X448".into(),
        "1.3.101.112" => "Ed25519".into(),
        "1.3.101.113" => "Ed448".into(),
        "2.16.840.1.101.3.4.3.17" => "ML-DSA-44".into(),
        "2.16.840.1.101.3.4.3.18" => "ML-DSA-65".into(),
        "2.16.840.1.101.3.4.3.19" => "ML-DSA-87".into(),
        other => format!("algorithm {other}"),
    })
}

fn bit_length(number: &[u8]) -> usize {
    let zeros = number.iter().take_while(|&&byte| byte == 0).count();
    let number = &number[zeros..];
    number
        .first()
        .map_or(0, |first| number.len() * 8 - first.leading_zeros() as usize)
}

/// The alternative names, which say what a certificate is for.
fn read_names(extensions: Element, names: &mut Names) -> Result<(), Malformed> {
    const ALTERNATIVE_NAMES: &[u8] = &[0x55, 0x1d, 0x11];
    for extension in fields(extensions)? {
        let extension = fields(extension)?;
        let (Some(kind), Some(value)) = (extension.first(), extension.last()) else {
            return Err(Malformed);
        };
        if kind.body != ALTERNATIVE_NAMES {
            continue;
        }
        let list = Element::first(value.body)
            .filter(|list| value.tag == OCTET_STRING && list.tag == SEQUENCE)
            .ok_or(Malformed)?;
        for entry in list.each() {
            let entry = entry.ok_or(Malformed)?;
            match entry.tag {
                // An email address, a host and an address on the web.
                0x81 | 0x82 | 0x86 => names.push(entry.body),
                0x87 => names.push(address(entry.body)?.as_bytes()),
                0xa4 => {
                    let directory = Element::first(entry.body).ok_or(Malformed)?;
                    names.push(name(directory)?.as_bytes());
                }
                _ => names.push(b"a name of another kind"),
            }
        }
    }
    Ok(())
}

fn address(bytes: &[u8]) -> Result<String, Malformed> {
    if let Ok(bytes) = <[u8; 4]>::try_from(bytes) {
        return Ok(Ipv4Addr::from(bytes).to_string());
    }
    let bytes = <[u8; 16]>::try_from(bytes).map_err(|_| Malformed)?;
    Ok(Ipv6Addr::from(bytes).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        std::fs::read(folder.join("tests/fixtures/file-info/x509").join(name)).unwrap()
    }

    fn info(bytes: Vec<u8>) -> Result<FormatInfo, Malformed> {
        read(&mut Source::new(std::io::Cursor::new(bytes)).unwrap())
    }

    fn element(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut bytes = vec![tag, 0x83];
        bytes.extend(&(body.len() as u32).to_be_bytes()[1..]);
        bytes.extend(body);
        bytes
    }

    #[test]
    fn only_a_certificate_matches() {
        assert!(matches(&fixture("server.der")));
        assert!(matches(&fixture("chain.pem")));
        assert!(matches(b"notes\n-----BEGIN CERTIFICATE-----\r\n"));
        // A private key and an encrypted one, in DER.
        assert!(!matches(b"\x30\x82\x04\xbc\x02\x01\x00\x30\x0d\x06\x09"));
        assert!(!matches(b"\x30\x82\x04\xbc\x30\x56\x06\x09"));
        for head in [
            &b""[..],
            b"\x30",
            b"\x30\x84",
            b"\x30\x82\x01\x01\x30\x82",
            b"-----BEGIN PRIVATE KEY-----\n",
            b"see -----BEGIN CERTIFICATE-----\n",
            b"words",
        ] {
            assert!(!matches(head), "{head:?}");
        }
    }

    #[test]
    fn a_damaged_certificate_never_panics() {
        let whole = fixture("server.der");
        for len in 0..whole.len() {
            assert_eq!(info(whole[..len].to_vec()), Err(Malformed), "{len}");
        }
        for at in 0..whole.len() {
            for byte in [0, 0x1f, 0x80, 0xff] {
                let mut damaged = whole.clone();
                damaged[at] = byte;
                let _ = info(damaged);
            }
        }
    }

    #[test]
    fn what_else_the_file_holds_is_said() {
        let last = |info: &FormatInfo| match info.parts.last() {
            Some(InfoPart::Rows { rows, .. }) => rows.last().unwrap().value.clone(),
            other => panic!("{other:?}"),
        };
        let mut file = fixture("server.der");
        file.extend(b"more");
        assert_eq!(last(&info(file).unwrap()), "4 bytes after the certificate");
        // A key there is refused as it is beside a PEM certificate.
        for (ending, read) in [("", false), ("\nand more", false), ("", true)] {
            let label = if read { "X509 CRL" } else { "EC PRIVATE KEY" };
            let block = format!("\n-----BEGIN {label}-----\nAAAA\n-----END {label}-----{ending}");
            let mut file = fixture("server.der");
            file.extend(block.as_bytes());
            assert_eq!(info(file).is_ok(), read, "{block}");
        }
        let mut file = fixture("ed25519.crt");
        for label in ["X509 CRL", "DH PARAMETERS", "X509 CRL"] {
            let block = format!("-----BEGIN {label}-----\nAAAA\n-----END {label}-----\n");
            file.extend(block.as_bytes());
        }
        let read = info(file).unwrap();
        assert_eq!(read.title, "X.509 certificate");
        assert_eq!(last(&read), "X509 CRL · DH PARAMETERS");
    }

    #[test]
    fn many_certificates_go_on_in_a_table() {
        let read = info(fixture("chain.pem").repeat(4)).unwrap();
        assert_eq!(read.title, "12 X.509 certificates");
        assert_eq!(read.parts.len(), 11);
        let Some(InfoPart::Table { rows, total, .. }) = read.parts.last() else {
            panic!("{read:?}");
        };
        assert_eq!((rows.len(), *total), (12, None));

        let mut certificates = Certificates::default();
        for _ in 0..12_000 {
            certificates.push(&fixture("server.der")).unwrap();
        }
        assert!(certificates.table_bytes > MAX_INFO_BYTES);
        let parts = certificates.into_parts(&mut BTreeMap::new());
        let Some(InfoPart::Table { rows, total, .. }) = parts.last() else {
            panic!();
        };
        assert!(rows.len() < 12_000);
        assert_eq!(*total, Some(12_000));
    }

    #[test]
    fn a_certificate_may_have_any_number_of_names() {
        let host = element(0x82, b"host.example");
        let list = element(SEQUENCE, &host.repeat(3000));
        let kind = element(OBJECT_ID, &[0x55, 0x1d, 0x11]);
        let extension = element(SEQUENCE, &[kind, element(OCTET_STRING, &list)].concat());
        let extensions = element(SEQUENCE, &extension);
        let mut names = Names::default();
        read_names(Element::first(&extensions).unwrap(), &mut names).unwrap();
        assert_eq!(names.total, 3000);
    }

    #[test]
    fn a_time_is_read_in_both_forms() {
        let read =
            |tag: u8, text: &str| time(Element::first(&element(tag, text.as_bytes())).unwrap());
        for (tag, text, shown) in [
            (0x17, "490101000000Z", "2049-01-01 00:00:00 UTC"),
            (0x17, "500101000000Z", "1950-01-01 00:00:00 UTC"),
            (0x18, "20500101000000Z", "2050-01-01 00:00:00 UTC"),
            (0x17, "490101000000+0100", "490101000000+0100"),
            (0x17, "4901é1000000Z", "4901é1000000Z"),
        ] {
            assert_eq!(read(tag, text).as_deref(), Ok(shown), "{text}");
        }
        assert_eq!(read(4, "490101000000Z"), Err(Malformed));
    }

    #[test]
    fn a_name_puts_its_country_last_and_cannot_pass_for_two() {
        let part = |kind: u8, text: &str| {
            let kind = element(OBJECT_ID, &[0x55, 4, kind]);
            let value = element(0x0c, text.as_bytes());
            element(0x31, &element(SEQUENCE, &[kind, value].concat()))
        };
        let read = |parts: &[Vec<u8>]| {
            name(Element::first(&element(SEQUENCE, &parts.concat())).unwrap()).unwrap()
        };
        let (country, common) = (part(6, "US"), part(3, "a, O=b"));
        assert_eq!(
            read(&[country.clone(), common.clone()]),
            "CN=a\\, O=b, C=US"
        );
        assert_eq!(read(&[common.clone(), country]), "CN=a\\, O=b, C=US");
        assert_eq!(read(&[part(10, "b"), common]), "CN=a\\, O=b, O=b");
        assert_eq!(read(&[]), "none");
    }
}
