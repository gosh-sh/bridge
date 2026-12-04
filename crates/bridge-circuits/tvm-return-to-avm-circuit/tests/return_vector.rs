use core::num::NonZeroU64;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tvm_block::{Deserializable, Message, MsgAddressExt, MsgAddressInt};
use tvm_return_to_avm_circuit::{
    public_inputs, AvmEndpoint, ReturnV1, RouteDesc, TvmEndpoint, Word,
};
use tvm_types::{read_single_root_boc, SliceData};

const BOC: &[u8] = include_bytes!("fixtures/return_v1/return.boc");
const VECTOR: &str = include_str!("fixtures/return_v1/vector.json");
const EVENT_ID: u32 = 0x21b0b275; // ABI v2 TvmReturnV1(uint256,uint64,uint32,uint64,uint256,uint256)

fn read_word(body: &mut SliceData) -> Word {
    body.get_next_bytes(32).unwrap().try_into().unwrap()
}

fn json_hex<const N: usize>(value: &Value) -> [u8; N] {
    let text = value.as_str().expect("expected a hex string");
    let mut bytes = [0; N];
    hex::decode_to_slice(text, &mut bytes).unwrap();
    bytes
}

#[test]
fn runtime_ext_out_message_matches_all_nine_public_inputs() {
    let vector: Value = serde_json::from_str(VECTOR).unwrap();
    assert_eq!(
        <Word>::from(Sha256::digest(BOC)),
        json_hex(&vector["message_file_sha256"])
    );
    let cell = read_single_root_boc(BOC).expect("one SDK-readable message cell");
    assert_eq!(
        cell.repr_hash().as_slice(),
        &json_hex::<32>(&vector["message_repr_hash"])
    );
    assert_eq!(cell.references_count(), 1);
    assert_eq!(
        cell.reference_repr_hash(0).unwrap().as_slice(),
        &json_hex::<32>(&vector["body_repr_hash"])
    );
    let message = Message::construct_from_cell(cell).expect("valid serialized TVM message");
    let route = RouteDesc {
        source_genesis: [0x11; 32],
        destination_genesis: [0x22; 32],
        source: TvmEndpoint {
            dapp: [0x33; 32],
            workchain: 0,
            account: [0x44; 32],
        },
        destination: AvmEndpoint {
            dapp: [0x55; 32],
            account: [0x66; 32],
        },
        epoch: 1,
    };
    let header = message
        .ext_out_header()
        .expect("expected v1 ext-out header");
    let MsgAddressExt::AddrExtern(ext) = &header.dst else {
        panic!("expected a tracked external address")
    };
    assert_eq!(ext.external_address.remaining_bits(), 256);
    let mut tracked = [0; 32];
    tracked[30..].copy_from_slice(&622u16.to_be_bytes());
    assert_eq!(ext.external_address.get_bytestring(0), tracked);
    let Some(MsgAddressInt::AddrStd(src)) = message.src_ref() else {
        panic!("expected addr_std sender")
    };
    assert!(src.anycast.is_none());
    assert_eq!(src.workchain_id, route.source.workchain);
    assert_eq!(src.address.get_bytestring(0), route.source.account);

    // V1 ext-out headers have no DApp field. The source DApp is part of the
    // configured endpoint and the tracked leaf in a complete C4T witness.
    let mut body = message.body().expect("event body present");
    assert_eq!(
        (body.remaining_bits(), body.remaining_references()),
        (960, 0)
    );
    assert_eq!(body.get_next_u32().unwrap(), EVENT_ID);
    assert_eq!(json_hex::<4>(&vector["event_id"]), EVENT_ID.to_be_bytes());
    let claim = ReturnV1 {
        route: read_word(&mut body),
        nonce: body.get_next_u64().unwrap(),
        asset: body.get_next_u32().unwrap(),
        amount: NonZeroU64::new(body.get_next_u64().unwrap()).unwrap(),
        recipient: AvmEndpoint {
            dapp: read_word(&mut body),
            account: read_word(&mut body),
        },
    };
    assert_eq!((body.remaining_bits(), body.remaining_references()), (0, 0));
    assert_eq!(claim.nonce.to_string(), vector["nonce"].as_str().unwrap());
    assert_eq!(u64::from(claim.asset), vector["asset"].as_u64().unwrap());
    assert_eq!(claim.amount.to_string(), vector["amount"].as_str().unwrap());
    assert_eq!(claim.recipient.dapp, json_hex(&vector["recipient_dapp"]));
    assert_eq!(
        claim.recipient.account,
        json_hex(&vector["recipient_account"])
    );
    assert_eq!(route.encode(), json_hex(&vector["route_descriptor"]));
    assert_eq!(claim.route, route.id());
    assert_eq!(route.id(), json_hex(&vector["route"]));
    assert_eq!(
        route.origin_namespace(),
        json_hex(&vector["origin_namespace"])
    );
    let normalized = json_hex(&vector["return_v1"]);
    assert_eq!(claim.encode(), normalized);
    assert_eq!(ReturnV1::decode(&normalized).unwrap(), claim);
    assert_eq!(claim.claim_hash(), json_hex(&vector["claim_hash"]));
    assert_eq!(route.spent_key(claim.nonce), json_hex(&vector["spent_key"]));
    let layer = u8::try_from(vector["anchor_layer"].as_u64().unwrap()).unwrap();
    let inputs = public_inputs(&route, &claim, layer, json_hex(&vector["anchor_root_le"])).unwrap();
    let expected = vector["public_inputs_le"].as_array().unwrap();
    assert_eq!(expected.len(), inputs.len());
    for (i, (actual, expected)) in inputs.iter().zip(expected).enumerate() {
        assert_eq!(*actual, json_hex(expected), "public input {i}");
    }
}
