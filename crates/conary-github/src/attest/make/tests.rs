use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::Duration;

use super::*;

/// A token service on localhost answering each request with the next of
/// `answers` (status, body, and how many bytes past it its length claims,
/// for an answer cut off as it's sent), and handing back each request's line and
/// Authorization header.
fn service(
    answers: Vec<(u16, &'static str, usize)>,
) -> (String, std::thread::JoinHandle<Vec<(String, String)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/token?api-version=2.0",
        listener.local_addr().unwrap()
    );
    let served = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for (status, body, cut) in answers {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut authorization = String::new();
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some(v) = header
                    .strip_prefix("authorization: ")
                    .or(header.strip_prefix("Authorization: "))
                {
                    authorization = v.trim().to_owned();
                }
            }
            seen.push((line.trim().to_owned(), authorization));
            let mut stream = stream;
            write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len() + cut
            )
            .unwrap();
        }
        seen
    });
    (url, served)
}

#[test]
fn a_token_is_asked_for_with_its_statements_audience_and_again_when_github_says_later() {
    let s = "conary commit v1\nc0\n{}\n";
    let (url, served) = service(vec![
        (503, "{}", 0),
        (200, r#"{"value":"#, 20),
        (200, r#"{"value":"a.b.c"}"#, 0),
    ]);
    let request = Request {
        url: &url,
        bearer: "request-token",
    };
    let got = token_waiting(&request, s, Duration::from_millis(1)).unwrap();
    assert_eq!(got, "a.b.c");
    let seen = served.join().unwrap();
    // Cut off mid-answer is the network, not GitHub's word: asked again.
    assert_eq!(seen.len(), 3);
    for (line, authorization) in &seen {
        assert!(
            line.starts_with(&format!(
                "GET /token?api-version=2.0&audience={} ",
                audience(s)
            )),
            "{line}"
        );
        assert_eq!(authorization, "bearer request-token");
    }
    // Refused is refused: asked once, and the bearer isn't in what it says.
    let (url, served) = service(vec![(403, "{}", 0)]);
    let request = Request {
        url: &url,
        bearer: "request-token",
    };
    let e = token_waiting(&request, s, Duration::from_millis(1)).unwrap_err();
    assert!(!e.unavailable && e.to_string().contains("HTTP 403"), "{e}");
    assert!(!e.to_string().contains("request-token"), "{e}");
    assert_eq!(served.join().unwrap().len(), 1);
    // A whole answer that isn't a token is as wrong the next time.
    let (url, served) = service(vec![(200, "not json", 0)]);
    let request = Request {
        url: &url,
        bearer: "request-token",
    };
    let e = token_waiting(&request, s, Duration::from_millis(1)).unwrap_err();
    assert!(
        !e.unavailable && e.to_string().contains("doesn't read"),
        "{e}"
    );
    assert_eq!(served.join().unwrap().len(), 1);
}
