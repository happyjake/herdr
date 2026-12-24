//! Android packages.

use super::binary_xml::Manifest;
use super::{content, contents, counted, display, info, signing, stated, walk, Found};
use super::{Malformed, Source};
use crate::api::schema::{FormatInfo, InfoPage, InfoPart, InfoRow};

/// There are eight kinds of CPU a package was ever built for.
const MAX_ABIS: usize = 16;

pub(super) fn is_manifest(name: &[u8]) -> bool {
    name == b"AndroidManifest.xml"
}

pub(in crate::file_info) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let mut manifest = None;
    let mut signature = None;
    let mut abis: Vec<String> = Vec::new();
    let mut libraries = Vec::new();
    let total = walk(source, |entry, place| {
        if is_manifest(entry.stored) {
            // Of two entries with one name the later one counts.
            manifest = Some(Found::new(entry, place)?);
        } else if let Some(abi) = abi(entry.stored) {
            let abi = display(abi);
            if abis.len() <= MAX_ABIS && !abis.contains(&abi) {
                abis.push(abi);
                libraries.push(Found::new(entry, place)?.path);
            }
        } else if signature.is_none() && signing::is_block_file(entry.stored) {
            signature = Some(Found::new(entry, place)?);
        }
        Ok(())
    })?;
    // An ABI is told by the first library in its folder.
    for library in libraries {
        source.tells_of(library)?;
    }
    let manifest = content(source, manifest.ok_or(Malformed)?)?;
    let manifest = Manifest::read(&manifest)?;
    let signature = signing::rows(source, signature)?;

    abis.sort_unstable();
    if abis.len() > MAX_ABIS {
        abis[MAX_ABIS] = "…".into();
    }
    let permissions = match manifest.permissions.total {
        0 => InfoRow::new("Permissions", "none"),
        count => InfoRow::new("Permissions", counted(count, "permission", "permissions"))
            .to("permissions"),
    };
    let mut info = info(
        "Android package",
        vec![
            InfoRow::new("App ID", stated(manifest.app_id)),
            InfoRow::new("Version", stated(manifest.version_name)),
            InfoRow::new("Version code", stated(manifest.version_code)),
            InfoRow::new("Minimum SDK", stated(manifest.min_sdk)),
            InfoRow::new("Target SDK", stated(manifest.target_sdk)),
            permissions,
            InfoRow::new(
                "ABIs",
                if abis.is_empty() {
                    "no native code".into()
                } else {
                    abis.join(" · ")
                },
            ),
            contents(total),
        ],
    );
    info.parts.push(InfoPart::Rows {
        title: Some("Signature".into()),
        rows: signature,
    });
    if manifest.permissions.total > 0 {
        info.pages.insert(
            "permissions".into(),
            InfoPage {
                title: "Permissions".into(),
                parts: vec![manifest.permissions.into_list(None)],
            },
        );
    }
    Ok(info)
}

/// The folder a native library is for, from `lib/<abi>/<name>.so`.
fn abi(name: &[u8]) -> Option<&[u8]> {
    let mut parts = name
        .strip_prefix(b"lib/")?
        .strip_suffix(b".so")?
        .split(|&byte| byte == b'/');
    let abi = parts.next().filter(|abi| !abi.is_empty())?;
    (parts.next().is_some() && parts.next().is_none()).then_some(abi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_under_lib_is_an_abi_when_it_holds_a_native_library() {
        for (name, found) in [
            ("lib/x86_64/libanswer.so", Some("x86_64")),
            ("lib/licenses/NOTICE.txt", None),
            ("lib/x86/deeper/libanswer.so", None),
            ("lib/libanswer.so", None),
            ("lib//libanswer.so", None),
            ("assets/lib/x86/libanswer.so", None),
        ] {
            assert_eq!(abi(name.as_bytes()), found.map(str::as_bytes), "{name}");
        }
    }
}
