//! Provisioning profiles: a property list inside a signed message.

use std::collections::BTreeMap;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::{Map, Value};

use super::ber::Element;
use super::macho::signature::signer;
use super::x509::Certificates;
use super::{display, plist, Malformed, Names, Source, MAX_INFO_BYTES};
use crate::api::schema::{FormatInfo, InfoPage, InfoPart, InfoRow};

/// The object id of a message that carries signed data.
const SIGNED_DATA: &[u8] = &[6, 9, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 7, 2];
const CERTIFICATES: &str = "DeveloperCertificates";

pub(super) fn matches(head: &[u8]) -> bool {
    let inside = match head {
        [0x30, 0..=0x80, inside @ ..] => Some(inside),
        [0x30, length @ 0x81..=0x84, rest @ ..] => rest.get(usize::from(length & 0x7f)..),
        _ => None,
    };
    inside.is_some_and(|inside| inside.starts_with(SIGNED_DATA))
}

/// What a profile's property list says.
struct Profile {
    payload: Vec<u8>,
    values: Map<String, Value>,
}

impl Profile {
    fn read(source: &mut Source, message: &[u8]) -> Result<Self, Malformed> {
        let payload = payload(message).ok_or(Malformed)?;
        let tree = plist::tree(&payload, MAX_INFO_BYTES)?;
        if tree.cut {
            // What was left out could be any row.
            return Err(source.too_large());
        }
        let Value::Object(values) = tree.value else {
            return Err(Malformed);
        };
        Ok(Self { payload, values })
    }

    fn team(&self) -> InfoRow {
        let id = self.values.get("TeamIdentifier").and_then(|ids| ids.get(0));
        let team = match (self.values.get("TeamName"), id) {
            (Some(name), Some(id)) => format!("{} ({})", text(Some(name)), text(Some(id))),
            (name, id) => text(name.or(id)),
        };
        InfoRow::new("Team", team)
    }

    fn expires(&self) -> InfoRow {
        let expires = text(self.values.get("ExpirationDate"));
        InfoRow::new("Expires", expires.replace('T', " ").replace('Z', " UTC"))
    }
}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => display(text.as_bytes()),
        _ => "not stated".into(),
    }
}

/// The rows of a profile inside a package: who may ship the app, and until
/// when. Nothing here checks that the profile is what it says.
pub(super) fn embedded_rows(
    source: &mut Source,
    message: &[u8],
) -> Result<Vec<InfoRow>, Malformed> {
    let profile = Profile::read(source, message)?;
    Ok(vec![
        profile.team(),
        InfoRow::new("Verified", "not checked"),
        profile.expires(),
    ])
}

pub(super) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let message = source.bytes(0, source.size)?;
    let whole = Profile::read(source, &message)?;
    let profile = &whole.values;
    let entitlements = profile.get("Entitlements");
    let app_id = ["application-identifier", "com.apple.application-identifier"]
        .iter()
        .find_map(|key| entitlements?.get(key));
    let mut rows = vec![
        InfoRow::new("Name", text(profile.get("Name"))),
        InfoRow::new("App ID", text(app_id)),
        whole.team(),
        whole.expires(),
    ];
    let mut pages = BTreeMap::new();

    let devices = list(profile.get("ProvisionedDevices"))?;
    let all_devices = profile.get("ProvisionsAllDevices") == Some(&Value::Bool(true));
    rows.push(match devices.len() {
        0 if all_devices => InfoRow::new("Devices", "all devices"),
        0 => InfoRow::new("Devices", "none listed"),
        count => {
            let mut names = Names::default();
            for device in devices {
                names.push(device.as_str().ok_or(Malformed)?.as_bytes());
            }
            let page = InfoPage {
                title: "Devices".into(),
                parts: vec![names.into_list(None)],
            };
            pages.insert("devices".to_owned(), page);
            InfoRow::new("Devices", counted(count, "device")).to("devices")
        }
    });

    let listed = list(profile.get(CERTIFICATES))?;
    let mut row = InfoRow::new(
        "Certificates",
        match listed.len() {
            0 => "none".into(),
            count => counted(count, "certificate"),
        },
    );
    // The tree holds their lengths alone, which show that these are the same.
    let found = certificates(&whole.payload).filter(|found| {
        let lengths = found
            .iter()
            .map(|data| format!("<data, {} bytes>", data.len()));
        !found.is_empty() && lengths.eq(listed.iter().filter_map(|data| data.as_str()))
    });
    if let Some(found) = found {
        let mut certificates = Certificates::default();
        for certificate in &found {
            certificates.push(certificate)?;
        }
        row = row.to("certificates");
        let page = InfoPage {
            title: "Certificates".into(),
            parts: certificates.into_parts(&mut pages),
        };
        pages.insert("certificates".to_owned(), page);
    }
    rows.push(row);

    let mut signature = Vec::new();
    match signer(&message) {
        // A name alone would read as a promise that the signature holds.
        Some(name) => signature.extend([
            InfoRow::new("Signed by", name),
            InfoRow::new("Verified", "not checked"),
        ]),
        None => signature.push(InfoRow::new("Signed by", "no readable certificate")),
    }
    Ok(FormatInfo {
        format: String::new(),
        title: "Provisioning profile".into(),
        parts: vec![
            InfoPart::Rows { title: None, rows },
            InfoPart::Rows {
                title: Some("Signature".into()),
                rows: signature,
            },
        ],
        pages,
        media: None,
    })
}

fn counted(count: usize, what: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {what}{plural}")
}

/// The items of an array, none for an absent one.
fn list(value: Option<&Value>) -> Result<&[Value], Malformed> {
    match value {
        None => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err(Malformed),
    }
}

/// What a signed message carries, which its sender may have cut into pieces.
fn payload(message: &[u8]) -> Option<Vec<u8>> {
    const OCTET_STRING: u8 = 0x04;
    const PIECES: u8 = 0x24;

    let message = Element::first(message)?.children()?;
    let signed = message.get(1)?.children()?;
    let signed = signed.first()?.children()?;
    let content = signed.get(2)?.children()?;
    let content = Element::first(content.get(1)?.body)?;
    match content.tag {
        OCTET_STRING => Some(content.body.to_vec()),
        PIECES => {
            let mut whole = Vec::new();
            for piece in content.each() {
                let piece = piece.filter(|piece| piece.tag == OCTET_STRING)?;
                whole.extend(piece.body);
            }
            Some(whole)
        }
        _ => None,
    }
}

/// The certificates in a profile that is known to read as a property list.
/// Its tree does not hold them, only that they are there.
fn certificates(payload: &[u8]) -> Option<Vec<Vec<u8>>> {
    // The list itself, its dictionary, a key or a value, an item of the value.
    const ENTRY: usize = 3;
    const ITEM: usize = 4;

    let mut reader = Reader::from_str(std::str::from_utf8(payload).ok()?);
    let mut depth = 0;
    let mut key = String::new();
    let mut in_key = false;
    let mut in_list = false;
    let mut data = String::new();
    let mut found = Vec::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(element) => {
                depth += 1;
                if depth == ENTRY {
                    in_key = element.name().as_ref() == "key";
                    in_list = !in_key && key == CERTIFICATES;
                    if in_key {
                        key.clear();
                    }
                    if in_list {
                        found.clear();
                    }
                }
                data.clear();
            }
            Event::End(_) => {
                if depth == ITEM && in_list {
                    data.retain(|ch| !ch.is_ascii_whitespace());
                    found.push(STANDARD.decode(&data).ok()?);
                }
                if depth == ENTRY {
                    in_key = false;
                    in_list = false;
                }
                depth = depth.checked_sub(1)?;
            }
            Event::Text(text) if in_key => key.push_str(&text.xml10_content()),
            Event::Text(text) if in_list => data.push_str(&text.xml10_content()),
            Event::Eof => return Some(found),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let folder = folder.join("tests/fixtures/file-info/mobileprovision");
        std::fs::read(folder.join(name)).unwrap()
    }

    #[test]
    fn a_damaged_profile_never_panics() {
        for name in ["store.mobileprovision", "direct.provisionprofile"] {
            let whole = fixture(name);
            assert!(matches(&whole));
            let read = |bytes: &[u8]| {
                read(&mut Source::new(std::io::Cursor::new(bytes.to_vec())).unwrap())
            };
            assert!(read(&whole).is_ok());
            for len in (0..whole.len()).step_by(7) {
                assert_eq!(read(&whole[..len]), Err(Malformed), "{name} {len}");
            }
            for at in 0..whole.len() {
                let mut damaged = whole.clone();
                damaged[at] ^= 0x80;
                let _ = read(&damaged);
            }
        }
    }

    #[test]
    fn a_profile_with_too_much_to_tell_is_too_large() {
        let device = "<string>00008110-000000000000001E</string>";
        let list = format!(
            "<plist><dict><key>ProvisionedDevices</key><array>{}</array></dict></plist>",
            device.repeat(40_000)
        );
        let element = |tag: u8, body: &[u8]| {
            let mut bytes = vec![tag, 0x84];
            bytes.extend((body.len() as u32).to_be_bytes());
            bytes.extend(body);
            bytes
        };
        let content = element(
            0x30,
            &[&[5, 0], &*element(0xa0, &element(4, list.as_bytes()))].concat(),
        );
        let signed = element(0x30, &[&[2, 1, 1, 0x31, 0], &*content].concat());
        let message = element(0x30, &[SIGNED_DATA, &element(0xa0, &signed)].concat());
        let mut source = Source::new(std::io::Cursor::new(message)).unwrap();
        assert_eq!(read(&mut source), Err(Malformed));
        assert!(source.overdrawn);
    }

    #[test]
    fn certificates_are_found_only_in_their_place() {
        let find =
            |inside: &str| certificates(format!("<plist><dict>{inside}</dict></plist>").as_bytes());
        let own = "<key>DeveloperCertificates</key><array><data>QUI=</data><data>\n Qw==\n</data></array>";
        assert_eq!(find(own), Some(vec![b"AB".to_vec(), b"C".to_vec()]));
        assert_eq!(
            find(&format!("<key>Other</key><dict>{own}</dict>")),
            Some(vec![])
        );
        assert_eq!(find(&format!("<!-- {own} -->")), Some(vec![]));
        assert_eq!(
            find("<key>DeveloperCertificates</key><array><data>?</data></array>"),
            None
        );
    }
}
