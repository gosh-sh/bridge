use core::num::NonZeroU64;
use tvm_return_to_avm_circuit::*;

fn route() -> RouteDesc {
    RouteDesc {
        source_genesis: [0x11; 32],
        destination_genesis: [0x22; 32],
        source: TvmEndpoint {
            dapp: [0x33; 32],
            workchain: -1,
            account: [0x44; 32],
        },
        destination: AvmEndpoint {
            dapp: [0x55; 32],
            account: [0x66; 32],
        },
        epoch: 0x0102_0304,
    }
}

fn claim() -> ReturnV1 {
    ReturnV1 {
        route: route().id(),
        nonce: 0x0102_0304_0506_0708,
        asset: 0x0a0b_0c0d,
        amount: NonZeroU64::new(0x1_0000_0001).unwrap(),
        recipient: AvmEndpoint {
            dapp: [0x77; 32],
            account: [0x88; 32],
        },
    }
}

fn hex_word(hex: &str) -> Word {
    assert_eq!(hex.len(), 64);
    core::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
}

#[test]
fn return_v1_and_route_match_independent_sha256_vectors() {
    let route = route();
    let claim = claim();
    assert_eq!(
        route.id(),
        hex_word("d13b259665604cce2b6d45058678483a93b8f222b4a9d09564dc084d144c8e99")
    );
    assert_eq!(
        route.origin_namespace(),
        hex_word("818953fb7eed5479ac960c22af298d21d87b47a3b6d248cfc1498dc2f1619605")
    );
    assert_eq!(
        route.spent_key(claim.nonce),
        hex_word("5cc02923a76dbd7065c38a2fd6cd31c6809ff7132155550596d8cb40ec52a55a")
    );
    assert_eq!(
        claim.claim_hash(),
        hex_word("0b548f2451a3b1502698ef6fa975915eb7389e4b73e8e93377d13f2f014f8eac")
    );
    let bytes = claim.encode();
    assert_eq!(
        &bytes[34..54],
        &[8, 7, 6, 5, 4, 3, 2, 1, 13, 12, 11, 10, 1, 0, 0, 0, 1, 0, 0, 0]
    );
    assert_eq!(ReturnV1::decode(&bytes), Ok(claim));
    let max = ReturnV1 {
        nonce: u64::MAX,
        amount: NonZeroU64::MAX,
        asset: u32::MAX,
        ..claim
    };
    assert_eq!(ReturnV1::decode(&max.encode()), Ok(max));
}

#[test]
fn decode_exactly_one_return_with_positive_amount() {
    let mut bytes = claim().encode();
    assert_eq!(ReturnV1::decode(&bytes[..117]), Err(StatementError::Length));
    assert_eq!(ReturnV1::decode(&[0; 119]), Err(StatementError::Length));
    bytes[1] = 1;
    assert_eq!(ReturnV1::decode(&bytes), Err(StatementError::Header));
    bytes[1] = 2;
    bytes[0] = 2;
    assert_eq!(ReturnV1::decode(&bytes), Err(StatementError::Header));
    bytes[0] = 1;
    bytes[46..54].fill(0);
    assert_eq!(ReturnV1::decode(&bytes), Err(StatementError::ZeroAmount));
}

#[test]
fn public_inputs_preserve_every_digest_byte_in_two_le_words() {
    let route = route();
    let claim = claim();
    let root = [0x12; 32];
    let words = public_inputs(&route, &claim, 7, root).unwrap();
    let mut tag = [0; 32];
    tag[0] = 2;
    let mut layer = [0; 32];
    layer[0] = 7;
    assert_eq!((words[0], words[3], words[4]), (tag, layer, root));
    for (i, digest) in [
        (1, route.id()),
        (5, claim.claim_hash()),
        (7, route.spent_key(claim.nonce)),
    ] {
        assert_eq!(&words[i][..16], &digest[..16]);
        assert_eq!(&words[i + 1][..16], &digest[16..]);
        assert_eq!(&words[i][16..], &[0; 16]);
        assert_eq!(&words[i + 1][16..], &[0; 16]);
    }
}

#[test]
fn amount_and_full_recipient_change_claim_but_preserve_spent_identity() {
    let claim = claim();
    let route = route();
    for mutated in [
        ReturnV1 { asset: 0, ..claim },
        ReturnV1 {
            amount: NonZeroU64::MIN,
            ..claim
        },
        ReturnV1 {
            recipient: AvmEndpoint {
                dapp: [1; 32],
                ..claim.recipient
            },
            ..claim
        },
        ReturnV1 {
            recipient: AvmEndpoint {
                account: [1; 32],
                ..claim.recipient
            },
            ..claim
        },
    ] {
        let a = public_inputs(&route, &claim, 1, [1; 32]).unwrap();
        let b = public_inputs(&route, &mutated, 1, [1; 32]).unwrap();
        assert_ne!(a[5..7], b[5..7]);
        assert_eq!(a[7..9], b[7..9]);
    }
    let changed = RouteDesc { epoch: 9, ..route };
    assert_ne!(changed.id(), route.id());
    assert_eq!(changed.spent_key(claim.nonce), route.spent_key(claim.nonce));
    assert_eq!(
        public_inputs(&changed, &claim, 1, [0; 32]),
        Err(StatementError::RouteMismatch)
    );
    let changed = RouteDesc {
        source: TvmEndpoint {
            workchain: 0,
            ..route.source
        },
        ..route
    };
    assert_ne!(changed.spent_key(claim.nonce), route.spent_key(claim.nonce));
    assert_ne!(
        route.spent_key(claim.nonce + 1),
        route.spent_key(claim.nonce)
    );
}

#[test]
fn layers_and_bn254_scalar_are_checked_before_use() {
    let route = route();
    let claim = claim();
    let modulus = hex_word("010000f093f5e1439170b97948e833285d588181b64550b829a031e1724e6430");
    let mut last_valid = modulus;
    last_valid[0] -= 1;
    for layer in [1, 10] {
        assert_eq!(
            public_inputs(&route, &claim, layer, last_valid).unwrap()[4],
            last_valid
        );
        assert_eq!(
            public_inputs(&route, &claim, layer, modulus),
            Err(StatementError::NoncanonicalRoot)
        );
        assert_eq!(
            public_inputs(&route, &claim, layer, [0xff; 32]),
            Err(StatementError::NoncanonicalRoot)
        );
    }
    for layer in [0, 11, 255] {
        assert_eq!(
            public_inputs(&route, &claim, layer, last_valid),
            Err(StatementError::Layer)
        );
    }
}

#[test]
fn rejects_an_undeliverable_recipient_before_accepting_the_statement() {
    let claim = claim();
    for recipient in [
        AvmEndpoint {
            dapp: [0; 32],
            ..claim.recipient
        },
        AvmEndpoint {
            account: [0; 32],
            ..claim.recipient
        },
    ] {
        let invalid = ReturnV1 { recipient, ..claim };
        assert_eq!(
            ReturnV1::decode(&invalid.encode()),
            Err(StatementError::ZeroRecipientComponent)
        );
        assert_eq!(
            public_inputs(&route(), &invalid, 1, [0; 32]),
            Err(StatementError::ZeroRecipientComponent)
        );
    }
}
