//! Wire formats for the TVM-to-AVM return statement. A verifier must bind
//! these public inputs to the TVM event and an authenticated history root.
#![no_std]
#![forbid(unsafe_code)]

use core::{fmt, num::NonZeroU64};
use sha2::{Digest, Sha256};

pub type Word = [u8; 32];
pub const RETURN_LEN: usize = 118;
pub const ROUTE_DESC_LEN: usize = 203;
pub const PUBLIC_INPUT_COUNT: usize = 9;
const TVM: u8 = 2;
const AVM: u8 = 1;
const VERSION: u8 = 1;
const RETURN_TAG: u8 = 2;

// BN254 scalar modulus r, in little-endian wire order.
const MODULUS_LE: Word = [
    0x01, 0x00, 0x00, 0xf0, 0x93, 0xf5, 0xe1, 0x43, 0x91, 0x70, 0xb9, 0x79, 0x48, 0xe8, 0x33, 0x28,
    0x5d, 0x58, 0x81, 0x81, 0xb6, 0x45, 0x50, 0xb8, 0x29, 0xa0, 0x31, 0xe1, 0x72, 0x4e, 0x64, 0x30,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TvmEndpoint {
    pub dapp: Word,
    pub workchain: i8,
    pub account: Word,
}

impl TvmEndpoint {
    fn encode(&self) -> [u8; 65] {
        let mut bytes = [0; 65];
        bytes[..32].copy_from_slice(&self.dapp);
        bytes[32] = self.workchain as u8;
        bytes[33..].copy_from_slice(&self.account);
        bytes
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AvmEndpoint {
    pub dapp: Word,
    pub account: Word,
}

impl AvmEndpoint {
    fn validate_recipient(&self) -> Result<(), StatementError> {
        if self.dapp == [0; 32] || self.account == [0; 32] {
            return Err(StatementError::ZeroRecipientComponent);
        }
        Ok(())
    }

    fn encode(&self) -> [u8; 64] {
        let mut bytes = [0; 64];
        bytes[..32].copy_from_slice(&self.dapp);
        bytes[32..].copy_from_slice(&self.account);
        bytes
    }
}

/// One TVM emitter and one AVM destination bridge in a route epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RouteDesc {
    pub source_genesis: Word,
    pub destination_genesis: Word,
    pub source: TvmEndpoint,
    pub destination: AvmEndpoint,
    pub epoch: u32,
}

impl RouteDesc {
    pub fn encode(&self) -> [u8; ROUTE_DESC_LEN] {
        let source = self.source.encode();
        let destination = self.destination.encode();
        let mut bytes = [0; ROUTE_DESC_LEN];
        bytes[..32].copy_from_slice(&self.source_genesis);
        bytes[32..64].copy_from_slice(&self.destination_genesis);
        bytes[64..66].copy_from_slice(&[TVM, AVM]);
        bytes[66..68].copy_from_slice(&(source.len() as u16).to_le_bytes());
        bytes[68..133].copy_from_slice(&source);
        bytes[133..135].copy_from_slice(&(destination.len() as u16).to_le_bytes());
        bytes[135..199].copy_from_slice(&destination);
        bytes[199..].copy_from_slice(&self.epoch.to_le_bytes());
        bytes
    }

    pub fn id(&self) -> Word {
        sha256(&[b"ANBR/ROUTE1", &self.encode()])
    }

    pub fn origin_namespace(&self) -> Word {
        sha256(&[
            b"ANBR/ORIGIN1",
            &self.source_genesis,
            &[TVM],
            &self.source.encode(),
        ])
    }

    /// The emitter allocates nonces globally across routes and assets.
    pub fn spent_key(&self, nonce: u64) -> Word {
        sha256(&[
            b"ANBR/SPENT1",
            &self.origin_namespace(),
            &nonce.to_le_bytes(),
        ])
    }
}

/// Normalized return message extracted from a TVM event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReturnV1 {
    pub route: Word,
    pub nonce: u64,
    pub asset: u32,
    pub amount: NonZeroU64,
    pub recipient: AvmEndpoint,
}

impl ReturnV1 {
    pub fn encode(&self) -> [u8; RETURN_LEN] {
        let mut bytes = [0; RETURN_LEN];
        bytes[..2].copy_from_slice(&[VERSION, RETURN_TAG]);
        bytes[2..34].copy_from_slice(&self.route);
        bytes[34..42].copy_from_slice(&self.nonce.to_le_bytes());
        bytes[42..46].copy_from_slice(&self.asset.to_le_bytes());
        bytes[46..54].copy_from_slice(&self.amount.get().to_le_bytes());
        bytes[54..].copy_from_slice(&self.recipient.encode());
        bytes
    }

    pub fn decode(input: &[u8]) -> Result<Self, StatementError> {
        let bytes: &[u8; RETURN_LEN] = input.try_into().map_err(|_| StatementError::Length)?;
        if bytes[..2] != [VERSION, RETURN_TAG] {
            return Err(StatementError::Header);
        }
        let amount = u64::from_le_bytes(bytes[46..54].try_into().unwrap());
        let recipient = AvmEndpoint {
            dapp: bytes[54..86].try_into().unwrap(),
            account: bytes[86..118].try_into().unwrap(),
        };
        recipient.validate_recipient()?;
        Ok(Self {
            route: bytes[2..34].try_into().unwrap(),
            nonce: u64::from_le_bytes(bytes[34..42].try_into().unwrap()),
            asset: u32::from_le_bytes(bytes[42..46].try_into().unwrap()),
            amount: NonZeroU64::new(amount).ok_or(StatementError::ZeroAmount)?,
            recipient,
        })
    }

    pub fn claim_hash(&self) -> Word {
        sha256(&[b"ANBR/RETURN1", &self.encode()])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatementError {
    Length,
    Header,
    ZeroAmount,
    ZeroRecipientComponent,
    RouteMismatch,
    Layer,
    NoncanonicalRoot,
}

impl fmt::Display for StatementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Length => "ReturnV1 must contain exactly 118 bytes",
            Self::Header => "invalid ReturnV1 version or direction",
            Self::ZeroAmount => "return amount must be positive",
            Self::ZeroRecipientComponent => "recipient DApp and account must both be nonzero",
            Self::RouteMismatch => "return does not match the configured route",
            Self::Layer => "anchor layer must be in 1..=10",
            Self::NoncanonicalRoot => "anchor root must be a canonical little-endian BN254 scalar",
        })
    }
}

fn sha256(parts: &[&[u8]]) -> Word {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

fn limbs(digest: &Word) -> [Word; 2] {
    // Each digest half already is the byte representation of its LE u128.
    let mut words = [[0; 32]; 2];
    words[0][..16].copy_from_slice(&digest[..16]);
    words[1][..16].copy_from_slice(&digest[16..]);
    words
}

fn small_word(value: u8) -> Word {
    let mut word = [0; 32];
    word[0] = value;
    word
}

/// Encode [tag, route0, route1, layer, root, claim0, claim1, spent0, spent1]
/// as canonical little-endian Fr words. The caller supplies its registered
/// route and must check (layer, root) against its accepted checkpoint window.
pub fn public_inputs(
    route: &RouteDesc,
    claim: &ReturnV1,
    layer: u8,
    root_le: Word,
) -> Result<[Word; PUBLIC_INPUT_COUNT], StatementError> {
    claim.recipient.validate_recipient()?;
    if route.id() != claim.route {
        return Err(StatementError::RouteMismatch);
    }
    if !(1..=10).contains(&layer) {
        return Err(StatementError::Layer);
    }
    if root_le.iter().rev().cmp(MODULUS_LE.iter().rev()).is_ge() {
        return Err(StatementError::NoncanonicalRoot);
    }
    let [route0, route1] = limbs(&claim.route);
    let [claim0, claim1] = limbs(&claim.claim_hash());
    let [spent0, spent1] = limbs(&route.spent_key(claim.nonce));
    Ok([
        small_word(RETURN_TAG),
        route0,
        route1,
        small_word(layer),
        root_le,
        claim0,
        claim1,
        spent0,
        spent1,
    ])
}
