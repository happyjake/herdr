//! iOS packages.

use serde_json::Value;

use super::super::{mobileprovision, plist};
use super::{content, contents, display, info, stated, walk, Found};
use super::{Malformed, Source, MAX_CONTENT_BYTES};
use crate::api::schema::{FormatInfo, InfoRow};

/// The app's folder in the name of its own `Info.plist`, which sits at
/// `Payload/<name>.app/Info.plist` and no deeper.
pub(super) fn app_folder(name: &[u8]) -> Option<&[u8]> {
    let folder = name.strip_suffix(b"/Info.plist")?;
    let app = folder.strip_prefix(b"Payload/")?;
    (app.len() > b".app".len() && app.ends_with(b".app") && !app.contains(&b'/')).then_some(folder)
}

pub(in crate::file_info) fn read(source: &mut Source) -> Result<FormatInfo, Malformed> {
    let mut app: Option<(Vec<u8>, Found)> = None;
    let total = walk(source, |entry, place| {
        let Some(folder) = app_folder(entry.stored) else {
            return Ok(());
        };
        // The first app is the one told, and of two entries with one name the
        // later one counts.
        match &mut app {
            None => app = Some((folder.to_owned(), Found::new(entry, place)?)),
            Some((known, list)) if known == folder => *list = Found::new(entry, place)?,
            Some(_) => {}
        }
        Ok(())
    })?;
    let (folder, list) = app.ok_or(Malformed)?;
    let bytes = content(source, list)?;
    let tree = plist::tree(&bytes, MAX_CONTENT_BYTES as usize)?;
    let Value::Object(app) = &tree.value else {
        return Err(Malformed);
    };
    let text = |key: &str| match app.get(key) {
        Some(Value::String(text)) => Some(display(text.as_bytes())),
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    };
    let rows = [
        ("Bundle ID", text("CFBundleIdentifier")),
        ("Version", text("CFBundleShortVersionString")),
        ("Build", text("CFBundleVersion")),
        ("Minimum iOS", text("MinimumOSVersion")),
    ];
    // What was left out of the tree could be a row that is missing.
    if tree.cut && rows.iter().any(|(_, value)| value.is_none()) {
        return Err(source.too_large());
    }
    let mut rows: Vec<_> = rows
        .into_iter()
        .map(|(label, value)| InfoRow::new(label, stated(value)))
        .collect();
    rows.extend(profile_rows(source, &folder)?);
    rows.push(contents(total));
    Ok(info("iOS package", rows))
}

/// What the profile in the app's folder states: the team, and when it expires.
/// A package without one, as from the store, has no such rows.
fn profile_rows(source: &mut Source, folder: &[u8]) -> Result<Vec<InfoRow>, Malformed> {
    let name = [folder, b"/embedded.mobileprovision"].concat();
    let mut profile = None;
    walk(source, |entry, place| {
        if entry.stored == name {
            profile = Some(Found::new(entry, place)?);
        }
        Ok(())
    })?;
    let Some(profile) = profile else {
        return Ok(Vec::new());
    };
    let message = content(source, profile)?;
    mobileprovision::embedded_rows(source, &message)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{file, rows, source, zip_of};
    use super::*;

    #[test]
    fn an_app_is_named_by_the_list_at_its_own_top() {
        for (name, folder) in [
            ("Payload/A.app/Info.plist", Some("Payload/A.app")),
            ("Payload/.app/Info.plist", None),
            ("Payload/A.app/B.app/Info.plist", None),
            ("Payload/A/Info.plist", None),
            ("Payload/A.app/InfoPlist", None),
            ("A.app/Info.plist", None),
        ] {
            let found = app_folder(name.as_bytes());
            assert_eq!(found, folder.map(str::as_bytes), "{name}");
        }
    }

    fn list(id: &str) -> Vec<u8> {
        format!("<plist><dict><key>CFBundleIdentifier</key>{id}</dict></plist>").into_bytes()
    }

    #[test]
    fn the_first_app_is_told_by_the_last_entry_of_its_name() {
        const NAME: &str = "Payload/A.app/Info.plist";
        let [old, other, new] =
            ["old", "other", "new"].map(|id| list(&format!("<string>{id}</string>")));
        let files = [
            file(NAME, &old),
            file("Payload/B.app/Info.plist", &other),
            file(NAME, &new),
        ];
        let info = read(&mut source(zip_of(&files, b""))).unwrap();
        assert_eq!(
            rows(&info),
            [
                "Bundle ID: new",
                "Version: not stated",
                "Build: not stated",
                "Minimum iOS: not stated",
                "Contents: 3 entries",
            ]
        );
    }

    #[test]
    fn a_list_that_is_no_dictionary_is_malformed() {
        let files = [file("Payload/A.app/Info.plist", b"<plist><array/></plist>")];
        assert_eq!(read(&mut source(zip_of(&files, b""))), Err(Malformed));
    }
}
