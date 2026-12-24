use base64::{engine::general_purpose::STANDARD, Engine as _};

use super::preview_kinds::fixtures as archives;
use super::*;

const CHUNK_BYTES: usize = 783_360;
const MODEL_ENTRY: &[u8] = b"3D/3dmodel.model";

fn open_params(pane: &str, id: &str, accept: &[&str]) -> Value {
    json!({"pane_id":pane,"file_id":id,"preview":2,"accept":accept})
}

/// What a client that names no accepted parts gets: the kind the file had
/// before there were models, and no word of one.
fn plain(client: &mut Client<'_>, pane: &str, id: &str, kind: &str) -> Value {
    let reply = client.both(
        "pane.file.open",
        json!({"pane_id":pane,"file_id":id,"preview":2}),
    );
    let file = &result(&reply)["file"];
    let media_type = match kind {
        "text" => "text/plain",
        "archive" => "application/zip",
        "image" => "image/png",
        _ => "application/octet-stream",
    };
    assert_eq!(file["kind"], kind, "{reply}");
    assert_eq!(file["media_type"], media_type, "{reply}");
    assert_eq!(file.get("model"), None, "{reply}");
    reply
}

fn accepting(client: &mut Client<'_>, pane: &str, id: &str) -> Value {
    client.both("pane.file.open", open_params(pane, id, &["model"]))
}

fn binary_stl(triangles: u32) -> Vec<u8> {
    // Exporters commonly begin the free-form header with the ASCII keyword.
    let mut bytes = b"solid exported".to_vec();
    bytes.resize(80, b' ');
    bytes.extend(triangles.to_le_bytes());
    for index in 0..triangles {
        let height = index as f32;
        for value in [
            0.0, 0.0, 1.0, 0.0, 0.0, height, 1.0, 0.0, height, 0.0, 1.0, height,
        ] {
            bytes.extend(f32::to_le_bytes(value));
        }
        bytes.extend([0; 2]);
    }
    bytes
}

fn binary_ply(comments: usize) -> Vec<u8> {
    let mut bytes = b"ply\nformat binary_little_endian 1.0\n".to_vec();
    bytes.extend("comment made by a tool\n".repeat(comments).bytes());
    bytes.extend(
        b"element vertex 3\nproperty float x\nproperty float y\nproperty float z\n\
        element face 1\nproperty list uchar int vertex_indices\nend_header\n",
    );
    for value in [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
        bytes.extend(f32::to_le_bytes(value));
    }
    bytes.push(3);
    for index in 0..3_i32 {
        bytes.extend(index.to_le_bytes());
    }
    bytes
}

fn glb(version: u32) -> Vec<u8> {
    let mut scene = br#"{"asset":{"version":"2.0"},"buffers":[{"byteLength":36}],"bufferViews":[{"buffer":0,"byteLength":36}],"accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]}],"meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],"nodes":[{"mesh":0}],"scenes":[{"nodes":[0]}],"scene":0}"#.to_vec();
    scene.resize(scene.len().next_multiple_of(4), b' ');
    let mut bytes = b"glTF".to_vec();
    bytes.extend(version.to_le_bytes());
    bytes.extend((12 + 8 + scene.len() as u32 + 8 + 36).to_le_bytes());
    bytes.extend((scene.len() as u32).to_le_bytes());
    bytes.extend(b"JSON");
    bytes.extend(scene);
    bytes.extend(36_u32.to_le_bytes());
    bytes.extend(b"BIN\0");
    for value in [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
        bytes.extend(f32::to_le_bytes(value));
    }
    bytes
}

const ASCII_STL: &str = "solid triangle\nfacet normal 0 0 1\nouter loop\n\
    vertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\nendsolid triangle\n";
const ASCII_PLY: &str = "ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\n\
    property float y\nproperty float z\nelement face 1\n\
    property list uchar int vertex_indices\nend_header\n0 0 0\n1 0 0\n0 1 0\n3 0 1 2\n";
const OBJ: &str = "# made by a tool\r\n\r\nmtllib side.mtl\r\nv 0 0 0\r\nv 1 0 0\r\nv 0 1 0\r\n\
    f 1 2 3\r\n";
const GLTF: &str = "\n  {\"asset\":{\"version\":\"2.0\"},\"scenes\":[]}\n";

fn write_and_list(
    fixture: &NamedFileServer,
    pane: &str,
    files: &[(&str, Vec<u8>)],
) -> std::collections::HashMap<String, String> {
    for (name, bytes) in files {
        fs::write(fixture.home.join(name), bytes).unwrap();
    }
    listed(
        fixture,
        pane,
        &files.iter().map(|file| file.0).collect::<Vec<_>>(),
    )
}

/// The index alone is longer than the bytes a server sniffs, and the model
/// is the last of more entries than an archive preview lists.
fn deep_3mf() -> Vec<u8> {
    let names: Vec<_> = (0..1200)
        .map(|index| format!("Metadata/plate_{index}.png").into_bytes())
        .collect();
    let mut names: Vec<_> = names.iter().map(Vec::as_slice).collect();
    names.push(MODEL_ENTRY);
    archives::zip(&names, 0)
}

#[test]
fn named_file_models_in_binary_open_as_their_own_kind() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let types = [
        ("part.stl", binary_stl(2), "other", "model/stl"),
        ("empty.STL", binary_stl(0), "other", "model/stl"),
        ("scan.ply", binary_ply(0), "other", "model/ply"),
        // The header alone fills the sniffed bytes, which are text.
        ("header.ply", binary_ply(400), "other", "model/ply"),
        ("scene.glb", glb(2), "other", "model/gltf-binary"),
        (
            "print.3mf",
            include_bytes!("fixtures/tetrahedron.3mf").to_vec(),
            "archive",
            "model/3mf",
        ),
        ("plates.3mf", deep_3mf(), "archive", "model/3mf"),
    ];
    let files = types.each_ref().map(|case| (case.0, case.1.clone()));
    let marks = write_and_list(&fixture, &pane, &files);
    let mut client = Client::new(&fixture);
    for (name, bytes, legacy, media_type) in types {
        let id = &marks[name];
        let mut expected = plain(&mut client, &pane, id, legacy)["result"]["file"].clone();
        expected["kind"] = "model".into();
        expected["media_type"] = media_type.into();
        let reply = accepting(&mut client, &pane, id);
        assert_eq!(
            reply["result"],
            json!({"type":"pane_file","file":expected}),
            "{name}"
        );
        let chunk = client.both(
            "pane.file.chunk",
            json!({"pane_id":pane,"file_id":id,"version":expected["version"],"offset":0}),
        );
        assert_eq!(
            chunk["result"],
            json!({"type":"pane_file_chunk","offset":0,"bytes_b64":STANDARD.encode(bytes),"eof":true}),
            "{name}"
        );
    }
    let opened: Vec<_> = chunks::server_trace(&fixture)
        .into_iter()
        .filter(|event| event["event"] == "open" && event["kind"] == "model")
        .collect();
    assert_eq!(opened.len(), 14);
}

#[test]
fn named_file_models_in_text_keep_their_window_and_name_the_model() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let types = [
        ("part.stl", ASCII_STL.to_owned(), "model/stl"),
        ("scan.ply", ASCII_PLY.to_owned(), "model/ply"),
        ("shape.obj", OBJ.to_owned(), "model/obj"),
        ("scene.gltf", GLTF.to_owned(), "model/gltf+json"),
    ];
    let files = types.each_ref().map(|case| (case.0, case.1.clone().into()));
    let marks = write_and_list(&fixture, &pane, &files);
    let mut client = Client::new(&fixture);
    for (name, content, media_type) in types {
        let id = &marks[name];
        let mut expected = plain(&mut client, &pane, id, "text");
        assert_eq!(result(&expected)["text"]["content"], content, "{name}");
        expected["result"]["file"]["model"] = media_type.into();
        assert_eq!(accepting(&mut client, &pane, id), expected, "{name}");
    }

    let mut params = open_params(&pane, &marks["shape.obj"], &["model"]);
    params["place"] = json!({"before_byte":18});
    let reply = client.both("pane.file.open", params);
    assert_eq!(result(&reply)["file"]["model"], "model/obj");
    assert_eq!(result(&reply)["text"]["content"], "# made by a tool\r\n");
}

#[test]
fn named_file_obj_models_need_a_keyword_among_the_sniffed_lines() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let comment = "# a comment that fills part of the header\n";
    let near = format!("{}\nv 0 0 0\n", comment.repeat(20));
    // The window ends inside the first vertex line, so no whole line has one.
    let mut far = comment.repeat(8192 / comment.len());
    far.push_str(&"v 0 0 0 ".repeat(20));
    // The prose starts on the line that the window cuts.
    let mut cut = "v 0 0 0\n".repeat(1023);
    cut.push_str("Plain words that no line of a model starts with.\n");
    let files = [
        ("near.obj", near, Some("model/obj")),
        ("bare.obj", "v 0 0 0".to_owned(), Some("model/obj")),
        ("cut.obj", cut, Some("model/obj")),
        ("far.obj", far, None),
        ("comments.obj", comment.to_owned(), None),
        ("words.obj", "v 0 0 0\nverse one\n".to_owned(), None),
        ("shape.txt", OBJ.to_owned(), None),
    ];
    let marks = write_and_list(
        &fixture,
        &pane,
        &files.each_ref().map(|case| (case.0, case.1.clone().into())),
    );
    let mut client = Client::new(&fixture);
    for (name, _, model) in files {
        let mut expected = plain(&mut client, &pane, &marks[name], "text");
        if let Some(model) = model {
            expected["result"]["file"]["model"] = model.into();
        }
        assert_eq!(
            accepting(&mut client, &pane, &marks[name]),
            expected,
            "{name}"
        );
    }
}

#[test]
fn named_file_models_need_bytes_that_confirm_their_ending() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let mut long_stl = binary_stl(2);
    long_stl.push(0);
    let mut short_stl = binary_stl(2);
    short_stl.pop();
    let mut cut_3mf = include_bytes!("fixtures/tetrahedron.3mf").to_vec();
    cut_3mf.pop();
    // The last record of the index, the model's, declares a comment
    // of one byte that the index does not hold.
    let mut record_3mf = include_bytes!("fixtures/tetrahedron.3mf").to_vec();
    assert_eq!(record_3mf[896..900], *b"PK\x01\x02");
    record_3mf[928] = 1;
    // The index of a real package is far smaller than its comments make this.
    let mut large_names = vec![b"Metadata/plate.png".as_slice(); 20];
    large_names.push(MODEL_ENTRY);
    let large_3mf = archives::zip(&large_names, u16::MAX);
    // The sniffed bytes end inside the first word.
    let split_word = format!("{}solidly written notes\n", " ".repeat(8187));
    let files = [
        ("notes.stl", b"solidly written notes\n".to_vec(), "text"),
        ("notes.ply", b"plywood\n".to_vec(), "text"),
        ("notes.gltf", b"[1, 2]\n".to_vec(), "text"),
        ("long.stl", long_stl, "other"),
        ("short.stl", short_stl, "other"),
        ("header.stl", vec![0; 83], "other"),
        ("old.glb", glb(1), "other"),
        ("bytes.ply", b"\0ply\n".to_vec(), "other"),
        ("picture.stl", images::png(4, 3, [0; 3]), "image"),
        (
            "plain.3mf",
            archives::zip(&[b"3D/other.model", b"x/3D/3dmodel.model"], 0),
            "archive",
        ),
        ("cut.3mf", cut_3mf, "other"),
        ("record.3mf", record_3mf, "other"),
        ("large.3mf", large_3mf, "archive"),
        ("split.stl", split_word.into(), "text"),
        ("part.bin", binary_stl(2), "other"),
        ("scene.zip", deep_3mf(), "archive"),
    ];
    let marks = write_and_list(
        &fixture,
        &pane,
        &files.each_ref().map(|case| (case.0, case.1.clone())),
    );
    let mut client = Client::new(&fixture);
    let mut changed = Vec::new();
    for (name, _, kind) in files {
        let today = plain(&mut client, &pane, &marks[name], kind);
        let reply = accepting(&mut client, &pane, &marks[name]);
        if reply != today {
            changed.push((name, reply["result"]["file"].clone()));
        }
    }
    assert!(changed.is_empty(), "{changed:#?}");
}

#[test]
fn named_file_accept_ignores_unknown_words_and_older_preview_levels() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start();
    let pane = fixture.pane();
    let files = [
        ("part.stl", binary_stl(2), "other"),
        ("scan.ply", binary_ply(0), "other"),
        ("scene.glb", glb(2), "other"),
        ("print.3mf", deep_3mf(), "archive"),
        ("text.stl", ASCII_STL.into(), "text"),
        ("text.ply", ASCII_PLY.into(), "text"),
        ("shape.obj", OBJ.into(), "text"),
        ("scene.gltf", GLTF.into(), "text"),
    ];
    let marks = write_and_list(
        &fixture,
        &pane,
        &files.each_ref().map(|case| (case.0, case.1.clone())),
    );
    let mut client = Client::new(&fixture);
    for (name, _, kind) in files {
        let id = &marks[name];
        let today = plain(&mut client, &pane, id, kind);
        for accept in [&[][..], &["a_future_part"], &["Model"]] {
            assert_eq!(
                client.both("pane.file.open", open_params(&pane, id, accept)),
                today,
                "{name} with {accept:?}"
            );
        }
        assert_eq!(
            client.both(
                "pane.file.open",
                open_params(&pane, id, &["a_future_part", "model"])
            ),
            accepting(&mut client, &pane, id),
            "{name}"
        );
        assert_ne!(accepting(&mut client, &pane, id), today, "{name}");

        let level_one = client.open(&pane, id, Value::Null);
        let file = &result(&level_one)["file"];
        let legacy = if kind == "text" { "text" } else { "other" };
        assert_eq!(file["kind"], legacy, "{name}");
        assert_eq!(file.get("model"), None, "{name}");
        for level in [json!(1), Value::Null] {
            let mut params = open_params(&pane, id, &["model"]);
            params["preview"] = level;
            assert_eq!(client.both("pane.file.open", params), level_one, "{name}");
        }
    }
}

#[cfg(debug_assertions)]
#[test]
fn named_file_models_are_read_by_chunk_to_the_last_byte_within_the_ceiling() {
    let _lock = test_lock();
    let fixture = NamedFileServer::start_with(
        unique_test_dir(),
        "",
        &[("HERDR_TEST_NAMED_FILE_MAX_BYTES", "1048576")],
    );
    let pane = fixture.pane();
    let largest = (1_048_576 - 84) / 50;
    let bytes = binary_stl(largest);
    let files = [
        ("within.stl", bytes.clone()),
        ("over.stl", binary_stl(largest + 1)),
    ];
    let marks = write_and_list(&fixture, &pane, &files);
    let mut client = Client::new(&fixture);

    let reply = accepting(&mut client, &pane, &marks["within.stl"]);
    let file = &result(&reply)["file"];
    assert_eq!(file["kind"], "model");
    assert_eq!(file["exportable"], true);
    let mut received = Vec::new();
    for (offset, eof) in [(0, false), (CHUNK_BYTES, true)] {
        let reply = client.both(
            "pane.file.chunk",
            json!({"pane_id":pane,"file_id":marks["within.stl"],"version":file["version"],"offset":offset}),
        );
        assert_eq!(reply["result"]["eof"], eof, "{offset}");
        received.extend(
            STANDARD
                .decode(reply["result"]["bytes_b64"].as_str().unwrap())
                .unwrap(),
        );
    }
    assert!(received == bytes);

    let reply = accepting(&mut client, &pane, &marks["over.stl"]);
    let file = &result(&reply)["file"];
    assert_eq!(file["kind"], "model");
    assert_eq!(file["exportable"], false);
    let refused = client.both(
        "pane.file.chunk",
        json!({"pane_id":pane,"file_id":marks["over.stl"],"version":file["version"],"offset":0}),
    );
    assert_eq!(refused["error"]["code"], "file_too_large");
}
