//! The adapter against a scripted HTTP server on 127.0.0.1.

use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::thread::JoinHandle;

/// Answers one request per entry and returns "path\nbody" of each request.
fn server(answers: Vec<(u16, Vec<u8>)>) -> (Telegram, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, answer) in answers {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let path = line.split(' ').nth(1).unwrap().to_string();
            let mut length = 0;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            requests.push(format!("{path}\n{}", String::from_utf8_lossy(&body)));
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                answer.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(&answer).unwrap();
        }
        requests
    });
    (Telegram::new(&api, "SECRET"), requests)
}

fn ok(result: Value) -> (u16, Vec<u8>) {
    (
        200,
        json!({"ok": true, "result": result}).to_string().into(),
    )
}

fn refused(status: u16, description: &str) -> (u16, Vec<u8>) {
    let body = json!({"ok": false, "description": description});
    (status, body.to_string().into())
}

fn body(request: &str) -> Value {
    serde_json::from_str(request.split_once('\n').unwrap().1).unwrap()
}

fn text_update(id: i64, text: &str) -> Value {
    json!({"update_id": id, "message": {"message_id": 1, "from": {"id": 7},
        "chat": {"id": -9}, "text": text}})
}

#[test]
fn updates_become_events_and_are_confirmed_by_the_next_poll() {
    let click = json!({"update_id": 12, "callback_query": {"id": "q", "from": {"id": 7},
        "message": {"message_id": 5, "chat": {"id": -9}}, "data": "1"}});
    let (telegram, requests) = server(vec![
        ok(json!({"username": "my_bot"})),
        ok(json!([text_update(11, "hi"), click])),
        ok(json!(true)),
        refused(401, "Unauthorized"),
    ]);
    let mut events = Vec::new();
    let end = telegram.receive(&mut |inbound| events.push(inbound));
    assert_eq!(end.unwrap_err(), "Telegram: Unauthorized");
    let expected = [
        InboundEvent::Message {
            text: "hi".into(),
            files: vec![],
        },
        InboundEvent::Click {
            message: "5".into(),
            option: 1,
        },
    ];
    assert_eq!(events.len(), 2);
    for (inbound, event) in events.into_iter().zip(expected) {
        assert_eq!((&*inbound.chat, &*inbound.sender), ("-9", "7"));
        assert_eq!(inbound.event, event);
    }
    let requests = requests.join().unwrap();
    assert!(requests[1].starts_with("/botSECRET/getUpdates\n"));
    assert_eq!(body(&requests[1])["offset"], 0);
    assert!(requests[2].contains("answerCallbackQuery"));
    assert_eq!(body(&requests[3])["offset"], 13);
}

/// The gateway may start before the network is up.
#[test]
fn the_start_waits_for_telegram() {
    let (telegram, requests) = server(vec![
        (502, b"<html>Bad Gateway</html>".to_vec()),
        ok(json!({"username": "my_bot"})),
        ok(json!([text_update(11, "hi")])),
        refused(401, "Unauthorized"),
    ]);
    let mut events = 0;
    let end = telegram.receive(&mut |_| events += 1);
    assert_eq!(end.unwrap_err(), "Telegram: Unauthorized");
    assert_eq!(events, 1);
    let requests = requests.join().unwrap();
    assert!(requests[1].starts_with("/botSECRET/getMe\n"));
}

/// Waiting does not help against a wrong token.
#[test]
fn a_wrong_token_ends_the_start() {
    for status in [401, 404] {
        let (telegram, _) = server(vec![refused(status, "no such bot")]);
        let end = telegram.receive(&mut |_| ());
        assert_eq!(end.unwrap_err(), "Telegram: no such bot");
    }
}

/// Nor against a typo in the address.
#[test]
fn a_wrong_address_ends_the_start() {
    for api in ["api.telegram.org", "htps://127.0.0.1:1", "http://"] {
        let (done, end) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(Telegram::new(api, "12:SECRET").receive(&mut |_| ()));
        });
        let end = end.recv_timeout(Duration::from_secs(10));
        let error = end.expect(api).unwrap_err();
        assert!(!error.to_uppercase().contains("SECRET"), "{error}");
    }
}

#[test]
fn an_album_is_one_message_and_a_photo_its_largest_size() {
    let photo = |update: i64, album: &str, caption: Option<&str>| {
        json!({"update_id": update, "message": {"from": {"id": 7}, "chat": {"id": 7},
            "media_group_id": album, "caption": caption,
            "photo": [{"file_id": "small"}, {"file_id": format!("big{update}")}]}})
    };
    let document = json!({"update_id": 4, "message": {"from": {"id": 7}, "chat": {"id": 7},
        "document": {"file_id": "d", "file_name": "a.pdf"}}});
    let joined = json!({"update_id": 5, "message": {"from": {"id": 7}, "chat": {"id": 7},
        "new_chat_title": "x"}});
    let updates = [
        photo(1, "A", Some("look")),
        photo(2, "A", None),
        photo(3, "B", None),
        document,
        joined,
    ];
    let shown: Vec<(String, Vec<String>)> = parse_updates(&updates)
        .into_iter()
        .map(|inbound| match inbound.event {
            InboundEvent::Message { text, files } => (
                text,
                files
                    .iter()
                    .map(|f| format!("{}={}", f.name, f.id))
                    .collect(),
            ),
            event => panic!("{event:?}"),
        })
        .collect();
    let files = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    assert_eq!(
        shown,
        [
            ("look".into(), files(&["photo.jpg=big1", "photo.jpg=big2"])),
            (String::new(), files(&["photo.jpg=big3"])),
            (String::new(), files(&["a.pdf=d"])),
        ]
    );
}

#[test]
fn buttons_stand_below_the_last_part_and_refused_markup_is_sent_as_text() {
    let (telegram, requests) = server(vec![
        ok(json!({"message_id": 1})),
        ok(json!({"message_id": 2})),
    ]);
    let id = telegram.send(
        "-9",
        Outbound {
            text: &"x".repeat(5000),
            style: Style::Plain,
            buttons: &["Yes".into(), "No".into()],
        },
    );
    assert_eq!(id.unwrap(), "2");
    let requests = requests.join().unwrap();
    assert!(body(&requests[0])["reply_markup"].is_null());
    let last = body(&requests[1]);
    assert_eq!(
        last["reply_markup"]["inline_keyboard"][1][0],
        json!({"text": "No", "callback_data": "1"})
    );
    assert!(last["parse_mode"].is_null(), "plain text stays plain");

    let (telegram, requests) = server(vec![
        refused(400, "can't parse entities"),
        ok(json!({"message_id": 3})),
    ]);
    let message = Outbound {
        text: "**a**",
        style: Style::Markdown,
        buttons: &[],
    };
    assert_eq!(telegram.send("-9", message).unwrap(), "3");
    let requests = requests.join().unwrap();
    assert_eq!(body(&requests[0])["text"], "<b>a</b>");
    assert_eq!(body(&requests[1])["text"], "**a**");
}

#[test]
fn a_rate_limit_is_waited_out() {
    let limit = json!({"ok": false, "description": "Too Many Requests",
        "parameters": {"retry_after": 0}});
    let (telegram, requests) = server(vec![
        (429, limit.to_string().into()),
        ok(json!({"message_id": 1})),
    ]);
    telegram.edit("-9", "4", "text").unwrap();
    assert_eq!(requests.join().unwrap().len(), 2);
}

#[test]
fn files_go_in_both_directions() {
    let file = FileRef {
        id: "f".into(),
        name: "a".into(),
    };
    let (telegram, requests) = server(vec![
        ok(json!({"file_path": "documents/a.bin"})),
        (200, vec![0, 159, 146]),
        ok(json!({"message_id": 1})),
    ]);
    assert_eq!(telegram.download(&file).unwrap(), [0, 159, 146]);
    telegram.upload("-9", "a\"b.txt", b"content").unwrap();
    let requests = requests.join().unwrap();
    assert!(requests[1].starts_with("/file/botSECRET/documents/a.bin\n"));
    assert!(requests[2].starts_with("/botSECRET/sendDocument\n"));
    assert!(requests[2].contains("name=\"chat_id\"\r\n\r\n-9\r\n"));
    assert!(requests[2].contains("filename=\"a_b.txt\""));
    assert!(requests[2].contains("\r\n\r\ncontent\r\n--agentkit-boundary-0--"));
}

#[test]
fn the_boundary_does_not_occur_in_the_file() {
    let (boundary, _) = multipart("1", "a", b"x agentkit-boundary-0 y");
    assert_eq!(boundary, "agentkit-boundary-1");
}

#[test]
fn errors_do_not_contain_the_token() {
    // Nothing listens on the port of a closed listener.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let telegram = Telegram::new(&format!("http://127.0.0.1:{port}"), "SECRET");
    let file = FileRef {
        id: "f".into(),
        name: "a".into(),
    };
    for error in [
        telegram.poll(0, 0).unwrap_err().message,
        telegram.download(&file).unwrap_err(),
        telegram.upload("1", "a", b"x").unwrap_err(),
    ] {
        assert!(
            !error.contains("SECRET") && error.contains("<token>"),
            "{error}"
        );
    }
}

#[test]
fn a_message_is_sent_again_after_an_error_of_telegram() {
    let (telegram, requests) = server(vec![
        (502, b"<html>Bad Gateway</html>".to_vec()),
        ok(json!({"message_id": 8})),
    ]);
    let message = Outbound {
        text: "the answer",
        style: Style::Plain,
        buttons: &[],
    };
    assert_eq!(telegram.send("-9", message).unwrap(), "8");
    let requests = requests.join().unwrap();
    assert_eq!(requests[0], requests[1]);
}

#[test]
fn a_refused_message_is_not_repeated() {
    let (telegram, requests) = server(vec![refused(403, "bot was blocked by the user")]);
    let message = Outbound {
        text: "x",
        style: Style::Plain,
        buttons: &[],
    };
    assert!(telegram.send("-9", message).is_err());
    assert_eq!(requests.join().unwrap().len(), 1);
}

/// The whole patience is less than the wait Telegram asks for.
#[test]
fn a_long_wait_that_telegram_asks_for_is_kept() {
    let slow_down = json!({"ok": false, "error_code": 429, "description": "Too Many Requests",
        "parameters": {"retry_after": 3}});
    let (telegram, requests) = server(vec![
        (429, slow_down.to_string().into_bytes()),
        ok(json!({"message_id": 8})),
    ]);
    let start = std::time::Instant::now();
    let message = Outbound {
        text: "the answer",
        style: Style::Plain,
        buttons: &[],
    };
    assert_eq!(telegram.send("-9", message).unwrap(), "8");
    assert!(start.elapsed().as_secs() >= 3);
    assert_eq!(requests.join().unwrap().len(), 2);
}

/// The chat cannot handle `/stop` while it waits for the display.
#[test]
fn the_display_does_not_wait_for_telegram() {
    let bad = || (502, b"<html>Bad Gateway</html>".to_vec());
    let (telegram, requests) = server(vec![bad(), bad()]);
    assert!(telegram.edit("-9", "5", "Step 2").is_err());
    let message = Outbound {
        text: "Step 1",
        style: Style::Plain,
        buttons: &[],
    };
    assert!(telegram.send_once("-9", message).is_err());
    assert_eq!(requests.join().unwrap().len(), 2);
}

#[test]
fn a_success_that_was_cut_off_is_repeated() {
    let (telegram, requests) = server(vec![
        (200, b"{\"ok\": true, \"resu".to_vec()),
        ok(json!({"message_id": 8})),
    ]);
    let message = Outbound {
        text: "the answer",
        style: Style::Plain,
        buttons: &[],
    };
    assert_eq!(telegram.send("-9", message).unwrap(), "8");
    assert_eq!(requests.join().unwrap().len(), 2);
}

fn album_part(id: i64, text: &str) -> Value {
    json!({"update_id": id, "message": {"from": {"id": 7}, "chat": {"id": -9},
        "media_group_id": "m", "caption": text,
        "photo": [{"file_id": format!("photo {id}")}]}})
}

/// The number of files per message, and the offsets of all polls.
fn receive(answers: Vec<(u16, Vec<u8>)>) -> (Vec<(String, usize)>, Vec<Value>) {
    let mut all = vec![ok(json!({"username": "my_bot"}))];
    all.extend(answers);
    all.push(refused(401, "Unauthorized"));
    let (telegram, requests) = server(all);
    let mut events = Vec::new();
    let deliver = &mut |inbound: Inbound| match inbound.event {
        InboundEvent::Message { text, files } => events.push((text, files.len())),
        event => panic!("{event:?}"),
    };
    telegram.receive(deliver).unwrap_err();
    let requests = requests.join().unwrap();
    let offsets = requests[1..].iter().map(|r| body(r)["offset"].clone());
    (events, offsets.collect())
}

#[test]
fn an_album_can_arrive_with_several_polls() {
    let first = album_part(1, "compare these two");
    let all = json!([first, text_update(2, "hi"), album_part(3, "")]);
    let (events, offsets) = receive(vec![
        ok(json!([first])),
        // An error in between, and the message of somebody else.
        (502, b"<html>Bad Gateway</html>".to_vec()),
        ok(all.clone()),
        ok(all),
    ]);
    // Nothing is confirmed before all of it is delivered.
    assert_eq!(offsets, [0, 0, 0, 0, 4]);
    let expected = [("compare these two".to_string(), 2), ("hi".to_string(), 0)];
    assert_eq!(events, expected);
}

/// Albums that keep coming must not hold back everything else.
#[test]
fn the_wait_for_an_album_ends() {
    let updates: Vec<Value> = (1..=9).map(|id| album_part(id, "")).collect();
    let grown = (1..=4).map(|n| ok(json!(updates[..n])));
    let (events, offsets) = receive(grown.collect());
    assert_eq!(events, [(String::new(), 4)]);
    assert_eq!(offsets, [0, 0, 0, 0, 5]);
}

/// #722: two bots in one group do not take each other's commands.
#[test]
fn a_command_for_another_bot_is_not_delivered() {
    let texts = [
        "/new@other_bot",
        "/STOP@My_Bot now",
        "/stop",
        "hello @other_bot",
        "/srv/x@y is a path",
        "/new@other_bot please",
        "/new@other_bot, please",
        "/stop@my_bot!",
    ];
    let updates = texts
        .iter()
        .zip(1..)
        .map(|(text, id)| text_update(id, text));
    let (events, _) = receive(vec![ok(updates.collect())]);
    let delivered: Vec<&str> = events.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(
        delivered,
        [
            "/STOP now",
            "/stop",
            "hello @other_bot",
            "/srv/x@y is a path",
            "/stop"
        ]
    );
}
