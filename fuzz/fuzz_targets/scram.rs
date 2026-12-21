//! Arbitrary SCRAM-SHA-256 wire frames and stored credentials must never panic
//! the client or server parsers, nor cause unbounded iteration counts.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mercurio_scram::{ClientBinding, ScramClient, ScramServer, ServerBinding, StoredCredentials};

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = text.parse::<StoredCredentials>();
    }

    let (first, second) = data.split_at(data.len() / 2);

    // Server side: arbitrary client-first and client-final frames
    let mut server = ScramServer::new(ServerBinding::Unsupported);
    if let Ok(req) = server.receive_first(first) {
        let _ = req.username();
        if let Ok(creds) = StoredCredentials::generate("secret", 4096) {
            let (mut awaiting, _challenge) = req.challenge(&creds);
            let _ = awaiting.finish(second);
        }
    }

    // Client side: arbitrary server-first and server-final frames
    let mut client = ScramClient::new("alice", "secret", ClientBinding::Unsupported);
    if client.start().is_ok() && client.respond(first).is_ok() {
        let _ = client.finish(second);
    }
});
