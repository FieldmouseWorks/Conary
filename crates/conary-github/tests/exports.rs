//! Verifies public exports re-exported from `conary-github`:
//! `layout`, `events::hook_events`, and `Write::status` custom context support.
use conary_github::events;
use conary_github::flow::Write;
use conary_github::{Api, Tokens, layout};
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write as _};
use std::net::TcpListener;
use std::thread;

#[test]
fn layout_reexport_matches_conary_core() {
    assert_eq!(layout::WRITABLE_FILES, conary_core::layout::WRITABLE_FILES);
    assert_eq!(layout::REPLACED_FILES, conary_core::layout::REPLACED_FILES);
    assert_eq!(layout::WRITABLE_DIRS, conary_core::layout::WRITABLE_DIRS);
    assert_eq!(layout::PRIVATE_DIRS, conary_core::layout::PRIVATE_DIRS);
}

#[test]
fn hook_events_matches_conary_flow_and_has_no_duplicates() {
    let listed: Vec<&'static str> = events::hook_events().collect();
    let unique: BTreeSet<&'static str> = listed.iter().copied().collect();
    assert_eq!(listed.len(), unique.len());
    let flow_listed: BTreeSet<&'static str> = conary_flow::events::hook_events().collect();
    assert_eq!(unique, flow_listed);
    assert!(!unique.is_empty());
    assert!(!unique.contains("label"));
    assert!(!unique.contains("ping"));
}

#[test]
fn api_status_posts_configured_settled_context() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(conn.try_clone().unwrap());
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let answer = r#"{"id":1}"#;
        write!(
            conn,
            "HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        )
        .unwrap();
        serde_json::from_slice::<Value>(&body).unwrap()
    });

    let api = Api::new(&base, Tokens::given("t"));
    api.status("o/r", "h", "custom/settled", true, "ready")
        .unwrap();
    let posted = server.join().unwrap();
    assert_eq!(posted["context"], "custom/settled");
    assert_eq!(posted["state"], "success");
    assert_eq!(posted["description"], "ready");
}
