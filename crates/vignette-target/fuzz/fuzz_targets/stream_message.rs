//! A WebSocket stream message: decoding never panics, and a message that decodes encodes back to
//! JSON that decodes to the same message, and encodes the same way again.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vignette_target::stream::decode_message;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    let Ok(message) = decode_message(text) else { return };
    let encoded = serde_json::to_string(&message).expect("a decoded message encodes");
    let again = decode_message(&encoded).expect("an encoded message decodes");
    assert_eq!(serde_json::to_value(&again).ok(), serde_json::to_value(&message).ok());
    assert_eq!(serde_json::to_string(&again).expect("encodes"), encoded);
});
