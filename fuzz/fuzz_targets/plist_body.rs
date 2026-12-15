//! Тела plist от телефона: разбор, описание для журнала и обратная запись.
#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = rtsp::receiver::describe_body(Some("application/x-apple-binary-plist"), data);
    let _ = rtsp::receiver::describe_body(Some("text/parameters"), data);
    if let Ok(v) = plist::Value::from_reader(Cursor::new(data)) {
        let mut out = Vec::new();
        let _ = plist::to_writer_binary(&mut out, &v);
    }
});
