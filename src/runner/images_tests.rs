use base64::engine::general_purpose::STANDARD;
use serde_json::json;

use super::*;
use crate::runner::transcript::read_page;

fn png(w: u32, h: u32, fill: usize) -> String {
    let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    b.extend(w.to_be_bytes());
    b.extend(h.to_be_bytes());
    b.extend(vec![7u8; fill]);
    STANDARD.encode(b)
}

fn claude_image(data: &str) -> Value {
    json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": data } })
}

fn log(lines: &[Value]) -> tempfile::NamedTempFile {
    let f = tempfile::NamedTempFile::new().unwrap();
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(f.path(), text).unwrap();
    f
}

fn call(id: &str) -> Value {
    json!({ "type": "assistant", "uuid": format!("a-{id}"), "message": { "content": [
        { "type": "tool_use", "id": id, "name": "Read", "input": { "file_path": "/x.png" } }] } })
}

fn result(id: &str, images: &[String]) -> Value {
    let content: Vec<Value> = images.iter().map(|d| claude_image(d)).collect();
    json!({ "type": "user", "uuid": format!("u-{id}"), "message": { "content": [
        { "type": "tool_result", "tool_use_id": id, "content": content }] } })
}

#[test]
fn a_tools_pictures_are_listed_on_it_and_read_back_one_at_a_time() {
    let (a, b) = (png(640, 480, 90), png(20, 30, 91));
    let f = log(&[call("t1"), result("t1", &[a.clone(), b.clone()])]);
    let page = read_page(f.path(), None, None).unwrap();
    assert_eq!(page.items.len(), 1, "the result joins its call");
    let images = &page.items[0].images;
    assert_eq!(
        images
            .iter()
            .map(|i| (i.width, i.height))
            .collect::<Vec<_>>(),
        [(Some(640), Some(480)), (Some(20), Some(30))]
    );
    for (r, data) in images.iter().zip([a, b]) {
        let (media, got) = read(f.path(), &r.id).unwrap().unwrap();
        assert_eq!(media, "image/png");
        assert_eq!(got, data.trim_end_matches('='));
    }
}

#[test]
fn a_reference_never_gives_another_picture() {
    let f = log(&[call("t1"), result("t1", &[png(1, 1, 90)])]);
    let id = read_page(f.path(), None, None).unwrap().items[0].images[0]
        .id
        .clone();
    // The same place in another conversation's log.
    let other = log(&[call("t1"), result("t1", &[png(1, 2, 90)])]);
    assert!(read(other.path(), &id).unwrap().is_none());
    let (offset, rest) = id.split_once('-').unwrap();
    let shifted = format!("{}-{rest}", offset.parse::<u64>().unwrap() + 1);
    for bad in [&shifted, "", "0", "0-0", "x-0-y", "99999999-0-ab", "0-0-ab"] {
        assert!(read(f.path(), bad).unwrap().is_none(), "{bad}");
    }
}

#[test]
fn pictures_the_owner_attached_and_codexs_are_listed_too() {
    let data = png(8, 9, 40);
    let url = format!("data:image/png;base64,{data}");
    let f = log(&[
        json!({ "type": "user", "uuid": "u1", "message": { "content": [
            { "type": "text", "text": "look" }, claude_image(&data)] } }),
        json!({ "type": "response_item", "payload": { "type": "function_call", "call_id": "c1",
            "name": "view_image", "arguments": "{}" } }),
        json!({ "type": "response_item", "payload": { "type": "function_call_output", "call_id": "c1",
            "output": [{ "type": "input_image", "image_url": url }] } }),
        json!({ "type": "response_item", "payload": { "type": "message", "role": "user", "id": "m1",
            "content": [{ "type": "input_image", "image_url": url }] } }),
    ]);
    let page = read_page(f.path(), None, None).unwrap();
    let with: Vec<_> = page
        .items
        .iter()
        .map(|i| (i.kind.as_str(), i.images.len()))
        .collect();
    assert_eq!(with, [("user", 0), ("note", 1), ("tool", 1), ("note", 1)]);
    for i in page.items.iter().flat_map(|i| &i.images) {
        assert!(read(f.path(), &i.id).unwrap().is_some());
    }
}

#[test]
fn only_known_picture_types_are_listed() {
    let svg = json!({ "type": "image", "source": { "type": "base64", "media_type": "image/svg+xml", "data": "AAAA" } });
    let linked = json!({ "type": "image", "source": { "type": "url", "url": "https://x/y.png" } });
    let f = log(&[json!({ "type": "user", "uuid": "u", "message": { "content": [svg, linked] } })]);
    let page = read_page(f.path(), None, None).unwrap();
    assert!(page.items.iter().all(|i| i.images.is_empty()));
}

#[test]
fn a_result_on_a_line_longer_than_a_window_still_finishes_its_step() {
    let big = png(2000, 1000, 1 << 20);
    let f = log(&[call("t1"), result("t1", &[big]), call("t2")]);
    let whole = read_page(f.path(), None, None).unwrap();
    assert_eq!(whole.items.len(), 2);
    assert!(whole.items[0].done && whole.items[0].images.len() == 1);
    // Following on from the call, as a phone does.
    let after = format!("{}\n", call("t1")).len() as u64;
    let next = read_page(f.path(), Some(after), None).unwrap();
    assert_eq!((next.start, next.items[0].images.len()), (after, 1));
    let rest = read_page(f.path(), Some(next.end), None).unwrap();
    assert_eq!(rest.items[0].id, "t2");
}

#[test]
fn text_masking_never_changes_a_picture() {
    // Runs that would be masked as keys, and one that reads as `token=`.
    let nasty = format!(
        "AAAA+AKIA{}+AIza{}/eyJ{}token",
        "ABCDEFGHIJKLMNOP",
        "a".repeat(35),
        "b".repeat(40)
    );
    assert_ne!(
        crate::redact::redact_str(&nasty),
        nasty,
        "it would be masked"
    );
    let sent = wire(&nasty);
    assert_eq!(crate::redact::redact_str(&sent), sent);
    assert_eq!(sent.replace(',', ""), nasty);
}

#[test]
fn a_jpegs_size_is_after_its_other_segments() {
    let mut b = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff, 0xc4, 0, 3, 9];
    b.extend([0xff, 0xc2, 0, 11, 8, 0x02, 0x4c, 0x03, 0xda, 3, 0, 0, 0]);
    assert_eq!(dimensions(&STANDARD_NO_PAD.encode(b)), Some((986, 588)));
    assert_eq!(dimensions("not base64!"), None);
}

#[test]
fn a_sent_pictures_path_shows_as_the_picture() {
    let sent = "this looks off\n\nAttached image: /s/uploads/0123456789abcdef-30x60.jpg";
    let f = log(&[json!({ "type": "user", "uuid": "u", "message": { "content": sent } })]);
    let page = read_page(f.path(), None, None).unwrap();
    let i = &page.items[0];
    assert_eq!(
        (i.kind.as_str(), i.text.as_deref()),
        ("user", Some("this looks off"))
    );
    assert_eq!(i.images[0].id, "up-0123456789abcdef-30x60.jpg");
    assert_eq!(
        (i.images[0].width, i.images[0].height),
        (Some(30), Some(60))
    );
}
