use base64::{engine::general_purpose::STANDARD, Engine as _};

use super::*;

fn narrow_server() -> NamedFileServer {
    NamedFileServer::start_with(unique_test_dir(), "[server]\nheadless_cols = 61\n", &[])
}

fn marks(fixture: &NamedFileServer, pane: &str) -> Vec<Value> {
    let reply = fixture.request(
        "pane.read",
        json!({"pane_id":pane,"source":"recent_unwrapped","format":"ansi","named_files":true}),
    );
    let read = &reply["result"]["read"];
    assert_eq!(read["cols"], 60, "{reply}");
    read["files"].as_array().unwrap().clone()
}

fn read_id<'a>(marks: &'a [Value], parts: &[&str]) -> &'a str {
    marks
        .iter()
        .find(|mark| {
            let actual = mark["parts"].as_array().unwrap();
            actual.len() == parts.len()
                && actual
                    .iter()
                    .zip(parts)
                    .all(|(part, text)| part["text"] == *text)
        })
        .unwrap_or_else(|| panic!("missing {parts:?} in {marks:?}"))["id"]
        .as_str()
        .unwrap()
}

fn contents(fixture: &NamedFileServer, name: &str, bytes: &[u8]) {
    let path = fixture.home.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn export_params(pane: &str, id: &str, file: &Value) -> Value {
    json!({"pane_id":pane, "file_id":id, "version":file["version"], "offset":0})
}

fn assert_export(client: &mut Client<'_>, params: Value, expected: &[u8]) {
    let reply = client.both("pane.file.chunk", params);
    let chunk = &reply["result"];
    assert_eq!(chunk["type"], "pane_file_chunk", "{reply}");
    assert_eq!(chunk["offset"], 0);
    assert_eq!(chunk["eof"], true);
    assert_eq!(
        STANDARD
            .decode(chunk["bytes_b64"].as_str().unwrap())
            .unwrap(),
        expected
    );
}

#[test]
fn named_file_wrapped_text_keeps_spelling_and_exports_exact_bytes() {
    let _lock = test_lock();
    let fixture = narrow_server();
    let pane = fixture.pane();
    let bytes = b"Heading\nWrapped report text.\n";
    contents(&fixture, "right/report.md.tail.txt", bytes);
    contents(&fixture, "left/report.md.tail.txt", b"lexical decoy");
    contents(&fixture, "right/report.md", b"first fragment");
    contents(&fixture, "tail.txt", b"second fragment");
    contents(&fixture, ".ssh/report.md.tail.txt", b"private fixture");
    fs::create_dir(fixture.home.join("right/deep")).unwrap();
    fs::create_dir(fixture.home.join(".ssh/deep")).unwrap();
    let link = fixture.home.join("left/link");
    std::os::unix::fs::symlink("../right/deep", &link).unwrap();

    let spelling = "left/link/../report.md";
    let first = "left/link/../report.md.";
    let second = "tail.txt";
    fixture.print(
        &pane,
        &format!("\x1b[2J\x1b[H{spelling}\n\n{second}\n\n{first:>60}\n  {second}\nrows ready\n"),
    );
    let listed = marks(&fixture, &pane);
    assert_eq!(listed.len(), 3, "{listed:?}");
    let id = read_id(&listed, &[first, second]);
    assert_ne!(id, read_id(&listed, &[spelling]));
    assert_ne!(id, read_id(&listed, &[second]));
    assert_eq!(marks(&fixture, &pane), listed);

    let mut client = Client::new(&fixture);
    let opened = client.open(&pane, id, Value::Null);
    let opened = result(&opened);
    assert_eq!(opened["file"]["kind"], "text");
    assert_eq!(opened["file"]["path"], "~/right/report.md.tail.txt");
    assert_eq!(
        opened["text"]["content"],
        std::str::from_utf8(bytes).unwrap()
    );
    let params = export_params(&pane, id, &opened["file"]);
    assert_export(&mut client, params.clone(), bytes);

    // The ID keeps the original spelling, so rechecking it follows the
    // changed directory link and sees the now-refused canonical target.
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("../.ssh/deep", &link).unwrap();
    assert_eq!(
        client.open(&pane, id, Value::Null)["error"]["code"],
        "file_refused"
    );
    assert_eq!(
        client.both("pane.file.chunk", params)["error"]["code"],
        "file_refused"
    );
}

#[test]
fn named_file_wrapped_image_previews_and_exports_exact_bytes() {
    let _lock = test_lock();
    let fixture = narrow_server();
    let pane = fixture.pane();
    let bytes = include_bytes!("fixtures/interlaced.png");
    contents(&fixture, "art/landscape.png", bytes);
    let first = "art/landsca";
    let second = "pe.png";
    fixture.print(
        &pane,
        &format!("\x1b[2J\x1b[H{first:>60}\n  └─ {second}\nrows ready\n"),
    );
    let listed = marks(&fixture, &pane);
    assert_eq!(listed.len(), 1, "{listed:?}");
    let id = read_id(&listed, &[first, second]);
    let mut client = Client::new(&fixture);
    let opened = client.both(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"width_px":64}),
    );
    assert_eq!(result(&opened)["file"]["path"], "~/art/landscape.png");
    images::assert_red(&images::check_image(&opened, [8, 8], [8, 8]), 255);
    assert_export(
        &mut client,
        export_params(&pane, id, &result(&opened)["file"]),
        bytes,
    );
}

#[test]
fn named_file_wrapped_secret_spellings_are_refused() {
    let _lock = test_lock();
    let fixture = narrow_server();
    let pane = fixture.pane();
    for file in [".env", "id_rsa", ".env.example", "id_rsa.pub"] {
        contents(&fixture, file, b"fixture");
    }
    let env = "./.en";
    let key = "./id_r";
    fixture.print(
        &pane,
        &format!("\x1b[2J\x1b[H{env:>60}\n  v\n\n{key:>60}\n  sa\n\n{env:>60}\n  v.example\n\n{key:>60}\n  sa.pub\nrows ready\n"),
    );
    let listed = marks(&fixture, &pane);
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert_ne!(
        read_id(&listed, &[env, "v.example"]),
        read_id(&listed, &[key, "sa.pub"])
    );
}
