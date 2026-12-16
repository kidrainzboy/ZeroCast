use zerocast_protocol::InputEventPayload;

use crate::InputError;

/// Encodes an [`InputEventPayload`] with `postcard` for immediate zero-batching UDP transmission.
pub fn encode_input_event(event: &InputEventPayload) -> Result<Vec<u8>, InputError> {
    postcard::to_allocvec(event).map_err(|e| InputError::Serialization(e.to_string()))
}

/// Decodes an [`InputEventPayload`] from decrypted UDP payload bytes.
pub fn decode_input_event(bytes: &[u8]) -> Result<InputEventPayload, InputError> {
    postcard::from_bytes(bytes).map_err(|e| InputError::Serialization(e.to_string()))
}
