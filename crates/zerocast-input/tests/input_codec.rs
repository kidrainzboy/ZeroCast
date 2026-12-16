use zerocast_input::{decode_input_event, encode_input_event};
use zerocast_protocol::InputEventPayload;

#[test]
fn input_event_roundtrip_all_variants() {
    let cases = [
        InputEventPayload::MouseMoveRel { dx: -14, dy: 27 },
        InputEventPayload::MouseMoveAbs {
            x_norm: 32768,
            y_norm: 16384,
        },
        InputEventPayload::MouseButton {
            button: 0,
            pressed: true,
        },
        InputEventPayload::MouseWheel {
            delta_x: 0,
            delta_y: 120,
        },
        InputEventPayload::KeyScancode {
            scancode: 0x1E,
            extended: false,
            pressed: true,
        },
        InputEventPayload::KeyScancode {
            scancode: 0x48,
            extended: true,
            pressed: false,
        },
    ];

    for evt in cases {
        let bytes = encode_input_event(&evt).unwrap();
        let decoded = decode_input_event(&bytes).unwrap();
        assert_eq!(evt, decoded);
    }
}
