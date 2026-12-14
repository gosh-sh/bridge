//! The arguments of `eccBridge.finalizeDeposit(chainId, header, txIndex,
//! receiptProof, logIndex)` for one EVM deposit.
//!
//! The bridge hashes `header`, requires the hash to be an accepted block of
//! `chainId`, proves the receipt of transaction `txIndex` against the header's
//! `receiptsRoot` and reads log `logIndex` of that receipt as the bridge's
//! `Deposit` event. [`fetch`] collects those arguments from an RPC node and
//! checks each one the way the bridge will: the header must hash to the block
//! hash, the receipts must rebuild the root, and the log must have the one
//! shape the bridge accepts. It reads receipts as plain JSON, so Arbitrum
//! receipt types (0x64–0x6a, 0x78) go through like Ethereum ones, and OP Stack
//! deposit receipts (0x7e) keep the fields their trie value carries.
//! [`DepositWitness::verify`] checks a witness that comes from anywhere, such
//! as a file, the way the bridge will, and names its deposit only then.

use alloy::{
    consensus::{Eip658Value, Receipt, ReceiptWithBloom},
    eips::eip2718::Encodable2718,
    network::{AnyReceiptEnvelope, Network},
    primitives::{keccak256, Address, Bloom, Bytes, Log, LogData, B256, U256, U64},
    providers::Provider,
    rpc::types::Header,
    trie::{proof::ProofRetainer, HashBuilder, Nibbles},
};
use serde::Deserialize;
use serde_json::json;

/// `keccak256("Deposit(uint256,address,uint256,bytes32,uint256,address)")`.
pub const DEPOSIT_TOPIC0: B256 =
    alloy::primitives::b256!("935bca73ba823197b8e5564da08c2c294de3811fc4a4cb482e6af4fd08623c0e");
/// topic0, `depositId`, `sender`.
pub const DEPOSIT_TOPICS: usize = 3;
/// `amount`, `anAccount`, `timestamp`, `token`.
pub const DEPOSIT_DATA_LEN: usize = 4 * 32;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{method}: {message}")]
    Rpc {
        method: &'static str,
        message: String,
    },
    #[error("{0} not found")]
    NotFound(String),
    #[error("transaction {0} failed: the bridge proves only a successful receipt")]
    Failed(B256),
    #[error("block {0} changed while it was read: {1}")]
    BlockChanged(B256, &'static str),
    #[error("the receipts of block {0} do not rebuild its receiptsRoot")]
    ReceiptsRoot(B256),
    #[error("the header of block {0} does not encode to its hash")]
    Header(B256),
    #[error("log {index} of transaction {tx}: {reason}")]
    NotDeposit {
        tx: B256,
        index: usize,
        reason: String,
    },
    #[error("{what} {value} does not fit the bridge's uint16")]
    TooLarge { what: &'static str, value: usize },
}

/// A receipt as `eth_getTransactionReceipt` and `eth_getBlockReceipts` return
/// it, with only the fields its trie value and its position need.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcReceipt {
    #[serde(rename = "type", default)]
    pub ty: Option<U64>,
    #[serde(default)]
    pub status: Option<U64>,
    pub cumulative_gas_used: U64,
    pub logs_bloom: Bloom,
    pub logs: Vec<RpcLog>,
    pub transaction_hash: B256,
    pub transaction_index: U64,
    pub block_hash: B256,
    #[serde(default)]
    pub deposit_nonce: Option<U64>,
    #[serde(default)]
    pub deposit_receipt_version: Option<U64>,
}

/// The EIP-2718 type of an OP Stack deposit transaction, the first of every
/// OP Stack block.
pub const OP_DEPOSIT_TX_TYPE: u8 = 0x7e;

#[derive(Clone, Debug, Deserialize)]
pub struct RpcLog {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Bytes,
}

impl RpcReceipt {
    fn succeeded(&self) -> bool {
        self.status.is_some_and(|s| s == U64::from(1))
    }

    /// The receipt-trie value: the EIP-2718 type byte unless legacy, then
    /// `rlp([status, cumulativeGasUsed, logsBloom, logs])`. An OP Stack deposit
    /// receipt that reports `depositReceiptVersion` (Canyon and later) also
    /// carries `depositNonce` and that version; Mantle reports neither.
    pub fn trie_value(&self) -> Vec<u8> {
        let value = self.base_trie_value();
        let ty = self.ty.map_or(0, |t| t.to::<u64>());
        let Some(version) = self
            .deposit_receipt_version
            .filter(|_| ty == OP_DEPOSIT_TX_TYPE as u64)
        else {
            return value;
        };
        let mut fields = &value[1..];
        let header = alloy::rlp::Header::decode(&mut fields).expect("an encoded receipt");
        let mut payload = fields[..header.payload_length].to_vec();
        alloy::rlp::Encodable::encode(
            &self.deposit_nonce.unwrap_or_default().to::<u64>(),
            &mut payload,
        );
        alloy::rlp::Encodable::encode(&version.to::<u64>(), &mut payload);
        let mut out = vec![OP_DEPOSIT_TX_TYPE];
        alloy::rlp::Header {
            list: true,
            payload_length: payload.len(),
        }
        .encode(&mut out);
        out.extend_from_slice(&payload);
        out
    }

    fn base_trie_value(&self) -> Vec<u8> {
        let logs = self
            .logs
            .iter()
            .map(|l| Log {
                address: l.address,
                data: LogData::new_unchecked(l.topics.clone(), l.data.clone()),
            })
            .collect();
        AnyReceiptEnvelope {
            inner: ReceiptWithBloom {
                receipt: Receipt {
                    status: Eip658Value::Eip658(self.succeeded()),
                    cumulative_gas_used: self.cumulative_gas_used.to(),
                    logs,
                },
                logs_bloom: self.logs_bloom,
            },
            r#type: self.ty.map_or(0, |t| t.to()),
        }
        .encoded_2718()
    }
}

/// The receipt trie over `values` (receipt-trie values in transaction order):
/// its root, and the nodes from the root down to the value at `index`.
pub fn receipt_proof(values: &[Vec<u8>], index: usize) -> (B256, Vec<Bytes>) {
    let mut leaves: Vec<(Nibbles, &[u8])> = values
        .iter()
        .enumerate()
        .map(|(i, v)| (Nibbles::unpack(alloy::rlp::encode(i)), v.as_slice()))
        .collect();
    leaves.sort_by_key(|leaf| leaf.0);
    let target = Nibbles::unpack(alloy::rlp::encode(index));
    let mut builder = HashBuilder::default().with_proof_retainer(ProofRetainer::new(vec![target]));
    for (key, value) in &leaves {
        builder.add_leaf(*key, value);
    }
    let root = builder.root();
    let nodes = builder.take_proof_nodes().matching_nodes_sorted(&target);
    (root, nodes.into_iter().map(|(_, node)| node).collect())
}

/// Refuses a log the bridge would refuse for its shape or its emitter:
/// `bridge`'s `Deposit` with three topics and four data words.
pub fn check_deposit_log(log: &RpcLog, bridge: Address) -> Result<B256, String> {
    if log.address != bridge {
        return Err(format!(
            "emitted by {}, not the bridge {bridge}",
            log.address
        ));
    }
    check_deposit_shape(log)
}

/// Refuses a log that is not a `Deposit` of the one shape the bridge reads,
/// whoever emitted it; returns its `depositId`, topic 1.
fn check_deposit_shape(log: &RpcLog) -> Result<B256, String> {
    if log.topics.first() != Some(&DEPOSIT_TOPIC0) {
        return Err("not the bridge's Deposit event".into());
    }
    if log.topics.len() != DEPOSIT_TOPICS || log.data.len() != DEPOSIT_DATA_LEN {
        return Err(format!(
            "{} topics and {} data bytes; the bridge reads {DEPOSIT_TOPICS} and {DEPOSIT_DATA_LEN}",
            log.topics.len(),
            log.data.len()
        ));
    }
    Ok(log.topics[1])
}

/// Everything `finalizeDeposit` takes, and the block it comes from.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepositWitness {
    pub chain_id: u64,
    pub block_number: u64,
    pub block_hash: B256,
    pub header: Bytes,
    pub tx_index: u16,
    pub receipt_proof: Vec<Bytes>,
    pub log_index: u16,
}

impl DepositWitness {
    /// The `finalizeDeposit` call input, in the JSON form the TVM ABI encoder
    /// takes.
    pub fn finalize_params(&self) -> serde_json::Value {
        json!({
            "chainId": self.chain_id.to_string(),
            "header": alloy::primitives::hex::encode(&self.header),
            "txIndex": self.tx_index,
            "receiptProof": self
                .receipt_proof
                .iter()
                .map(alloy::primitives::hex::encode)
                .collect::<Vec<_>>(),
            "logIndex": self.log_index,
        })
    }

    /// Bytes of header and proof nodes: the bulk of the message.
    pub fn payload_len(&self) -> usize {
        self.header.len() + self.receipt_proof.iter().map(|p| p.len()).sum::<usize>()
    }

    /// An upper bound on the gas `finalizeDeposit` spends before it accepts
    /// the message: every proof node is hashed and parsed, every byte of the
    /// receipt is walked, and every log before `logIndex` is skipped.
    ///
    /// Fitted to eccBridge 1.20.0 in tvm-debugger
    /// (`scripts/measure_finalize_gas.py`) on proofs of 3 and 7 nodes, up to
    /// 250 logs before the deposit, logs from 24 to 1,061 bytes and one of
    /// 30 KiB. eccBridge 1.22.0 measures within 500 gas of the same shapes.
    /// The estimate is at least 4% above every shape measured on either
    /// version. Of the measured
    /// shapes whose logs average 60 bytes or more, none that measures 5% under
    /// [`AN_GAS_CREDIT`] or less is sent through a wallet. Cheaper logs are:
    /// 190 to 230 logs of 24 bytes, measured 437,000 to 442,000 gas, 12–13%
    /// under the credit, are estimated over it. The gas of a log
    /// steps with the alignment of its cells, not smoothly with its size, so
    /// a linear estimate carries that slack, and the shapes it exceeds most
    /// are the cheap ones.
    ///
    /// The measurements were taken on a bridge with few accepted blocks. The
    /// lookup of the block hash costs more in a larger set: about 1,000 gas
    /// at 1,000 accepted blocks and about 100 more for each doubling, so about
    /// 2,000 at a million. The margin also covers that.
    pub fn estimated_gas(&self) -> u64 {
        55_600
            + 14_000 * self.receipt_proof.len() as u64
            + 5 * self.payload_len() as u64
            + 1_840 * u64::from(self.log_index)
    }

    /// Where the deposit can be sent, by the gas its check takes.
    pub fn gas_path(&self) -> GasPath {
        let gas = self.estimated_gas();
        if gas <= AN_GAS_CREDIT {
            GasPath::External
        } else if gas <= AN_TX_GAS_LIMIT {
            GasPath::Wallet
        } else {
            GasPath::TooMuch
        }
    }

    /// The deposit is too expensive for an external message but fits a
    /// transaction: a wallet has to send it.
    pub fn needs_wallet(&self) -> bool {
        self.gas_path() == GasPath::Wallet
    }

    /// The value, in nano-shell, a wallet attaches to pay for the check: the
    /// estimate and a quarter more, at [`AN_NANO_PER_GAS`] a gas.
    pub fn wallet_value(&self) -> u64 {
        let gas = self.estimated_gas();
        (gas + gas / 4) * AN_NANO_PER_GAS
    }

    /// Refuses a deposit the bridge could not accept as an external message:
    /// its check would run out of [`AN_GAS_CREDIT`] first.
    pub fn check_gas(&self) -> Result<(), String> {
        let gas = self.estimated_gas();
        if gas > AN_GAS_CREDIT {
            return Err(format!(
                "checking its receipt proof ({} bytes, {} nodes, log {} of its receipt) takes up \
                 to {gas} gas, over the {AN_GAS_CREDIT} an external message may spend before the \
                 bridge accepts it",
                self.payload_len(),
                self.receipt_proof.len(),
                self.log_index
            ));
        }
        Ok(())
    }

    /// Refuses a deposit the bridge could not accept even from a wallet:
    /// its check would run out of [`AN_TX_GAS_LIMIT`], the most a transaction
    /// may spend.
    pub fn check_wallet(&self) -> Result<(), String> {
        let gas = self.estimated_gas();
        if gas > AN_TX_GAS_LIMIT {
            return Err(format!(
                "checking its receipt proof ({} bytes, {} nodes, log {} of its receipt) takes up \
                 to {gas} gas, over the {AN_TX_GAS_LIMIT} a transaction may spend",
                self.payload_len(),
                self.receipt_proof.len(),
                self.log_index
            ));
        }
        Ok(())
    }

    /// Refuses a deposit whose `finalizeDeposit` message would be longer than
    /// a node takes, judged by the header and the proof nodes alone, before
    /// anything is encoded. Every message that carries the deposit, from an
    /// external sender or from a wallet, holds those bytes as they are, so
    /// their length in base64 is a lower bound of the message's: over
    /// [`MAX_MESSAGE_BASE64`] no message can carry the deposit. The bound
    /// takes the header and the nodes to be different byte strings, as they
    /// are in every witness this crate builds or verifies (each node of a
    /// receipt proof is a different level of the trie, and the header is no
    /// node): a message stores two equal cells once. Within the bound this
    /// says nothing: the encoded message is still measured, by
    /// [`check_message_size`].
    pub fn check_payload_size(&self) -> Result<(), String> {
        let at_least = self.payload_len().div_ceil(3) * 4;
        if at_least > MAX_MESSAGE_BASE64 {
            return Err(format!(
                "its header and receipt proof are {} bytes, so a message that carries them is at \
                 least {at_least} characters in base64, over the {MAX_MESSAGE_BASE64} a node \
                 accepts",
                self.payload_len()
            ));
        }
        Ok(())
    }

    pub fn deposit_log(&self) -> Option<(Address, B256)> {
        use alloy::rlp::{Decodable, Header};
        let node: Vec<Bytes> = Decodable::decode(&mut self.receipt_proof.last()?.as_ref()).ok()?;
        let [_, value] = node.as_slice() else {
            return None;
        };
        let mut v: &[u8] = value;
        if v.first().is_some_and(|b| *b < 0x80) {
            v = &v[1..];
        }
        let list = Header::decode(&mut v).ok().filter(|h| h.list)?;
        let mut fields = v.get(..list.payload_length)?;
        for _ in 0..3 {
            let f = Header::decode(&mut fields).ok()?;
            fields = fields.get(f.payload_length..)?;
        }
        let logs: Vec<Log> = Decodable::decode(&mut fields).ok()?;
        let log = logs.get(usize::from(self.log_index))?;
        Some((log.address, *log.topics().get(1)?))
    }
}

/// The deposit a witness proves, read from it by [`DepositWitness::verify`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WitnessIdentity {
    /// The chain the witness names: the bridge looks up its accepted blocks
    /// and trusted emitters under it.
    pub chain_id: u64,
    /// The contract that emitted the `Deposit` log. Whether the bridge trusts
    /// it is the bridge's state, not the witness's.
    pub emitter: Address,
    /// The log's `depositId`, its topic 1.
    pub deposit_id: U256,
}

impl DepositWitness {
    /// Checks the witness as `eccBridge.finalizeDeposit` will, all but the
    /// anchor, and only then names the deposit it proves. The header must
    /// hash to `block_hash`. The proof nodes must lead from the header's
    /// `receiptsRoot`, its sixth field, along `rlp(tx_index)` to a leaf, each
    /// node the one its parent refers to. The receipt in the leaf must be a
    /// success, and its log `log_index` a `Deposit` of the one shape the
    /// bridge reads, checked as [`check_deposit_log`] checks it, with an
    /// amount the bridge can mint (above zero, within `uint64`), a recipient,
    /// a token and an emitter.
    ///
    /// Left to the caller: whether `block_hash` is an accepted block of
    /// `chain_id`, and what depends on the bridge's state: whether it is
    /// paused, trusts the emitter and takes the token. The gas and the size
    /// of the message are [`DepositWitness::gas_path`] and
    /// [`check_message_size`].
    ///
    /// Whatever the bridge's walk refuses is refused here. So is some of what
    /// it would read, structures no Ethereum node writes: RLP that is not well
    /// formed or not in its shortest form, also in the parts of a header, node
    /// or receipt the bridge steps over or never reaches, or that has bytes
    /// past its end; a branch of other than 16 children and an empty value,
    /// or with a child of another kind; a hex-prefix flag above 3, or an even
    /// path with a nibble in its flag byte; an extension of no nibbles; a log
    /// that reaches past its list. None of them occurs under the root of a
    /// real block.
    pub fn verify(&self) -> Result<WitnessIdentity, String> {
        let log = self.proven_log()?;
        let refuse = |reason: String| format!("log {} of the receipt: {reason}", self.log_index);
        let deposit_id = check_deposit_shape(&log).map_err(refuse)?;
        // The shape check counted the four data words: amount, recipient,
        // timestamp, token.
        let amount = U256::from_be_slice(&log.data[..32]);
        if amount > U256::from(u64::MAX) {
            return Err(refuse(format!(
                "its amount {amount} is over the uint64 the bridge mints"
            )));
        }
        if amount.is_zero() {
            return Err(refuse("its amount is zero".into()));
        }
        if log.data[32..64].iter().all(|b| *b == 0) {
            return Err(refuse("it names no recipient".into()));
        }
        if log.data[96..128].iter().all(|b| *b == 0) {
            return Err(refuse("it names no token".into()));
        }
        if log.address == Address::ZERO {
            return Err(refuse("its emitter is the zero address".into()));
        }
        Ok(WitnessIdentity {
            chain_id: self.chain_id,
            emitter: log.address,
            deposit_id: U256::from_be_bytes(deposit_id.0),
        })
    }

    /// Log `log_index` of the receipt the witness proves, once the header's
    /// hash, the walk from its `receiptsRoot` and the receipt's status have
    /// passed. Its shape and its fields are left to
    /// [`DepositWitness::verify`].
    fn proven_log(&self) -> Result<RpcLog, String> {
        let hash = keccak256(&self.header);
        if hash != self.block_hash {
            return Err(format!(
                "the header hashes to {hash}, not to the block hash {}",
                self.block_hash
            ));
        }
        let root = receipts_root(&self.header).map_err(|e| format!("the header: {e}"))?;
        let key: Vec<u8> = alloy::rlp::encode(usize::from(self.tx_index))
            .iter()
            .flat_map(|b| [b >> 4, b & 0x0f])
            .collect();
        let value = trie_leaf(root, &key, &self.receipt_proof)
            .map_err(|e| format!("the receipt proof of transaction {}: {e}", self.tx_index))?;
        receipt_log(value, self.log_index)
    }
}

/// One RLP item. Reading one refuses what an Ethereum node never writes: a
/// length not in its shortest form, a single byte under 0x80 behind a string
/// header, an item longer than what holds it.
struct RlpItem<'a> {
    list: bool,
    payload: &'a [u8],
    /// The item whole, its header included.
    encoded: &'a [u8],
}

impl<'a> RlpItem<'a> {
    /// The item at the front of `buf`, which moves past it.
    fn next(buf: &mut &'a [u8]) -> Result<Self, String> {
        let start = *buf;
        let header = alloy::rlp::Header::decode(buf).map_err(|e| format!("RLP: {e}"))?;
        let (payload, rest) = buf
            .split_at_checked(header.payload_length)
            .ok_or("RLP: an item runs past its end")?;
        *buf = rest;
        Ok(Self {
            list: header.list,
            payload,
            encoded: &start[..start.len() - rest.len()],
        })
    }

    /// The items of `bytes`, one list that fills it exactly.
    fn list_of(bytes: &'a [u8]) -> Result<Vec<Self>, String> {
        let mut rest = bytes;
        let list = Self::next(&mut rest)?;
        if !rest.is_empty() {
            return Err(format!("{} bytes past the end of its RLP", rest.len()));
        }
        list.items()
    }

    /// The items of a list.
    fn items(&self) -> Result<Vec<Self>, String> {
        if !self.list {
            return Err("not an RLP list".into());
        }
        let mut rest = self.payload;
        let mut items = Vec::new();
        while !rest.is_empty() {
            items.push(Self::next(&mut rest)?);
        }
        Ok(items)
    }

    /// Its payload, when it is a string of `len` bytes.
    fn string_of(&self, len: usize) -> Option<&'a [u8]> {
        (!self.list && self.payload.len() == len).then_some(self.payload)
    }

    /// A byte under 0x80, its own payload.
    fn is_single_byte(&self) -> bool {
        self.encoded.first().is_some_and(|b| *b < 0x80)
    }
}

/// The `receiptsRoot` of a block header, read as the bridge reads it
/// (`EthTrie.roots`): the header is a list whose fourth and sixth fields,
/// `stateRoot` and `receiptsRoot`, are 32-byte strings.
fn receipts_root(header: &[u8]) -> Result<B256, String> {
    let fields = RlpItem::list_of(header)?;
    let root = |at: usize, name: &str| {
        fields
            .get(at)
            .and_then(|field| field.string_of(32))
            .map(B256::from_slice)
            .ok_or_else(|| format!("its field {} ({name}) is not a 32-byte string", at + 1))
    };
    root(3, "stateRoot")?;
    root(5, "receiptsRoot")
}

/// The value of the leaf at `key`, in nibbles, of the trie under `root`, from
/// `proof`, its nodes from the root down: the walk of `EthTrieFast.prove`.
/// Each node must hash to its parent's reference and be a node of a receipt
/// trie: a branch of 16 children, each empty, a reference or a node under 32
/// bytes held inline, and an empty value; or a leaf or an extension, a
/// hex-prefix path and then the value or a reference. The paths must follow
/// `key` to a leaf in the last node.
fn trie_leaf<'a>(root: B256, key: &[u8], proof: &'a [Bytes]) -> Result<&'a [u8], String> {
    let mut want = root;
    let mut at = 0;
    for (i, node) in proof.iter().enumerate() {
        if keccak256(node) != want {
            return Err(format!("node {i} is not the node its parent refers to"));
        }
        let items = RlpItem::list_of(node).map_err(|e| format!("node {i}: {e}"))?;
        match items.as_slice() {
            [children @ .., value] if children.len() == 16 => {
                let child_ok = |c: &RlpItem<'_>| {
                    if c.list {
                        c.encoded.len() < 32
                    } else {
                        c.payload.is_empty() || c.payload.len() == 32
                    }
                };
                if !children.iter().all(child_ok) || value.string_of(0).is_none() {
                    return Err(format!("node {i} is a branch no receipt trie holds"));
                }
                let child = key
                    .get(at)
                    .and_then(|nibble| children.get(usize::from(*nibble)))
                    .ok_or_else(|| format!("node {i} is a branch past the end of the key"))?;
                if child.string_of(0).is_some() {
                    return Err(format!(
                        "node {i} has no child on the key: the block holds no such transaction"
                    ));
                }
                want = child
                    .string_of(32)
                    .map(B256::from_slice)
                    .ok_or_else(|| format!("node {i} holds the next node inline"))?;
                at += 1;
            },
            [path, next] => {
                let (nibbles, leaf) = hex_prefix(path)
                    .ok_or_else(|| format!("node {i}: its path is not a hex-prefix path"))?;
                if !key.get(at..).is_some_and(|rest| rest.starts_with(&nibbles)) {
                    return Err(format!("node {i}: its path leaves the key"));
                }
                at += nibbles.len();
                if leaf {
                    if at != key.len() {
                        return Err(format!("node {i} is a leaf before the end of the key"));
                    }
                    if i + 1 != proof.len() {
                        return Err(format!("the proof goes on past its leaf, node {i}"));
                    }
                    if next.list || next.is_single_byte() {
                        return Err(format!("node {i}: the leaf's value is not a string"));
                    }
                    return Ok(next.payload);
                }
                if nibbles.is_empty() {
                    return Err(format!("node {i} is an extension of no nibbles"));
                }
                want = next
                    .string_of(32)
                    .map(B256::from_slice)
                    .ok_or_else(|| format!("node {i}: the extension refers to no node"))?;
            },
            _ => {
                return Err(format!(
                    "node {i} has {} items, and a trie node has 17 or 2",
                    items.len()
                ))
            },
        }
    }
    Err("it ends before a leaf".into())
}

/// The nibbles of a hex-prefix path and whether it is a leaf's; `None` for a
/// path no trie writes.
fn hex_prefix(path: &RlpItem<'_>) -> Option<(Vec<u8>, bool)> {
    let (&first, rest) = path.payload.split_first().filter(|_| !path.list)?;
    let flag = first >> 4;
    let odd = flag & 1 == 1;
    if flag > 3 || (!odd && first & 0x0f != 0) {
        return None;
    }
    let mut nibbles = Vec::with_capacity(1 + 2 * rest.len());
    if odd {
        nibbles.push(first & 0x0f);
    }
    for b in rest {
        nibbles.extend([b >> 4, b & 0x0f]);
    }
    Some((nibbles, flag >= 2))
}

/// Log `index` of a receipt-trie value, found as `EthTrieFast.receiptLog`
/// finds it: past the type byte of a typed receipt, a list that fills the
/// rest, whose status is the single byte 1, and `index` logs on in its list
/// of logs.
fn receipt_log(value: &[u8], index: u16) -> Result<RpcLog, String> {
    let receipt = match value.split_first() {
        Some((&ty, rest)) if ty < 0xc0 => rest,
        Some(_) => value,
        None => return Err("the receipt is empty".into()),
    };
    let fields = RlpItem::list_of(receipt).map_err(|e| format!("the receipt: {e}"))?;
    let [status, _cumulative_gas_used, _logs_bloom, logs, ..] = fields.as_slice() else {
        return Err(format!("the receipt has {} fields", fields.len()));
    };
    if status.encoded != [0x01] {
        return Err("the transaction failed: the bridge proves only a successful receipt".into());
    }
    let logs = logs
        .items()
        .map_err(|e| format!("the receipt's logs: {e}"))?;
    let log = logs.get(usize::from(index)).ok_or_else(|| {
        format!(
            "log {index} is past the end of the receipt's {} logs",
            logs.len()
        )
    })?;
    log_fields(log).map_err(|e| format!("log {index} of the receipt: {e}"))
}

/// A log's address, topics and data: a list of exactly a 20-byte string, a
/// list of 32-byte strings and a string.
fn log_fields(log: &RlpItem<'_>) -> Result<RpcLog, String> {
    let not_a_log = || "not a log of an address, 32-byte topics and data".to_string();
    let items = log.items()?;
    let [address, topics, data] = items.as_slice() else {
        return Err(not_a_log());
    };
    let address = address
        .string_of(20)
        .and_then(|a| Address::try_from(a).ok())
        .ok_or_else(not_a_log)?;
    let topics = topics
        .items()?
        .iter()
        .map(|topic| topic.string_of(32).map(B256::from_slice))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(not_a_log)?;
    if data.list {
        return Err(not_a_log());
    }
    Ok(RpcLog {
        address,
        topics,
        data: Bytes::copy_from_slice(data.payload),
    })
}

/// How a deposit can reach the bridge, by the gas of its receipt check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GasPath {
    /// Within [`AN_GAS_CREDIT`]: an external message.
    External,
    /// Over the credit but within [`AN_TX_GAS_LIMIT`]: an internal message
    /// from a wallet, paid by its attached value.
    Wallet,
    /// Over [`AN_TX_GAS_LIMIT`]: the bridge cannot check it.
    TooMuch,
}

/// Refuses an encoded `finalizeDeposit` message a block manager would not
/// take: its base64 form, `base64_len` characters, is over
/// [`MAX_MESSAGE_BASE64`].
pub fn check_message_size(base64_len: usize) -> Result<(), String> {
    if base64_len > MAX_MESSAGE_BASE64 {
        return Err(format!(
            "the message is {base64_len} characters in base64, over the {MAX_MESSAGE_BASE64} a \
             node accepts"
        ));
    }
    Ok(())
}

/// The gas an external message may spend before the contract accepts it
/// (`gas_credit` in the Acki Nacki blockchain config). `finalizeDeposit`
/// checks the whole deposit within it.
pub const AN_GAS_CREDIT: u64 = 500_000;

/// The most gas a transaction may spend (an internal message from a wallet).
pub const AN_TX_GAS_LIMIT: u64 = 10_000_000;

/// Nano-shell the network charges for a unit of gas.
pub const AN_NANO_PER_GAS: u64 = 1_000;

/// The longest request body a node reads, in bytes: 64 KiB, the default of the
/// HTTP framework both the block manager and the node parse `/v2/messages`
/// with.
pub const MAX_REQUEST_BODY: usize = 64 * 1024;

/// The longest `finalizeDeposit` message, in base64 characters, a node takes:
/// [`MAX_REQUEST_BODY`] less the request's other fields. tvm-sdk's
/// `send_message` puts beside the message its id, the thread id, the dapp and
/// account ids of the destination and the block manager's token: 617 bytes
/// with the token acki-nacki issues today. The rest is the message, to the
/// largest multiple of 4, as every base64 length is. No margin is kept for a
/// longer token: the node refuses a request that is too long for free, and
/// the deposit is tried again, while a margin would make deposits that fit
/// unprovable for good.
pub const MAX_MESSAGE_BASE64: usize = 64_916;

async fn rpc<N, P, R>(
    provider: &P,
    method: &'static str,
    params: serde_json::Value,
) -> Result<R, Error>
where
    N: Network,
    P: Provider<N>,
    R: serde::de::DeserializeOwned,
{
    let out: serde_json::Value =
        provider
            .raw_request(method.into(), params)
            .await
            .map_err(|e| Error::Rpc {
                method,
                message: e.to_string(),
            })?;
    if out.is_null() {
        return Err(Error::NotFound(method.to_string()));
    }
    serde_json::from_value(out).map_err(|e| Error::Rpc {
        method,
        message: e.to_string(),
    })
}

/// The `finalizeDeposit` arguments for log `log_index` (counted within the
/// receipt, not the block) of transaction `tx_hash`, emitted by `bridge` on
/// chain `chain_id` in block `block_hash`, the block the deposit was found
/// in. The node must serve `eth_getBlockReceipts` for the block.
///
/// [`Error::Failed`] and [`Error::NotDeposit`] are read from the receipt
/// only after it has rebuilt that block's `receiptsRoot`: a node that
/// answers from another branch, or with a receipt of another block, gives
/// an error the caller retries, never a verdict.
pub async fn fetch<N: Network, P: Provider<N>>(
    provider: &P,
    chain_id: u64,
    bridge: Address,
    block_hash: B256,
    tx_hash: B256,
    log_index: usize,
) -> Result<DepositWitness, Error> {
    let receipt: RpcReceipt = rpc(provider, "eth_getTransactionReceipt", json!([tx_hash])).await?;
    if receipt.block_hash != block_hash {
        return Err(Error::BlockChanged(
            block_hash,
            "eth_getTransactionReceipt puts the transaction in another block",
        ));
    }
    let header: Header = rpc(provider, "eth_getBlockByHash", json!([block_hash, false])).await?;
    if header.hash != block_hash {
        return Err(Error::BlockChanged(
            block_hash,
            "eth_getBlockByHash returned another block",
        ));
    }
    let header_rlp = alloy::rlp::encode(&header.inner);
    if keccak256(&header_rlp) != block_hash {
        return Err(Error::Header(block_hash));
    }

    let mut receipts: Vec<RpcReceipt> =
        rpc(provider, "eth_getBlockReceipts", json!([block_hash])).await?;
    receipts.sort_by_key(|r| r.transaction_index);
    let in_order = receipts
        .iter()
        .enumerate()
        .all(|(i, r)| r.transaction_index == U64::from(i) && r.block_hash == block_hash);
    if !in_order {
        return Err(Error::BlockChanged(
            block_hash,
            "eth_getBlockReceipts is not this block's",
        ));
    }
    let tx_index: usize = receipt.transaction_index.to();
    if receipts.get(tx_index).map(|r| r.transaction_hash) != Some(tx_hash) {
        return Err(Error::BlockChanged(
            block_hash,
            "the transaction is not at its index",
        ));
    }
    let values: Vec<Vec<u8>> = receipts.iter().map(RpcReceipt::trie_value).collect();
    let (root, proof) = receipt_proof(&values, tx_index);
    if root != header.inner.receipts_root {
        return Err(Error::ReceiptsRoot(block_hash));
    }

    // The receipt that rebuilt the root: its status and logs are the block's.
    let receipt = &receipts[tx_index];
    if !receipt.succeeded() {
        return Err(Error::Failed(tx_hash));
    }
    let log = receipt
        .logs
        .get(log_index)
        .ok_or_else(|| Error::NotDeposit {
            tx: tx_hash,
            index: log_index,
            reason: format!("the receipt has {} logs", receipt.logs.len()),
        })?;
    check_deposit_log(log, bridge).map_err(|reason| Error::NotDeposit {
        tx: tx_hash,
        index: log_index,
        reason,
    })?;

    Ok(DepositWitness {
        chain_id,
        block_number: header.inner.number,
        block_hash,
        header: header_rlp.into(),
        tx_index: u16::try_from(tx_index).map_err(|_| Error::TooLarge {
            what: "txIndex",
            value: tx_index,
        })?,
        receipt_proof: proof,
        log_index: u16::try_from(log_index).map_err(|_| Error::TooLarge {
            what: "logIndex",
            value: log_index,
        })?,
    })
}

#[cfg(test)]
mod tests;
