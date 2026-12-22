//! Arbitrary SCRAM-SHA-256 wire frames and stored credentials must never panic
//! the client or server parsers, nor cause unbounded iteration counts.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mercurio_scram::{ClientFirst, ScramClient, StoredCredentials};

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = text.parse::<StoredCredentials>();
    }

    let (first, second) = data.split_at(data.len() / 2);

    // Server side: arbitrary client-first and client-final frames
    if let Ok(req) = ClientFirst::parse(first) {
        let _ = req.username();
        let _ = req.binding();
        let creds = StoredCredentials::derive("secret", b"0123456789abcdef", 1);
        if let Ok((_challenge, awaiting)) = req.respond_with_nonce(&creds, "server-nonce", None) {
            let _ = awaiting.verify(second);
        }
    }

    // Client side: arbitrary server-first and server-final frames
    let mut client = ScramClient::new("alice", "secret");
    if client.start_with_nonce("client-nonce").is_ok() && client.respond(first).is_ok() {
        let _ = client.finish(second);
    }
});
