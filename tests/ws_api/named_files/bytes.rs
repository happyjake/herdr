use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::os::unix::fs::{symlink, FileExt as _};

use super::*;

const PAGE: usize = 65_536;

fn read(client: &mut Client<'_>, pane: &str, id: &str, version: &str, range: Value) -> Value {
    let mut params = json!({"pane_id":pane,"file_id":id,"version":version});
    params
        .as_object_mut()
        .unwrap()
        .extend(range.as_object().unwrap().clone());
    client.both("pane.file.bytes", params)
}

fn opened_version(client: &mut Client<'_>, pane: &str, id: &str) -> String {
    let reply = client.open(pane, id, Value::Null);
    result(&reply)["file"]["version"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn pattern(start: u64, len: usize) -> Vec<u8> {
    (start..start + len as u64)
        .map(|index| ((index / 251) ^ index) as u8)
        .collect()
}

#[test]
fn named_file_bytes_serve_any_range_of_a_file_over_the_export_ceiling() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let pong = fixture.request("ping", json!({}));
    let limits = &pong["result"]["capabilities"]["named_files"];
    assert_eq!(limits["bytes"], PAGE);

    // Sparse, with a pattern only where the reads land.
    let size = limits["max_bytes"].as_u64().unwrap() + 150_001;
    let middle = size / 2 + 1;
    let last = size - 1_234;
    let file = fs::File::create(fixture.home.join("large.bin")).unwrap();
    file.set_len(size).unwrap();
    for (start, len) in [
        (0, 2 * PAGE),
        (middle, 2 * PAGE),
        (size - 2 * PAGE as u64, 2 * PAGE),
    ] {
        file.write_all_at(&pattern(start, len), start).unwrap();
    }
    let marks = listed(&fixture, &pane, &["large.bin"]);
    let id = &marks["large.bin"];
    let mut client = Client::new(&fixture);
    let version = opened_version(&mut client, &pane, id);
    let traced = client.trace().len();

    for (offset, length, returned) in [
        (0, None, PAGE),
        (1, Some(17), 17),
        (middle, Some(4096), 4096),
        (middle, None, PAGE),
        (middle, Some(PAGE as u64 + 1), PAGE),
        (middle, Some(u64::MAX), PAGE),
        (middle, Some(0), 0),
        (last, Some(4096), 1_234),
        (last, None, 1_234),
        (size, Some(4096), 0),
        (size + 1, None, 0),
        (u64::MAX, Some(u64::MAX), 0),
    ] {
        let mut range = json!({"offset":offset});
        if let Some(length) = length {
            range["length"] = length.into();
        }
        let reply = read(&mut client, &pane, id, &version, range.clone());
        let bytes = if returned == 0 {
            Vec::new()
        } else {
            pattern(offset, returned)
        };
        assert!(
            reply["result"]
                == json!({
                    "type":"pane_file_bytes","offset":offset,"size":size,
                    "bytes_b64":STANDARD.encode(bytes)
                }),
            "{range}: offset {} size {} error {}",
            reply["result"]["offset"],
            reply["result"]["size"],
            reply["error"]
        );
    }
    assert_eq!(client.trace().len(), traced, "a byte read wrote a trace");

    let chunk = client.both(
        "pane.file.chunk",
        json!({"pane_id":pane,"file_id":id,"version":version,"offset":0}),
    );
    assert_eq!(chunk["error"]["code"], "file_too_large");
}

#[test]
fn named_file_bytes_judge_the_file_again_on_every_request() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let names = [
        "rewritten.dat",
        "replaced.dat",
        "redirected.dat",
        "outside.dat",
        "gone.dat",
        "policy.dat",
        "off.dat",
    ];
    for name in names {
        fs::write(fixture.home.join(name), "fixture\n").unwrap();
    }
    fs::create_dir(fixture.home.join(".ssh")).unwrap();
    fs::write(fixture.home.join(".ssh/report.dat"), "fixture\n").unwrap();
    let marks = listed(&fixture, &pane, &names);
    let mut client = Client::new(&fixture);

    let swap = |name: &str, target: &Path| {
        let path = fixture.home.join(name);
        fs::remove_file(&path).unwrap();
        symlink(target, path).unwrap();
    };
    for (name, code) in [
        ("rewritten.dat", "file_changed"),
        ("replaced.dat", "file_changed"),
        ("redirected.dat", "file_refused"),
        ("outside.dat", "file_refused"),
        ("gone.dat", "file_gone"),
        ("policy.dat", "file_refused"),
        ("off.dat", "named_files_off"),
    ] {
        let id = &marks[name];
        let path = fixture.home.join(name);
        let version = opened_version(&mut client, &pane, id);
        let range = json!({"offset":3,"length":4});
        let control = read(&mut client, &pane, id, &version, range.clone());
        assert_eq!(
            control["result"]["bytes_b64"],
            STANDARD.encode("ture"),
            "{name}: {control}"
        );
        match name {
            "rewritten.dat" => fs::write(&path, "another length\n").unwrap(),
            "replaced.dat" => {
                let replacement = fixture.home.join("replacement.dat");
                fs::write(&replacement, "fixture\n").unwrap();
                fs::rename(replacement, &path).unwrap();
            }
            "redirected.dat" => swap(name, &fixture.home.join(".ssh/report.dat")),
            "outside.dat" => swap(name, Path::new("/etc/hosts")),
            "gone.dat" => fs::remove_file(&path).unwrap(),
            "policy.dat" => fixture.reload("extra_secrets = ['policy.dat']\n"),
            _ => fixture.reload("enabled = false\n"),
        }

        let before = client.trace().len();
        let refused = read(&mut client, &pane, id, &version, range);
        assert_eq!(refused["error"]["code"], code, "{name}: {refused}");
        let opened = client.open(&pane, id, Value::Null);
        let events = client.trace();
        assert_eq!(events.len(), before + 4, "{name}");
        assert_eq!(events[before]["outcome"], code, "{name}");
        if code == "file_changed" {
            // The file itself is still handed over, at its new version.
            assert_ne!(result(&opened)["file"]["version"], version, "{name}");
        } else {
            assert_eq!(refused, opened, "{name}");
        }
    }

    fixture.reload("");
    let unknown = read(
        &mut client,
        &pane,
        "f_unlisted",
        "v_any",
        json!({"offset":0}),
    );
    assert_eq!(unknown["error"]["code"], "file_unknown", "{unknown}");
}
