//! The shared conformance vectors for the 1:1 `IDFON-LIVE/1` control. The
//! Swift codec in IdfonShared runs the same file.

use idfon_protocol::live_control::LiveControl;
use serde_json::Value;

#[test]
fn live_control_conformance_vectors() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/vectors/live-control.json"
    );
    let doc: Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("vectors")).expect("json");
    let vectors = doc["vectors"].as_array().expect("vectors array");
    assert!(vectors.len() >= 20, "the vector file lost cases");
    for vector in vectors {
        let name = vector["name"].as_str().expect("name");
        let wire = vector["wire"].as_str().expect("wire");
        let decoded = LiveControl::decode(wire);
        if vector["control"].is_null() {
            assert_eq!(decoded, None, "{name}: not a 1:1 control");
            continue;
        }
        let expected: LiveControl = serde_json::from_value(vector["control"].clone())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(decoded.as_ref(), Some(&expected), "{name}: decode");
        if vector["canonical"].as_bool().unwrap_or(false) {
            assert_eq!(expected.encode(), wire, "{name}: encode");
        }
    }
}
