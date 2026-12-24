//! Who a code signature says signed a slice. Nothing here checks the signature.

use super::super::ber::Element;
use super::{Fields, Malformed};

const SUPER_BLOB: u32 = 0xfade_0cc0;
const CODE_DIRECTORY: u32 = 0xfade_0c02;
const CMS_BLOB: u32 = 0xfade_0b01;
const CODE_DIRECTORY_SLOT: u32 = 0;
const CMS_SLOT: u32 = 0x1_0000;
const HARDENED: u32 = 0x1_0000;
const MAX_BLOBS: u32 = 64;

pub(super) struct Signature {
    pub(super) signer: String,
    /// `signer` is a name from a certificate.
    pub(super) named: bool,
    pub(super) hardened: bool,
}

impl Signature {
    /// `at` reads a range of the signature's own bytes.
    pub(super) fn read(
        mut at: impl FnMut(u64, u64) -> Result<Vec<u8>, Malformed>,
    ) -> Result<Self, Malformed> {
        let head = at(0, 12)?;
        let head = Fields::big(&head);
        let (whole, count) = (u64::from(head.u32(4)?), head.u32(8)?);
        if head.u32(0)? != SUPER_BLOB || count > MAX_BLOBS {
            return Err(Malformed);
        }
        // The outer blob's own length bounds everything in it.
        let mut at = |from: u64, len: u64| {
            if from.checked_add(len).ok_or(Malformed)? > whole {
                return Err(Malformed);
            }
            at(from, len)
        };
        let index = at(12, u64::from(count) * 8)?;
        let mut hardened = None;
        let mut cms = None;
        for entry in index.chunks_exact(8) {
            let entry = Fields::big(entry);
            let start = u64::from(entry.u32(4)?);
            match entry.u32(0)? {
                CODE_DIRECTORY_SLOT => {
                    let directory = at(start, 16)?;
                    let directory = Fields::big(&directory);
                    let len = u64::from(directory.u32(4)?);
                    if directory.u32(0)? != CODE_DIRECTORY || len < 16 || start + len > whole {
                        return Err(Malformed);
                    }
                    hardened = Some(directory.u32(12)? & HARDENED != 0);
                }
                CMS_SLOT => {
                    let head = at(start, 8)?;
                    let head = Fields::big(&head);
                    let len = u64::from(head.u32(4)?);
                    if head.u32(0)? != CMS_BLOB || len < 8 {
                        return Err(Malformed);
                    }
                    cms = Some(at(start + 8, len - 8)?);
                }
                _ => {}
            }
        }
        let cms = cms.filter(|cms| !cms.is_empty());
        let name = cms.as_deref().and_then(signer);
        Ok(Self {
            named: name.is_some(),
            signer: name.unwrap_or_else(|| {
                let unnamed = if cms.is_some() {
                    "unreadable certificate"
                } else {
                    "ad hoc"
                };
                unnamed.into()
            }),
            hardened: hardened.ok_or(Malformed)?,
        })
    }
}

/// The common name of the certificate a CMS message's first signer names.
pub(in crate::file_info) fn signer(cms: &[u8]) -> Option<String> {
    subject_part(signer_certificate(cms)?, COMMON_NAME)
}

const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const ORGANIZATION: &[u8] = &[0x55, 0x04, 0x0a];

/// Who a certificate is for: its common name, or its organization without one.
pub(in crate::file_info) fn certificate_name(der: &[u8]) -> Option<String> {
    subject_part(der, COMMON_NAME).or_else(|| subject_part(der, ORGANIZATION))
}

/// The certificate a CMS message's first signer names, as it is in the message.
pub(in crate::file_info) fn signer_certificate(cms: &[u8]) -> Option<&[u8]> {
    const SET: u8 = 0x31;

    let message = Element::first(cms)?.children()?;
    let signed = message.get(1)?.children()?;
    let signed = signed.first()?.children()?;
    let certificates = signed.iter().find(|field| field.tag == 0xa0)?.children()?;
    let signers = signed.last().filter(|field| field.tag == SET)?.children()?;
    let named = signers.first()?.children()?;
    let named = named.get(1)?.children()?;
    let (issuer, serial) = (named.first()?, named.get(1)?);

    let certificate = certificates.iter().find(|certificate| {
        certificate_fields(**certificate).is_some_and(|fields| {
            fields.first().map(|field| field.body) == Some(serial.body)
                && fields.get(2).map(|field| field.body) == Some(issuer.body)
        })
    })?;
    Some(certificate.whole)
}

/// A certificate's fields from its serial number on.
fn certificate_fields(certificate: Element) -> Option<Vec<Element>> {
    let mut fields = certificate.children()?.first()?.children()?;
    // The version is left out of a version 1 certificate.
    if fields.first()?.tag == 0xa0 {
        fields.remove(0);
    }
    Some(fields)
}

/// The last value of this kind in the name of a certificate's subject.
fn subject_part(der: &[u8], kind: &[u8]) -> Option<String> {
    const SEQUENCE: u8 = 0x30;

    let names = certificate_fields(Element::first(der)?)?
        .get(4)?
        .children()?;
    names.iter().rev().find_map(|name| {
        let attributes = name.children()?;
        let attribute = attributes
            .iter()
            .filter(|attribute| attribute.tag == SEQUENCE)
            .find_map(|attribute| {
                let fields = attribute.children()?;
                (fields.first()?.body == kind).then(|| fields.get(1).copied())?
            })?;
        Some(attribute.text())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(tag: u8, body: &[&[u8]], indefinite: bool) -> Vec<u8> {
        let body = body.concat();
        let mut bytes = vec![tag];
        if indefinite && tag & 0x20 != 0 {
            bytes.push(0x80);
            bytes.extend(body);
            bytes.extend([0, 0]);
        } else {
            bytes.push(0x82);
            bytes.extend((body.len() as u16).to_be_bytes());
            bytes.extend(body);
        }
        bytes
    }

    fn message(indefinite: bool) -> Vec<u8> {
        let seq = |body: &[&[u8]]| element(0x30, body, false);
        let name = |common: &str| {
            let attribute = seq(&[
                b"\x06\x03\x55\x04\x03",
                &element(0xc, &[common.as_bytes()], false),
            ]);
            seq(&[&element(0x31, &[&attribute], false)])
        };
        let certificate = |serial: u8, issuer: &str, subject: &str| {
            seq(&[&seq(&[
                b"\xa0\x03\x02\x01\x02",
                &[2, 1, serial],
                &seq(&[]),
                &name(issuer),
                &seq(&[]),
                &name(subject),
            ])])
        };
        let outer = |tag, body: &[&[u8]]| element(tag, body, indefinite);
        let signed = outer(
            0x30,
            &[
                b"\x02\x01\x01",
                &outer(0x31, &[]),
                &outer(0x30, &[]),
                &outer(
                    0xa0,
                    &[
                        &certificate(7, "Root", "Authority"),
                        &certificate(9, "Authority", "Example Signer"),
                    ],
                ),
                &outer(
                    0x31,
                    &[&seq(&[
                        b"\x02\x01\x01",
                        &seq(&[&name("Authority"), b"\x02\x01\x09"]),
                    ])],
                ),
            ],
        );
        outer(0x30, &[b"\x06\x01\x2a", &outer(0xa0, &[&signed])])
    }

    #[test]
    fn the_signer_is_the_certificate_the_message_names() {
        for indefinite in [false, true] {
            assert_eq!(
                signer(&message(indefinite)).as_deref(),
                Some("Example Signer")
            );
        }
    }

    #[test]
    fn a_damaged_message_names_no_signer_and_never_panics() {
        for indefinite in [false, true] {
            let whole = message(indefinite);
            for len in 0..whole.len() {
                assert_eq!(signer(&whole[..len]), None);
            }
            for at in 0..whole.len() {
                for byte in [0, 0x80, 0xff] {
                    let mut damaged = whole.clone();
                    damaged[at] = byte;
                    signer(&damaged);
                }
            }
        }
        assert!(signer(&[0x30, 0x80].repeat(100_000)).is_none());
    }
}
