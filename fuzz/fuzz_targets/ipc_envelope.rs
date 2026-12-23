#![no_main]

use afflux_ipc::{
    BrowserEvent, BrowserResponsePayload, DEFAULT_MAX_FRAME_SIZE, Envelope, read_json,
};
use libfuzzer_sys::fuzz_target;
use std::cell::RefCell;
use std::io::Cursor;

thread_local! {
    static RT: RefCell<tokio::runtime::Runtime> = RefCell::new(
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build fuzz runtime"),
    );
}

fuzz_target!(|data: &[u8]| {
    // 1. Direct JSON envelope parsing
    let _ = serde_json::from_slice::<Envelope>(data);

    // 2. Framed 4-byte LE decoding + browser-safe projection must never panic
    RT.with(|rt| {
        let mut cursor = Cursor::new(data);
        if let Ok(Some(env)) = rt
            .borrow()
            .block_on(read_json::<_, Envelope>(&mut cursor, DEFAULT_MAX_FRAME_SIZE))
        {
            match env {
                Envelope::Response { payload, .. } => {
                    let safe = BrowserResponsePayload::from(&payload);
                    let _ = serde_json::to_vec(&safe);
                }
                Envelope::Event { event, .. } => {
                    let safe = BrowserEvent::from(&event);
                    let _ = serde_json::to_vec(&safe);
                }
                Envelope::Request { command, .. } => {
                    let _ = afflux_ipc::is_allowed_for_nmh(&command);
                }
            }
        }
    });
});
