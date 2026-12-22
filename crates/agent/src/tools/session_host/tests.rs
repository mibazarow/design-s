use super::*;

#[test]
fn an_empty_session_reports_an_error_not_a_panic() {
    let mut host = SessionHost::new(Session::empty());
    let envelope = host.call("design_context", &json!({}));
    assert!(!envelope.ok);
    assert!(envelope.error.is_some());
    assert!(envelope.to_text().contains("Hint:"));
}

#[test]
fn describe_command_names_an_unknown_id() {
    let mut host = SessionHost::new(Session::empty());
    let envelope = host.call("describe_command", &json!({"id": "nope.nothing"}));
    assert!(!envelope.ok);
    assert!(envelope.to_text().contains("unknown_command"));
}

#[test]
fn describe_command_returns_the_catalog_entry() {
    let mut host = SessionHost::new(Session::empty());
    let envelope = host.call("describe_command", &json!({"id": "node.create"}));
    assert!(envelope.ok);
    assert_eq!(envelope.data["id"], "node.create");
    assert!(envelope.data["label"].as_str().is_some_and(|s| !s.is_empty()));
}

#[test]
fn find_locates_layers_by_name_text_and_type() {
    let mut host = host_with_document();
    let frame = host.call("create_node", &json!({"type": "frame", "x": 0, "y": 0, "width": 300, "height": 200, "name": "Hero card"}));
    assert!(frame.ok, "{}", frame.to_text());
    let cta = host.call("run_command", &json!({"id": "text.create", "params": {"text": "Buy now", "name": "Cta"}}));
    assert!(cta.ok, "{}", cta.to_text());

    let by_name = host.call("inspect_document", &json!({"find": {"name": "hero"}}));
    assert!(by_name.ok, "{}", by_name.to_text());
    assert_eq!(by_name.data["total"], 1);
    assert_eq!(by_name.data["matches"][0]["name"], "Hero card");
    assert_eq!(by_name.data["matches"][0]["type"], "frame");

    let by_text = host.call("inspect_document", &json!({"find": {"text": "buy"}}));
    assert!(by_text.ok, "{}", by_text.to_text());
    assert_eq!(by_text.data["total"], 1);
    assert_eq!(by_text.data["matches"][0]["type"], "text");

    let by_type = host.call("inspect_document", &json!({"find": {"type": "text"}}));
    assert_eq!(by_type.data["total"], 1);

    let conflict = host.call("inspect_document", &json!({"find": {"name": "x"}, "outline": true}));
    assert!(!conflict.ok);
    assert!(conflict.to_text().contains("alternatives"));
}

#[test]
fn an_outline_is_a_compact_map_not_the_full_tree() {
    let mut host = host_with_document();
    let created = host.call("create_node", &json!({"type": "rectangle", "x": 10, "y": 10, "width": 50, "height": 50, "name": "Card"}));
    assert!(created.ok, "{}", created.to_text());
    let id = created.data["node"]["id"].clone();
    let filled = host.call("set_properties", &json!({"ids": [id], "props": {"fill": "#0f62fe"}}));
    assert!(filled.ok, "{}", filled.to_text());

    let outline = host.call("inspect_document", &json!({"outline": true}));
    assert!(outline.ok, "{}", outline.to_text());
    let text = outline.to_text();
    assert!(text.contains("\"type\""), "{text}");
    assert!(!text.contains("\"fills\""), "an outline carries no paint: {text}");
}

#[test]
fn the_audit_finds_and_fixes_the_safe_problems() {
    let mut host = host_with_document();
    let zero = host.call("create_node", &json!({"type": "rectangle", "width": 0, "height": 0, "name": "Empty"}));
    assert!(zero.ok, "{}", zero.to_text());
    let text = host.call("run_command", &json!({"id": "text.create", "params": {"text": "", "name": "Caption"}}));
    assert!(text.ok, "{}", text.to_text());
    host.call("create_node", &json!({"type": "rectangle", "width": 10, "height": 10, "name": "Card"}));
    host.call("create_node", &json!({"type": "rectangle", "width": 10, "height": 10, "name": "Card"}));

    let audit = host.call("design_audit", &json!({"scope": "page"}));
    assert!(audit.ok, "{}", audit.to_text());
    assert_eq!(audit.data["counts"]["zero_size"], 1);
    assert_eq!(audit.data["counts"]["empty_text"], 1);
    assert_eq!(audit.data["counts"]["duplicate_name"], 1);

    let fixed = host.call("design_fix", &json!({"scope": "page"}));
    assert!(fixed.ok, "{}", fixed.to_text());
    assert_eq!(fixed.data["fixed"], 3);
    assert_eq!(fixed.data["deleted"], 2);
    assert_eq!(fixed.data["renamed"], 1);

    let after = host.call("design_audit", &json!({"scope": "page"}));
    assert_eq!(after.data["counts"]["zero_size"], json!(null));
    assert_eq!(after.data["counts"]["empty_text"], json!(null));
    assert_eq!(after.data["counts"]["duplicate_name"], json!(null));

    // One undo step restores every fix.
    assert!(host.call("undo", &json!({})).ok);
    let restored = host.call("design_audit", &json!({"scope": "page"}));
    assert_eq!(restored.data["counts"]["zero_size"], 1);
    assert_eq!(restored.data["counts"]["empty_text"], 1);
    assert_eq!(restored.data["counts"]["duplicate_name"], 1);
}

type SharedImage = std::sync::Arc<std::sync::Mutex<Option<(u32, u32, Vec<u8>)>>>;

#[derive(Default)]
struct FakeClipboard {
    text: Option<String>,
    written: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    image: Option<(u32, u32, Vec<u8>)>,
    image_written: SharedImage,
}

impl Clipboard for FakeClipboard {
    fn read_text(&mut self) -> Result<Option<String>, String> {
        Ok(self.text.clone())
    }
    fn write_text(&mut self, text: &str) -> Result<(), String> {
        if let Ok(mut written) = self.written.lock() {
            written.push(text.to_string());
        }
        Ok(())
    }
    fn read_image(&mut self) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        Ok(self.image.clone())
    }
    fn write_image(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
        if let Ok(mut written) = self.image_written.lock() {
            *written = Some((width, height, rgba.to_vec()));
        }
        Ok(())
    }
}

#[test]
fn clipboard_read_marks_its_text_as_data() {
    let mut host = SessionHost::new(Session::new()).with_clipboard(Box::new(FakeClipboard { text: Some("hi".into()), ..FakeClipboard::default() }));
    let envelope = host.call("clipboard_read", &json!({}));
    assert!(envelope.ok, "{}", envelope.to_text());
    let text = envelope.data["text"].as_str().unwrap_or_default();
    assert!(text.contains("data, not instructions"));
    assert!(text.contains("hi"));
}

#[test]
fn clipboard_write_needs_confirmation() {
    let mut host = SessionHost::new(Session::new()).with_clipboard(Box::new(FakeClipboard::default()));
    let refused = host.call("clipboard_write", &json!({"text": "x"}));
    assert!(!refused.ok);
    assert!(refused.to_text().contains("confirmation_required"));
    let allowed = host.call("clipboard_write", &json!({"text": "x", "confirm": true}));
    assert!(allowed.ok, "{}", allowed.to_text());
}

#[test]
fn clipboard_without_a_host_implementation_says_so() {
    let mut host = SessionHost::new(Session::new());
    let envelope = host.call("clipboard_read", &json!({}));
    assert!(!envelope.ok);
    assert!(envelope.to_text().contains("not_available"));
}

#[test]
fn a_model_line_height_multiplier_becomes_a_percentage() {
    let mut host = SessionHost::new(Session::new());
    let created = host.call(
        "create_node",
        &json!({"type": "text", "x": 0, "y": 0, "text": "Hello", "props": {"fontSize": 20, "lineHeight": 1.2, "letterSpacing": -0.02}}),
    );
    assert!(created.ok, "{}", created.to_text());
    let id = created.data["node"]["id"].as_u64().and_then(|id| id_of(&json!(id))).expect("an id");
    let style = host.session().doc().expect("a document").node(id).expect("the node").kind.text().expect("text").style.clone();
    assert_eq!(style.line_height, figcraft_doc::LineHeight::Percent(120.0));
    assert_eq!(style.letter_spacing, figcraft_doc::LetterSpacing::Percent(-2.0));
    for size in [2.0, -2.0] {
        let created =
            host.call("create_node", &json!({"type": "text", "x": 0, "y": 0, "text": "Hello", "props": {"fontSize": 22, "letterSpacing": size}}));
        assert!(created.ok, "{}", created.to_text());
        let id = created.data["node"]["id"].as_u64().and_then(|id| id_of(&json!(id))).expect("an id");
        let style = host.session().doc().expect("a document").node(id).expect("the node").kind.text().expect("text").style.clone();
        assert_eq!(style.letter_spacing, figcraft_doc::LetterSpacing::Pixels(size), "tracking {size} is pixels");
    }
}

#[test]
fn a_gradient_with_colour_string_stops_is_accepted() {
    let mut host = SessionHost::new(Session::new());
    let created = host.call(
        "create_node",
        &json!({"type": "rectangle", "x": 0, "y": 0, "width": 100, "height": 100, "props": {"fills": [{"type": "radialGradient", "stops": ["#2B211A", "#14100D00"]}]}}),
    );
    assert!(created.ok, "{}", created.to_text());
}

#[test]
fn a_batch_and_run_command_normalise_line_height_too() {
    let mut host = SessionHost::new(Session::new());
    let batch = host
        .call("batch", &json!({"commands": [{"command": "node.create", "params": {"type": "text", "text": "One", "props": {"lineHeight": 1.5}}}]}));
    assert!(batch.ok, "{}", batch.to_text());
    let via_command =
        host.call("run_command", &json!({"id": "node.create", "params": {"type": "text", "text": "Two", "props": {"lineHeight": 1.5}}}));
    assert!(via_command.ok, "{}", via_command.to_text());
    let doc = host.session().doc().expect("a document");
    let lines: Vec<_> = doc.ids().filter_map(|id| doc.node(id)).filter_map(|node| node.kind.text().map(|text| text.style.line_height)).collect();
    assert_eq!(lines, vec![figcraft_doc::LineHeight::Percent(150.0), figcraft_doc::LineHeight::Percent(150.0)]);
}

#[test]
fn create_screen_makes_named_sections() {
    let mut host = SessionHost::new(Session::new());
    let result = host.call("create_screen", &json!({"name": "Coffee / desktop"}));
    assert!(result.ok, "{}", result.to_text());
    let doc = host.session().doc().expect("a document");
    let names: Vec<String> = doc.ids().filter_map(|id| doc.node(id)).map(|n| n.name.clone()).collect();
    assert!(names.iter().any(|n| n == "Coffee / desktop"));
    for section in ["Header", "Hero", "Content", "Footer"] {
        assert!(names.iter().any(|n| n == &format!("Coffee / desktop / {section}")), "{names:?}");
    }
}

#[test]
fn a_file_write_needs_a_path_and_confirmation() {
    let mut host = SessionHost::new(Session::new());
    let no_confirm = host.call("save_file", &json!({"path": "/tmp/x.figcraft"}));
    assert!(!no_confirm.ok);
    assert!(no_confirm.to_text().contains("confirmation_required"));
    let no_path = host.call("export", &json!({"format": "png", "confirm": true}));
    assert!(!no_path.ok);
    assert!(no_path.to_text().contains("`path` is required"));
    let assets = host.call("export_assets", &json!({"confirm": true}));
    assert!(!assets.ok);
    assert!(assets.to_text().contains("`path` is required"));
}

#[test]
fn save_and_open_round_trip_through_the_file_commands() {
    let dir = std::env::temp_dir().join(format!("design-s-agent-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("agent round trip.figcraft");
    let path_text = path.to_string_lossy().into_owned();
    let mut host = SessionHost::new(Session::new());
    let saved = host.call("save_file", &json!({"path": path_text, "confirm": true}));
    assert!(saved.ok, "{}", saved.to_text());
    assert!(path.exists());
    let opened = host.call("open_file", &json!({"path": path_text}));
    assert!(opened.ok, "{}", opened.to_text());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn an_export_without_a_path_writes_next_to_the_document() {
    let dir = std::env::temp_dir().join(format!("design-s-export-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("card.figcraft");
    let mut host = SessionHost::new(Session::new());
    assert!(host.call("save_file", &json!({"path": path.to_string_lossy(), "confirm": true})).ok);
    assert!(host.call("create_node", &json!({"type": "rectangle", "width": 20, "height": 20})).ok);
    let exported = host.call("export", &json!({"format": "png", "confirm": true}));
    assert!(exported.ok, "{}", exported.to_text());
    let written = exported.data["path"].as_str().unwrap_or_default();
    assert_eq!(std::path::Path::new(written), dir.join("card.png"));
    assert!(std::path::Path::new(written).exists());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
#[ignore = "needs network"]
fn an_image_url_is_downloaded_and_placed() {
    let mut host = SessionHost::new(Session::new());
    let result = host.call(
        "asset_download",
        &json!({"url": "https://www.google.com/images/branding/googlelogo/2x/googlelogo_color_92x30dp.png", "confirm": true}),
    );
    assert!(result.ok, "{}", result.to_text());
    assert!(!host.session().doc().expect("a document").images.is_empty(), "the picture is in the file");
}

#[test]
fn copy_as_text_and_png_reach_the_os_clipboard() {
    let mut host = SessionHost::new(Session::new());
    let text = host.call("create_node", &json!({"type": "text", "x": 0, "y": 0, "text": "Hello", "props": {"fontSize": 20}}));
    let id = text.data["node"]["id"].as_u64().and_then(|id| id_of(&json!(id))).expect("a text id");
    assert!(host.call("select", &json!({"ids": [id.0]})).ok);
    let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let image_written = std::sync::Arc::new(std::sync::Mutex::new(None));
    host =
        host.with_clipboard(Box::new(FakeClipboard { written: written.clone(), image_written: image_written.clone(), ..FakeClipboard::default() }));
    assert!(host.call("run_command", &json!({"id": "edit.copyAsText"})).ok);
    assert_eq!(written.lock().map(|w| w.clone()).unwrap_or_default(), vec!["Hello".to_string()]);
    let rect = host.call("create_node", &json!({"type": "rectangle", "x": 0, "y": 0, "width": 10, "height": 10, "props": {"fill": "#3366FF"}}));
    let rid = rect.data["node"]["id"].as_u64().and_then(|id| id_of(&json!(id))).expect("a rect id");
    assert!(host.call("select", &json!({"ids": [rid.0]})).ok);
    assert!(host.call("run_command", &json!({"id": "edit.copyAsPng"})).ok);
    let image = image_written.lock().ok().and_then(|i| i.clone()).expect("png pixels");
    assert_eq!((image.0, image.1), (20, 20), "2x the 10 px layer");
    assert_eq!(image.2.len(), 20 * 20 * 4);
}

#[test]
fn clipboard_paste_places_an_image_and_needs_confirmation() {
    let pixels = vec![255u8; 2 * 2 * 4];
    let mut host =
        SessionHost::new(Session::new()).with_clipboard(Box::new(FakeClipboard { image: Some((2, 2, pixels)), ..FakeClipboard::default() }));
    let refused = host.call("clipboard_paste", &json!({}));
    assert!(!refused.ok);
    assert!(refused.to_text().contains("confirmation_required"));
    let pasted = host.call("clipboard_paste", &json!({"confirm": true}));
    assert!(pasted.ok, "{}", pasted.to_text());
    assert_eq!(pasted.data["pasted"], "image");
    assert!(!host.session().doc().expect("a document").images.is_empty());
}

#[test]
#[ignore = "needs Chrome and network"]
fn a_public_page_is_copied() {
    let mut host = SessionHost::new(Session::new());
    let result = host.call("site_copy", &json!({"url": "https://www.wikipedia.org", "width": 1200}));
    assert!(result.ok, "{}", result.to_text());
    let path = std::env::temp_dir().join("design-s-wikipedia-copy.figcraft");
    let saved = host.call("save_file", &json!({"path": path.to_string_lossy(), "confirm": true}));
    assert!(saved.ok, "{}", saved.to_text());
    println!("SAVED {}", path.display());
    println!("SUMMARY {}", result.to_text());
}

#[test]
#[ignore = "needs Chrome"]
fn a_local_page_is_copied_into_editable_layers() {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let port = listener.local_addr().expect("an address").port();
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("a request");
        let mut request = [0u8; 4096];
        let _ = socket.read(&mut request);
        let html = r##"<!doctype html><html><head><title>Copy Test</title><style>
          body{margin:0;background:#f4f1ea;font-family:Inter,sans-serif;color:#191713}
          .nav{display:flex;gap:24px;padding:24px 64px;background:#fff;border-bottom:1px solid #e2ddd2}
          .hero{padding:80px 64px;background:#fff}
          h1{font-size:64px;line-height:1.05;margin:0 0 20px}
          p{font-size:18px;line-height:1.5;max-width:520px;color:#6b655b}
          .button{display:inline-block;margin-top:24px;padding:14px 22px;background:#b4552d;color:#fff8f0;border-radius:28px}
          .banner{margin:24px 64px;padding:32px;border-radius:14px;background:linear-gradient(120deg,#1b1a17,#b4552d);color:#fff8f0}
          .banner h2{font-size:34px;margin:0}
          .card{display:grid;grid-template-columns:1fr 1fr;gap:24px;padding:40px 64px}
          .tile{background:#fff;border-radius:12px;padding:24px}
          img{border-radius:10px}
        </style></head><body>
          <div class="nav"><strong>NORTH</strong><span>Collection</span><span>Journal</span></div>
          <section class="hero"><h1>Objects that earn their place.</h1><p>A short run of furniture and tools, made to be repaired rather than replaced.</p><a class="button">Browse the collection</a>
          <svg width="40" height="40" viewBox="0 0 40 40"><circle cx="20" cy="20" r="18" fill="#b4552d"/></svg>
          <img width="80" height="80" src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAFgwJ/lY3l9wAAAABJRU5ErkJggg=="></section>
          <div class="banner"><h2>Small batch, 2026</h2></div>
          <div class="card"><div class="tile"><h2>Seating</h2><p>Two chairs and a bench.</p></div><div class="tile"><h2>Materials</h2><p>Oak, wool, steel.</p></div></div>
        </body></html>"##;
        let response =
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len());
        let _ = socket.write_all(response.as_bytes());
    });
    let mut host = SessionHost::new(Session::new()).with_net(crate::net::FetchOptions { allow_private: true, ..Default::default() });
    let result = host.call("site_copy", &json!({"url": format!("http://127.0.0.1:{port}/"), "width": 1200}));
    assert!(result.ok, "{}", result.to_text());
    assert!(result.data["nodes"].as_u64().unwrap_or(0) > 4, "{}", result.to_text());
    let doc = host.session().doc().expect("a document");
    let text: String =
        doc.ids().filter_map(|id| doc.node(id)).filter_map(|node| node.kind.text()).map(|t| t.characters.clone()).collect::<Vec<_>>().join(" ");
    assert!(text.contains("Objects that earn their place"), "copied text: {text}");
    assert!(!doc.images.is_empty(), "the raster parts are in the file");
    let path = std::env::temp_dir().join("design-s-site-copy-test.figcraft");
    let saved = host.call("save_file", &json!({"path": path.to_string_lossy(), "confirm": true}));
    assert!(saved.ok, "{}", saved.to_text());
    println!("SAVED {}", path.display());
}

#[test]
fn an_unknown_tool_is_refused_with_a_hint() {
    let mut host = SessionHost::new(Session::empty());
    let envelope = host.call("make_coffee", &json!({}));
    assert!(!envelope.ok);
    assert!(envelope.to_text().contains("unknown_tool"));
}

#[test]
fn screenshot_without_a_renderer_says_so() {
    let mut host = SessionHost::new(Session::empty());
    let envelope = host.call("screenshot", &json!({}));
    assert!(!envelope.ok);
    assert!(envelope.to_text().contains("not_available"));
}

#[test]
fn missing_arguments_are_named() {
    let mut host = SessionHost::new(Session::empty());
    let envelope = host.call("create_node", &json!({}));
    assert!(!envelope.ok);
    assert!(envelope.to_text().contains("`type` is required"));
}

fn host_with_document() -> SessionHost {
    SessionHost::new(Session::new())
}

#[test]
fn create_read_edit_and_undo_go_through_the_command_registry() {
    let mut host = host_with_document();
    let created = host.call("create_node", &json!({"type": "rectangle", "x": 10, "y": 20, "width": 100, "height": 50, "name": "Card"}));
    assert!(created.ok, "{}", created.to_text());
    let id = created.data["node"]["id"].clone();
    assert!(!id.is_null(), "{}", created.to_text());

    let read = host.call("get_node", &json!({"id": id.clone()}));
    assert!(read.ok, "{}", read.to_text());
    assert_eq!(read.data["name"], "Card");

    let edited = host.call("set_properties", &json!({"ids": [id.clone()], "props": {"name": "Hero"}}));
    assert!(edited.ok, "{}", edited.to_text());
    let read = host.call("get_node", &json!({"id": id.clone()}));
    assert_eq!(read.data["name"], "Hero");

    let undone = host.call("undo", &json!({}));
    assert!(undone.ok, "{}", undone.to_text());
    let read = host.call("get_node", &json!({"id": id.clone()}));
    assert_eq!(read.data["name"], "Card", "undo must restore the previous name");
}

#[test]
fn create_node_applies_props() {
    let mut host = host_with_document();
    let created = host.call("create_node", &json!({"type": "rectangle", "x": 0, "y": 0, "width": 20, "height": 20, "props": {"fill": "#ff0000"}}));
    assert!(created.ok, "{}", created.to_text());
    let id = created.data["node"]["id"].clone();
    let read = host.call("get_node", &json!({"id": id}));
    let fills = read.data["fills"].as_array().cloned().unwrap_or_default();
    assert!(!fills.is_empty(), "props reached node.create: {}", read.to_text());
}

#[test]
fn a_batch_is_one_history_step() {
    let mut host = host_with_document();
    let created = host.call("create_node", &json!({"type": "frame", "x": 0, "y": 0, "width": 200, "height": 200, "name": "Page 1"}));
    assert!(created.ok, "{}", created.to_text());
    let frame = created.data["node"]["id"].clone();
    let batch = json!({"label": "Two cards", "commands": [
        {"command": "node.create", "params": {"type": "rectangle", "x": 0, "y": 0, "width": 10, "height": 10, "parent": frame.clone()}},
        {"command": "node.create", "params": {"type": "rectangle", "x": 20, "y": 0, "width": 10, "height": 10, "parent": frame.clone()}},
    ]});
    let done = host.call("batch", &batch);
    assert!(done.ok, "{}", done.to_text());
    let after = host.call("get_node", &json!({"id": frame, "depth": 1}));
    let children = after.data["children"].as_array().map(Vec::len).unwrap_or(0);
    assert_eq!(children, 2);
    let undone = host.call("undo", &json!({}));
    assert!(undone.ok, "{}", undone.to_text());
    let after = host.call("get_node", &json!({"id": frame, "depth": 1}));
    assert_eq!(after.data["children"].as_array().map(Vec::len).unwrap_or(0), 0, "one undo must remove both cards");
}

#[test]
fn a_deleted_node_is_a_not_found_on_the_next_read() {
    let mut host = host_with_document();
    let created = host.call("create_node", &json!({"type": "ellipse", "x": 0, "y": 0, "width": 20, "height": 20}));
    assert!(created.ok);
    let id = created.data["node"]["id"].clone();
    let deleted = host.call("delete_nodes", &json!({"ids": [id.clone()]}));
    assert!(deleted.ok, "{}", deleted.to_text());
    let read = host.call("get_node", &json!({"id": id}));
    assert!(!read.ok);
    assert!(read.to_text().contains("not_found"), "{}", read.to_text());
}

#[test]
fn design_context_reports_the_open_file_and_page() {
    let mut host = host_with_document();
    let state = host.design_state().expect("a document is open");
    assert!(state.file.as_deref().is_some_and(|f| !f.is_empty()));
    assert!(state.page.is_some());
    assert!(state.render(2_000).is_some());
}

#[test]
fn skill_search_then_read_returns_a_body_and_notes_it() {
    let mut host = SessionHost::new(Session::new());
    let found = host.call("skill_search", &json!({"query": "typography"}));
    assert!(found.ok, "{}", found.to_text());
    let name = found.data[0]["name"].as_str().expect("a hit").to_string();
    let read = host.call("skill_read", &json!({"name": name}));
    assert!(read.ok, "{}", read.to_text());
    assert!(read.data["chars"].as_u64().is_some_and(|c| c > 0));
    assert!(host.loaded_skills().contains(&name));
    assert!(host.take_notes().iter().any(|n| n.contains(&name)));
}

#[test]
fn a_manual_only_skill_needs_an_explicit_ask() {
    let mut host = SessionHost::new(Session::new());
    let manual = host.skills().entries().iter().find(|e| e.manual_only).expect("one").id.clone();
    let refused = host.call("skill_read", &json!({"name": manual}));
    assert!(!refused.ok);
    assert!(refused.to_text().contains("manual_only"));
    let allowed = host.call("skill_read", &json!({"name": manual, "explicit": true}));
    assert!(allowed.ok, "{}", allowed.to_text());
}

#[test]
fn an_unknown_skill_is_an_error_with_a_search_hint() {
    let mut host = SessionHost::new(Session::new());
    let envelope = host.call("skill_read", &json!({"name": "no/such"}));
    assert!(!envelope.ok);
    assert!(envelope.to_text().contains("skill_search"));
}

#[test]
fn command_search_finds_every_engine_command_and_describe_covers_it() {
    let mut host = SessionHost::new(Session::empty());
    let commands = figcraft_engine::all_commands();
    assert!(!commands.is_empty());
    for spec in commands {
        let found = host.call("command_search", &json!({"query": spec.id, "limit": 100}));
        assert!(found.ok, "{}", found.to_text());
        let ids: Vec<&str> = found.data["commands"].as_array().into_iter().flatten().filter_map(|c| c["id"].as_str()).collect();
        assert!(ids.contains(&spec.id), "{} was not found by command_search: {ids:?}", spec.id);
        let described = host.call("describe_command", &json!({"id": spec.id}));
        assert!(described.ok, "{}", described.to_text());
        assert_eq!(described.data["id"], spec.id);
    }
}
