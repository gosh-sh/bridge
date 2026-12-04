use bridge_poseidon::poseidon_hash_bytes;
use serde_json::Value;

const VECTOR: &str =
    include_str!("../../tvm-return-to-avm-circuit/tests/fixtures/return_v1/vector.json");

fn word(field: &Value) -> [u8; 32] {
    let mut bytes = [0; 32];
    hex::decode_to_slice(field.as_str().unwrap(), &mut bytes).unwrap();
    bytes
}

#[test]
fn return_event_opens_to_the_public_layer_one_root() {
    let vector: Value = serde_json::from_str(VECTOR).unwrap();
    let history = &vector["history"];
    let source_dapp = [0x33; 32];
    let source_account = [0x44; 32];
    let message = word(&vector["message_repr_hash"]);
    assert_eq!(word(&history["message"]), message);
    let tracked = poseidon_hash_bytes(&[source_dapp, source_account, message].concat());
    assert_eq!(tracked, word(&history["tracked"]));

    let block_id = word(&history["block_id"]);
    let envelope = word(&history["envelope_hash"]);
    let mut current = poseidon_hash_bytes(&[block_id, envelope, tracked].concat());
    assert_eq!(current, word(&history["block_leaf"]));

    // The full synthetic window has one nonzero entry, DATA offset 0 at slot 2.
    let mut slot = history["slot"].as_u64().unwrap();
    assert_eq!(slot, 2);
    let siblings = history["siblings"].as_array().unwrap();
    assert_eq!(siblings.len(), 8);
    let mut empty_subtree = [0; 32];
    for sibling in siblings {
        assert_eq!(word(sibling), empty_subtree);
        let pair = if slot & 1 == 0 {
            [current, empty_subtree]
        } else {
            [empty_subtree, current]
        };
        current = poseidon_hash_bytes(&pair.concat());
        empty_subtree = poseidon_hash_bytes(&[empty_subtree, empty_subtree].concat());
        slot >>= 1;
    }
    assert_eq!(history["anchor_layer"].as_u64(), Some(1));
    assert_eq!(current, word(&history["anchor_root_le"]));
    assert_eq!(current, word(&vector["anchor_root_le"]));
    assert_eq!(current, word(&vector["public_inputs_le"][4]));
}
