//! Fetch binary response bodies and then wait to be notified, so that the
//! responses get replayed from the event log when the task is resumed.

use durable::{http, notify};

fn main() {
    let base: String = durable::task().data();

    let invalid_utf8 = http::get(format!("{base}/invalid-utf8"))
        .send()
        .expect("failed to fetch /invalid-utf8");
    assert_eq!(invalid_utf8.body(), b"\x89PNG\r\n\xff\x00\xfe");
    assert_eq!(
        invalid_utf8.headers()["content-disposition"].as_bytes(),
        "attachment; filename=\"é.png\"".as_bytes()
    );

    // This is valid UTF-8 but postgres is unable to store it as a JSON string.
    let nul = http::get(format!("{base}/nul"))
        .send()
        .expect("failed to fetch /nul");
    assert_eq!(nul.body(), b"a\0b");

    notify::wait();
}
