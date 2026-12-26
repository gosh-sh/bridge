#!/usr/bin/env python3
"""Run bridge limit and deposit-receipt regressions in TVM without a node.

Set SOLD_0_80_1 to sold 0.80.1 and SOLD_0_81 to sold 0.81.0, and TVM_DEBUGGER to a
tvm-debugger that runs KECCAK256 (tvm-sdk fd76a8a9 or later). Every deposit is a real
receipt proof: `finalize` builds a block whose receipt trie holds the deposit
(`scripts/deposit-receipt/vectors.py`) and a test hook anchors its hash. Directed events are
omitted because tvm-debugger tries to decode them as function return values; `WithdrawalRefused` is replaced by a hook that
records its reason, so a refusal's cause is still asserted. Test hooks seed
balances and derive voucher addresses. The bridge registers USDC alone; a test hook lifts that check
for one case so the per-token accounting stays covered, and `test_only_usdc_can_be_registered` runs
with it in place. The accounting, sender checks, refunds and upgrade code execute unchanged. The
production voucher is executed unchanged for its replay test.
"""

import base64
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
import sys
import unittest

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO / "scripts/deposit-receipt"))
import vectors  # noqa: E402

BRIDGE = "0:" + "1a" * 32
SENDER = "0:" + "ab" * 32
TRANSFER = 50_000_000
TVL = 10_000_000_000
DAILY = 10_000_000_000
HOUR = 3600
USDC_TOKEN = 68
SECOND_TOKEN = 85
NACKL_TOKEN = 119
NACKL = 10**9
THIRD_TOKEN = 102
EVM_BRIDGE = 0x3FB082A905A895151224F6D93BD074E816338638
EMITTER = {1: 42, 2: 44}
DEBUGGER = os.environ.get("TVM_DEBUGGER", "tvm-debugger")
ACCEPT_REACHED = 999
GAS_CREDIT = 500_000
TRANSFER_LOG = ((USDC_TOKEN).to_bytes(20, "big"), [bytes.fromhex(
    "ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"), b"\0" * 12 + b"\xab" * 20,
    b"\0" * 31 + b"\x2a"], TRANSFER.to_bytes(32, "big"))
SUPPLY_LOG = (b"\x77" * 20, [b"\x55" * 32, b"\0" * 31 + b"\x2a"], b"\0" * 64)


def command(args):
    result = subprocess.run(args, capture_output=True, text=True)
    if result.returncode:
        raise RuntimeError(f"{args[0]}: {result.stdout}\n{result.stderr}")
    return result.stdout


class BridgeLimits(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory(prefix="an-bridge-limits-")
        cls.root = Path(cls.temp.name)
        src = cls.root / "an"
        shutil.copytree(REPO / "contracts/an", src)
        bridge = src / "exchange/eccBridge.sol"
        source = bridge.read_text()
        usdc_only = "require(tokenId == USDC_ECC_ID || tokenId == NACKL_ECC_ID, ERR_TOKEN_CONFIG);"
        assert source.count(usdc_only) == 1
        source = source.replace(usdc_only, "require(tokenId == USDC_ECC_ID || tokenId == NACKL_ECC_ID || "
                                "(_testAllowOtherTokens && tokenId > USDC_ECC_ID), ERR_TOKEN_CONFIG);")
        accept = "tvm.accept();\n        _saveMsg();\n        tvm.commit();"
        assert source.count(accept) == 1
        source = source.replace(accept, f"require(!_testStopAtAccept, {ACCEPT_REACHED});\n        " + accept)
        source = re.sub(r"emit WithdrawalRefused\{dest: addrExtern\}\(.*?\);",
                        "_testLastRefusal = reason;", source, flags=re.S)
        source = source.replace(
            "bytes recipient, uint32 tokenId, uint16 reason) private pure {",
            "bytes recipient, uint32 tokenId, uint16 reason) private {")
        finalized = re.compile(r"emit DepositFinalized\{dest: addrExtern\}\((.*?)\);", re.S)
        assert len(finalized.findall(source)) == 1
        source = finalized.sub(r"_testRecordFinalized(\1);", source)
        source = re.sub(r"emit (?:WithdrawalInitiated|UsdcMinted)\{dest: addrExtern\}\(.*?\);",
                        "", source, flags=re.S)
        refused = re.compile(r"emit DepositRefused\{dest: refusedExtern\}\((.*?)\);", re.S)
        assert len(refused.findall(source)) == 1
        source = refused.sub(r"_testRecordRefused(\1);", source)
        held = "address(this).currencies[NACKL_ECC_ID]"
        assert source.count(held) == 2
        source = source.replace(held, "_testNacklHeld()")
        clock = "block.timestamp / 3600"
        assert source.count(clock) == 2
        source = source.replace(clock, "_testNow() / 3600")
        source = source.replace("block.timestamp / 86400", "_testNow() / 86400")
        hooks = """
    function _testLegacyOutstanding() private view returns (mapping(uint256 => uint128) values) {
        for ((uint256 chainId, mapping(uint32 => BridgeTokenConfig) configs) : _bridgeTokens) {
            if (configs.exists(USDC_ECC_ID)) values[chainId] = configs[USDC_ECC_ID].outstanding;
        }
    }
    function testUpgradeFromSplitCounter(uint256 chainId, uint128 amount,
                                         bool withRegistry, uint8 format) public {
        tvm.accept();
        mapping(uint256 => uint128) legacyOutstanding;
        if (amount != 0) legacyOutstanding[chainId] = amount;
        TvmCell registry;
        if (withRegistry) {
            mapping(uint256 => mapping(uint32 => BridgeTokenConfig)) oldTokens = _bridgeTokens;
            oldTokens[chainId][USDC_ECC_ID].outstanding = 999;
            registry = abi.encode(_depositVoucherCode, oldTokens, _bridgeTokenIds,
                                 abi.encode(_nacklLockedTo, format, _withdrawalWindow));
        }
        TvmCell data = abi.encode(_ownerPubkey, _usdcWallet, _totalMinted, _mintNonce,
            _mintAccumulatorNonce, _totalMintedBridgeByToken, _totalBurnedBridgeByToken,
            _depositVoucherCode, registry, legacyOutstanding, _messages);
        onCodeUpgrade(data);
    }
    function testLegacyUpgrade() public {
        tvm.accept();
        TvmCell userCell;
        TvmCell data = abi.encode(_ownerPubkey, _usdcWallet, _totalMinted, _mintNonce,
            _mintAccumulatorNonce, _totalMintedBridgeByToken, _totalBurnedBridgeByToken,
            _depositVoucherCode, userCell, _testLegacyOutstanding(), _messages);
        onCodeUpgrade(data);
    }
    function testUpgradeFromLegacy(uint128 usdcMaxWithdrawal, uint128 nacklMaxWithdrawal,
                                   bool withLocks) public {
        tvm.accept();
        mapping(uint256 => mapping(uint32 => LegacyBridgeTokenConfig)) legacy;
        for ((uint256 chainId, mapping(uint32 => BridgeTokenConfig) configs) : _bridgeTokens) {
            for ((uint32 tokenId, BridgeTokenConfig c) : configs) {
                legacy[chainId][tokenId] = LegacyBridgeTokenConfig(c.evmToken, 1, c.maxTvl,
                    tokenId == NACKL_ECC_ID ? nacklMaxWithdrawal : usdcMaxWithdrawal,
                    c.outstanding, c.depositsEnabled);
            }
        }
        TvmCell registry = withLocks
            ? abi.encode(_depositVoucherCode, legacy, _bridgeTokenIds, abi.encode(_nacklLockedTo))
            : abi.encode(_depositVoucherCode, legacy, _bridgeTokenIds);
        TvmCell data = abi.encode(_ownerPubkey, _usdcWallet, _totalMinted, _mintNonce,
            _mintAccumulatorNonce, _totalMintedBridgeByToken, _totalBurnedBridgeByToken,
            _depositVoucherCode, registry, _testLegacyOutstanding(), _messages);
        onCodeUpgrade(data);
    }
    uint32 _testTime;
    function testSetTime(uint32 time) public { tvm.accept(); _testTime = time; }
    function _testNow() private view returns (uint32) {
        return _testTime == 0 ? block.timestamp : _testTime;
    }
    uint128 _testNacklCredited;
    function testCreditNackl(uint128 amount) public { tvm.accept(); _testNacklCredited = amount; }
    function _testNacklHeld() private view returns (varuint32) {
        return address(this).currencies[NACKL_ECC_ID] + varuint32(_testNacklCredited);
    }
    function testNacklBalance() public view returns (uint128 balance) {
        balance = uint128(_testNacklHeld());
    }
    mapping(uint256 => uint32) _testFinalizedCount;
    mapping(uint256 => TvmCell) _testFinalizedFields;
    function _testRecordFinalized(uint256 depositId, uint256 contractAddr, uint256 dappId,
                                  uint256 chainId, uint128 amount, uint256 anAccount) private {
        _testFinalizedCount[depositId] += 1;
        _testFinalizedFields[depositId] = abi.encode(contractAddr, dappId, chainId, amount, anAccount);
    }
    function testFinalized(uint256 depositId) public view returns (uint32 count, uint256 contractAddr,
        uint256 dappId, uint256 chainId, uint128 amount, uint256 anAccount) {
        count = _testFinalizedCount[depositId];
        if (count != 0) {
            (contractAddr, dappId, chainId, amount, anAccount) = abi.decode(
                _testFinalizedFields[depositId], (uint256, uint256, uint256, uint128, uint256));
        }
    }
    mapping(uint256 => uint16) _testRefused;
    function _testRecordRefused(uint256 depositId, uint256 contractAddr, uint256 dappId,
                                uint256 chainId, uint128 amount, uint256 anAccount, uint16 reason) private {
        contractAddr; dappId; chainId; amount; anAccount;
        _testRefused[depositId] = reason;
    }
    function testRefused(uint256 depositId) public view returns (uint16 reason) {
        reason = _testRefused[depositId];
    }
    uint16 _testLastRefusal;
    function testLastRefusal() public view returns (uint16 reason) {
        reason = _testLastRefusal;
    }
    bool _testAllowOtherTokens;
    function testAllowOtherTokens() public { tvm.accept(); _testAllowOtherTokens = true; }
    bool _testStopAtAccept;
    function testStopAtAccept() public { tvm.accept(); _testStopAtAccept = true; }
    function testAnchor(uint256 chainId, uint256 blockHash) public {
        tvm.accept();
        _acceptedBlockHash[chainId][blockHash] = true;
    }
    function testReceiptLog(bytes header, uint16 txIndex, bytes[] receiptProof, uint16 logIndex)
        public pure returns (uint256 emitter, uint256 topic0)
    {
        (, uint256 root) = EthTrie.headerRoots(header, gosh.keccak256(header));
        (uint256 key, uint nibbles) = EthTrie.receiptKey(txIndex);
        (TvmSlice r, uint len) = EthTrie.prove(root, key, nibbles, receiptProof);
        r = EthTrie.receiptLog(r, len, logIndex);
        uint8 kind;
        uint n;
        uint hdr;
        (kind, n, hdr, r) = EthTrie._hdr(r);
        (kind, n, hdr, r) = EthTrie._hdr(r);
        (emitter, r) = EthTrie._uint(r, 20);
        (kind, n, hdr, r) = EthTrie._hdr(r);
        (topic0, r) = EthTrie._hash(r);
    }
    function testZerostateRegistry(TvmCell cell, uint256 chainId)
        public pure returns (bool legacyEmpty, uint128 stored, uint8 format)
    {
        (,,,,,,,, TvmCell registryState, mapping(uint256 => uint128) legacyOutstanding,)
            = abi.decode(cell, (uint256, address, uint128, uint64, uint64,
                mapping(uint32 => uint128), mapping(uint32 => uint128), TvmCell, TvmCell,
                mapping(uint256 => uint128), mapping(uint32 => mapping(uint256 => bool))));
        TvmSlice registry = registryState.toSlice();
        (, mapping(uint256 => mapping(uint32 => BridgeTokenConfig)) tokens,)
            = registry.load(TvmCell, mapping(uint256 => mapping(uint32 => BridgeTokenConfig)),
                            mapping(uint256 => mapping(uint256 => uint32)));
        TvmSlice extra = registry.load(TvmCell).toSlice();
        (, format,) = extra.load(mapping(uint256 => mapping(uint160 => uint128)), uint8,
            mapping(uint256 => mapping(uint32 => mapping(uint8 => WithdrawalBucket))));
        return (legacyOutstanding.empty(), tokens[chainId][USDC_ECC_ID].outstanding, format);
    }
    function testStoredOutstanding(uint256 chainId, uint32 tokenId) public view returns (uint128) {
        return _bridgeTokens[chainId][tokenId].outstanding;
    }
    function testSeed(TvmCell voucherCode, uint128 first, uint128 second) public {
        tvm.accept();
        _depositVoucherCode = voucherCode;
        _totalMintedBridgeByToken[USDC_ECC_ID] = first + second;
        _totalBurnedBridgeByToken[USDC_ECC_ID] = 0;
        _bridgeTokens[1][USDC_ECC_ID].outstanding = first;
        _bridgeTokens[2][USDC_ECC_ID].outstanding = second;
    }
    function testSetOutstandingFixture(uint256 chainId, uint128 amount) public {
        tvm.accept();
        _bridgeTokens[chainId][USDC_ECC_ID].outstanding = amount;
    }
    function testLoadZerostate(TvmCell cell) public {
        onCodeUpgrade(cell);
    }
    function testWithdrawPaddedRecipient(uint256 dstChainId) public {
        TvmBuilder b;
        b.store(uint160(0x1111111111111111111111111111111111111111));
        b.storeRef(TvmBuilder().toCell());
        TvmBuilder o;
        o.storeRef(b.toCell());
        initiateWithdrawal(dstChainId, o.toSlice().load(bytes));
    }
    function testSetLock(uint256 chainId, uint128 amount) public {
        tvm.accept();
        _bridgeTokens[chainId][NACKL_ECC_ID].outstanding = amount;
    }
    function testDepositHash(uint256 depositId, uint256 contractAddr, uint256 chainId) public pure returns (uint256) {
        return tvm.hash(abi.encode(depositId, contractAddr, uint256(0), chainId));
    }
    function testVoucherState(uint256 depositId, uint256 contractAddr, uint256 chainId) public view returns (TvmCell stateInit) {
        uint256 h = tvm.hash(abi.encode(depositId, contractAddr, uint256(0), chainId));
        stateInit = abi.encodeStateInit({
            contr: DepositVoucher, varInit: {_depositHash: h}, code: _depositVoucherCode
        });
    }
    function testVoucher(uint256 depositId, uint256 contractAddr, uint256 chainId) public view returns (address voucher) {
        uint256 h = tvm.hash(abi.encode(depositId, contractAddr, uint256(0), chainId));
        voucher = address.makeAddrStd(0, tvm.hash(abi.encodeStateInit({
            contr: DepositVoucher, varInit: {_depositHash: h}, code: _depositVoucherCode
        })));
    }
"""
        end = source.rfind("}")
        bridge.write_text(source[:end] + hooks + source[end:])
        sold = os.environ["SOLD_0_80_1"]
        command([sold, "--tvm-version", "gosh", "--base-path", str(src),
                 str(bridge), "-o", str(cls.root)])
        cls.abi = cls.root / "eccBridge.abi.json"
        cls.bridge_code = json.loads(command([
            DEBUGGER, "state-decode", "-s", str(cls.root / "eccBridge.tvc")
        ]))["code"]
        keys = (REPO / "crates/ackinacki-bridge/src/test_keys.rs").read_text()
        cls.keys = {n: re.search(rf'PAIR_{n.upper()}: &str = "([0-9a-f]+)"', keys)[1]
                    for n in ("public", "secret")}
        cls.key_file = cls.root / "keys.json"
        cls.key_file.write_text(json.dumps(cls.keys))
        voucher_dir = cls.root / "voucher"
        voucher_dir.mkdir()
        command([os.environ.get("SOLD_0_81", "/usr/bin/sold"), "--tvm-version", "gosh",
                 "--base-path", str(REPO / "contracts/an"),
                 str(REPO / "contracts/an/exchange/DepositVoucher.sol"), "-o", str(voucher_dir)])
        cls.voucher_abi = voucher_dir / "DepositVoucher.abi.json"
        cls.voucher_code = json.loads(command([
            DEBUGGER, "state-decode", "-s", str(voucher_dir / "DepositVoucher.tvc")
        ]))["code"]

    @classmethod
    def tearDownClass(cls):
        cls.temp.cleanup()

    def setUp(self):
        self.tvc = self.root / "case.tvc"
        shutil.copyfile(self.root / "eccBridge.tvc", self.tvc)
        self.call("constructor", {"pubkey": "0x" + self.keys["public"],
                                  "usdcWallet": SENDER})
        self.seed(TVL - TRANSFER)
        self.bind(1)
        self.bind(2)
        for chain in (1, 2):
            self.register(USDC_TOKEN, 3, TVL, DAILY, chain=chain)
            self.trust(chain, EMITTER[chain])

    def call(self, function, args=None, *, source=None, signed=False, expect=0,
             ecc=None, shell=1_000_000_000, header=None):
        extra = []
        if source:
            extra += ["--internal", "--message-source", source, "--message-value", str(shell)]
        else:
            extra += ["--abi-header", json.dumps(header or {"expire": int(time.time()) + 240})]
        if signed:
            extra += ["--sign", str(self.key_file)]
        if ecc is not None:
            extra += ["--message-ecc", json.dumps(ecc if isinstance(ecc, dict) else {"3": str(ecc)})]
        result = json.loads(command([
            DEBUGGER, "run", "-i", str(self.tvc), "-a", str(self.abi), "--address", BRIDGE,
            "--json", "--decode-out-messages", "-m", function, "-p", json.dumps(args or {})
        ] + extra))
        self.assertEqual(result["exit_code"], expect,
                         (function, result["exit_code"], result.get("vm_success")))
        return result

    def seed(self, first, second=0):
        self.call("testSeed", {"voucherCode": self.voucher_code,
                               "first": str(first), "second": str(second)})

    def outstanding_fixture(self, chain, amount):
        self.call("testSetOutstandingFixture", {"chainId": str(chain), "amount": str(amount)})

    def fund(self, amount, chain=1, token_id=3, *, signed=True, expect=0, header=None, nonce=None):
        if nonce is None:
            nonce = int(self.call("getNonces")["response"]["mintNonce"]) + 1
        return self.call("fundTreasury", {"chainId": str(chain), "tokenId": str(token_id),
                                         "amount": str(amount), "nonce": str(nonce)},
                         signed=signed, expect=expect, header=header)

    def bridged(self, token_id=3):
        totals = self.call("getTotalBridged", {"tokenId": token_id})["response"]
        return int(totals["minted"]), int(totals["burned"])

    def bind(self, chain, bridge=EVM_BRIDGE):
        self.call("setEvmBridge", {"dstChainId": str(chain), "evmBridge": str(bridge)},
                  signed=True)

    def trust(self, chain, l1_bridge, allowed=True, expect=0):
        return self.call("setTrustedL1Bridge", {"chainId": str(chain), "l1Bridge": str(l1_bridge),
                                                "allowed": allowed}, signed=True, expect=expect)

    def trusted(self, chain, l1_bridge):
        return self.call("isTrustedL1Bridge", {"chainId": str(chain), "l1Bridge": str(l1_bridge)})[
            "response"]["value0"]

    def trusted_chain(self, l1_bridge):
        chain = self.call("getTrustedL1BridgeChain", {"l1Bridge": str(l1_bridge)})["response"]["value0"]
        return None if chain is None else int(chain, 0)

    def evm_bridge(self, chain):
        return int(self.call("getEvmBridge", {"dstChainId": str(chain)})["response"]["value0"], 0)

    def limits(self, chain=1):
        return self.call("getDepositLimits", {"chainId": str(chain)})["response"]

    def finalize(self, deposit=0, amount=TRANSFER, chain=1, expect=0, header=None, token=USDC_TOKEN,
                 logs=None, receipt=None, anchor=True, log_index=1, **block):
        """Finalize a deposit from a block of its own: the deposit transaction's receipt carries
        the USDC transfer, the `Deposit` log, and an AAVE supply after it."""
        if receipt is None:
            if logs is None:
                logs = [TRANSFER_LOG, vectors.deposit_log(EMITTER[chain], deposit, amount, 43, token),
                        SUPPLY_LOG]
            receipt = vectors.receipt(logs)
        v = vectors.synthetic(receipt, **block)
        if anchor:
            self.anchor(v, chain)
        return self.submit(v, chain, log_index, expect=expect, header=header)

    def anchor(self, v, chain=1):
        self.call("testAnchor", {"chainId": str(chain), "blockHash": v["blockHash"]})

    def submit(self, v, chain=1, log_index=1, expect=0, header=None, source=None, shell=1_000_000_000):
        return self.call("finalizeDeposit", {
            "chainId": str(chain), "header": v["header"], "txIndex": v["txIndex"],
            "receiptProof": v["receiptProof"], "logIndex": log_index}, expect=expect, header=header,
            source=source, shell=shell)

    def voucher(self, deposit, chain=1):
        return self.call("testVoucher", {"depositId": str(deposit), "contractAddr": str(EMITTER[chain]),
                                         "chainId": str(chain)})["response"]["voucher"]

    def deployed(self, result, deposit, chain=1):
        self.assertEqual([m["destination"] for m in result["messages"]], [self.voucher(deposit, chain)])

    def confirm(self, deposit=0, amount=TRANSFER, chain=1, source=None, expect=0):
        return self.call("confirmDeposit", {"depositId": str(deposit), "contractAddr": str(EMITTER[chain]),
                         "dappId": "0", "chainId": str(chain), "amount": str(amount),
                         "anAccount": "43"}, source=source or self.voucher(deposit, chain), expect=expect)

    def delivered_payout(self, result, recipient=43):
        message = result["messages"][0]
        decoded = json.loads(command(["tvm-cli", "-j", "decode", "msg", message["boc"],
                                      "--abi", str(self.voucher_abi)]))
        self.assertEqual(decoded["Header"]["destination"], self.payout_address)
        received = decoded["Header"]["value"]
        delivered = json.loads(command([
            DEBUGGER, "run", "-i", str(self.payout_voucher), "-a", str(self.voucher_abi), "--json",
            "--address", self.payout_address, "--internal", "--message-source", BRIDGE,
            "--message-value", str(int(received["value"])),
            "--message-ecc", json.dumps(received["other"]),
            "-m", "pay", "-p", json.dumps(decoded["BodyCall"]["pay"])]))
        self.assertEqual(delivered["exit_code"], 0)
        self.assertEqual(len(delivered["messages"]), 1)
        header = json.loads(command(["tvm-cli", "-j", "decode", "msg",
                                     delivered["messages"][0]["boc"], "--abi", str(self.abi)]))["Header"]
        self.assertEqual(header["destination"], "0:" + f"{recipient:064x}")
        return header

    def prepare_payout_voucher(self, deposit=0, amount=TRANSFER, token=USDC_TOKEN, chain=1):
        state = self.call("testVoucherState", {"depositId": str(deposit),
                          "contractAddr": str(EMITTER[chain]), "chainId": str(chain)})["response"]["stateInit"]
        deploy = {"destination": self.voucher(deposit, chain), "state_init": state}
        self.payout_address = deploy["destination"]
        self.payout_voucher = self.root / "payout-voucher.tvc"
        self.payout_voucher.write_bytes(base64.b64decode(deploy["state_init"]))
        params = {"depositId": str(deposit), "contractAddr": str(EMITTER[chain]), "dappId": "0",
                  "chainId": str(chain), "amount": str(amount), "anAccount": "43", "evmToken": str(token)}
        result = json.loads(command([
            DEBUGGER, "run", "-i", str(self.payout_voucher), "-a", str(self.voucher_abi), "--json",
            "--address", self.payout_address, "--internal", "--message-source", BRIDGE,
            "--message-value", "2000000000", "-m", "constructor", "-p", json.dumps(params)]))
        self.assertEqual(result["exit_code"], 0)

    def withdraw(self, amount, chain=1, shell=1_000_000_000, recipient="11" * 20):
        return self.call("initiateWithdrawal", {"dstChainId": str(chain), "recipient": recipient},
                         source=SENDER, ecc=amount, shell=shell)

    def refund(self, result, amount, shell, reason):
        self.assertTrue(result["vm_success"])
        self.assertEqual(len(result["messages"]), 1)
        self.assertEqual(int(self.call("testLastRefusal")["response"]["reason"]), reason)
        msg = result["messages"][0]
        self.assertEqual(msg["destination"], SENDER)
        decoded = json.loads(command(["tvm-cli", "-j", "decode", "msg", msg["boc"],
                                      "--abi", str(self.abi)]))["Header"]
        self.assertEqual(int(decoded["value"]["other"]["3"]), amount)
        self.assertEqual(int(decoded["value"]["value"]), min(shell, 100_000_000))
        self.assertEqual(decoded["bounce"], "false")

    def register(self, token, token_id, max_tvl, daily_limit, *, chain=1, enabled=True, expect=0):
        if token_id != 3:
            self.call("testAllowOtherTokens")
        return self.set_bridge_token(token, token_id, max_tvl, daily_limit, chain, enabled, expect)

    def set_bridge_token(self, token, token_id, max_tvl, daily_limit, chain=1, enabled=True, expect=0):
        return self.call("setBridgeToken", {
            "chainId": str(chain), "evmToken": str(token), "tokenId": token_id,
            "maxTvl": str(max_tvl), "dailyLimit": str(daily_limit),
            "depositsEnabled": enabled}, signed=True, expect=expect)

    def window(self, token_id=3, chain=1):
        got = self.call("getWithdrawalWindow", {"chainId": str(chain), "tokenId": token_id})["response"]
        return int(got["dailyLimit"]), int(got["used"])

    def at(self, time):
        self.call("testSetTime", {"time": str(time)})

    def reason(self):
        return int(self.call("testLastRefusal")["response"]["reason"])

    def token_limits(self, token_id=4, chain=1):
        return self.call("getTokenWithdrawalConfig", {
            "chainId": str(chain), "tokenId": token_id})["response"]

    def confirm_token(self, token=SECOND_TOKEN, amount=10**18, deposit=100, chain=1, expect=0):
        return self.call("confirmTokenDeposit", {
            "depositId": str(deposit), "contractAddr": str(EMITTER[chain]), "dappId": "0", "chainId": str(chain),
            "amount": str(amount), "anAccount": "43", "evmToken": str(token)},
            source=self.voucher(deposit, chain), expect=expect)

    def withdraw_token(self, amount, token_id=4, chain=1):
        return self.call("initiateWithdrawal", {"dstChainId": str(chain), "recipient": "11" * 20},
                         source=SENDER, ecc={str(token_id): str(amount)})


    def nackl(self, max_tvl=1000 * NACKL, daily_limit=1000 * NACKL, chain=1, expect=0):
        return self.set_bridge_token(NACKL_TOKEN, 1, max_tvl, daily_limit, chain, expect=expect)

    def lock(self, amount, chain=1, recipient="11" * 20):
        self.credit(amount)
        result = self.call("initiateWithdrawal", {"dstChainId": str(chain), "recipient": recipient},
                           source=SENDER, ecc={"1": str(amount)})
        if int(self.call("testLastRefusal")["response"]["reason"]) and \
                any(m["destination"] == SENDER for m in result["messages"]):
            self.credit(-amount)
        return result

    def credit(self, delta):
        self.held = getattr(self, "held", 0) + delta
        self.call("testCreditNackl", {"amount": str(self.held)})

    def confirm_nackl(self, amount, deposit=300, chain=1, expect=0):
        return self.confirm_token(token=NACKL_TOKEN, amount=amount, deposit=deposit, chain=chain,
                                  expect=expect)

    def locked(self, chain=1):
        return int(self.token_limits(1, chain)["outstanding"])

    def locked_to(self, chain=1, bridge=EVM_BRIDGE):
        return int(self.call("getNacklLockedTo", {"chainId": str(chain), "evmBridge": str(bridge)})[
            "response"]["value0"])

    def nackl_balance(self):
        return int(self.call("testNacklBalance")["response"]["balance"])

    def deposit_hash(self, deposit, chain=1):
        return self.call("testDepositHash", {"depositId": str(deposit), "contractAddr": str(EMITTER[chain]),
                                             "chainId": str(chain)})["response"]["value0"]

    def finalized(self, deposit, amount, chain=1, count=1):
        got = self.call("testFinalized", {"depositId": str(deposit)})["response"]
        self.assertEqual(int(got["count"]), count)
        self.assertEqual((int(got["contractAddr"], 0), int(got["dappId"], 0), int(got["chainId"], 0),
                          int(got["amount"]), int(got["anAccount"], 0)),
                         (EMITTER[chain], 0, chain, amount, 43))

    def refused(self, result, deposit, reason, chain=1):
        self.assertTrue(result["vm_success"])
        self.assertEqual([m["destination"] for m in result["messages"]], [self.voucher(deposit, chain)])
        self.assertEqual(int(self.call("testRefused", {"depositId": str(deposit)})["response"]["reason"]),
                         reason)

    def paid(self, result, amount, deposit=300):
        self.prepare_payout_voucher(deposit=deposit, amount=amount, token=NACKL_TOKEN)
        paid = self.delivered_payout(result)
        self.assertEqual(int(paid["value"]["other"]["1"]), amount)
        self.assertNotEqual(paid["source"], BRIDGE)
        self.credit(-amount)

    def test_nb_an_register_nackl_without_usdc_bounds(self):
        self.nackl(max_tvl=TVL * 1000, daily_limit=TRANSFER * 1000)
        config = self.token_limits(1)
        self.assertTrue(config["listed"])
        self.assertEqual(int(config["maxTvl"]), TVL * 1000)
        self.assertEqual(int(config["dailyLimit"]), TRANSFER * 1000)
        self.assertEqual(self.window(1), (TRANSFER * 1000, 0))

    def test_nb_an_lock_keeps_nackl_and_counts_it(self):
        self.nackl()
        result = self.lock(7 * NACKL)
        self.assertTrue(result["vm_success"])
        self.assertEqual(result["messages"], [])
        self.assertEqual(self.locked(), 7 * NACKL)
        self.assertEqual(self.locked_to(), 7 * NACKL)
        self.assertEqual(self.nackl_balance(), 7 * NACKL)
        self.assertEqual(self.call("getTotalBridged", {"tokenId": 1})["response"],
                         {"minted": "0", "burned": "0"})

    def test_nb_an_lock_has_no_per_transfer_cap(self):
        big = 10**19
        self.nackl(max_tvl=big, daily_limit=big)
        result = self.lock(big - 1)
        self.assertEqual(result["messages"], [])
        self.assertEqual(self.locked(), big - 1)
        self.assertEqual(self.window(1), (big, big - 1))

    def test_nb_an_lock_stops_at_the_owner_max_tvl(self):
        cap = 50 * NACKL
        self.nackl(max_tvl=cap, daily_limit=10 * cap)
        self.assertTrue(self.lock(cap - NACKL)["vm_success"])
        result = self.lock(NACKL + 1)
        self.assertEqual(self.reason(), 235)
        self.assertEqual(len(result["messages"]), 1)
        self.assertEqual(self.locked(), cap - NACKL)
        self.assertEqual(self.window(1)[1], cap - NACKL)
        self.assertEqual(self.lock(NACKL)["messages"], [])
        self.assertEqual(self.locked(), cap)
        self.lock(1)
        self.assertEqual(self.reason(), 235)
        self.nackl(max_tvl=cap - 1, daily_limit=10 * cap, expect=242)
        self.nackl(max_tvl=cap + NACKL, daily_limit=10 * cap)
        self.assertEqual(self.lock(NACKL)["messages"], [])
        self.assertEqual(self.locked(), cap + NACKL)
        self.paid(self.confirm_nackl(2 * NACKL), 2 * NACKL)
        self.assertEqual(self.lock(2 * NACKL)["messages"], [])
        self.assertEqual(self.locked(), cap + NACKL)

    def test_nb_an_lock_needs_an_evm_recipient(self):
        self.nackl()
        for recipient in ["11" * 21, "11" * 19, "11" * 64]:
            result = self.lock(NACKL, recipient=recipient)
            self.assertEqual(int(self.call("testLastRefusal")["response"]["reason"]), 246)
            self.assertEqual(len(result["messages"]), 1)
            self.assertEqual(result["messages"][0]["destination"], SENDER)
            self.assertEqual(self.locked(), 0)
            self.assertEqual(self.locked_to(), 0)
        self.credit(NACKL)
        result = self.call("testWithdrawPaddedRecipient", {"dstChainId": "1"},
                           source=SENDER, ecc={"1": str(NACKL)})
        self.assertEqual(int(self.call("testLastRefusal")["response"]["reason"]), 246)
        self.assertEqual(len(result["messages"]), 1)
        self.assertEqual(result["messages"][0]["destination"], SENDER)
        self.credit(-NACKL)
        self.assertEqual(self.locked(), 0)
        self.assertEqual(self.locked_to(), 0)
        self.assertTrue(self.lock(NACKL)["vm_success"])
        self.assertEqual(self.locked_to(), NACKL)

    def test_nb_an_unlock_pays_from_the_lock(self):
        self.nackl()
        self.lock(10 * NACKL)
        self.paid(self.confirm_nackl(4 * NACKL), 4 * NACKL)
        self.assertEqual(self.locked(), 6 * NACKL)
        self.assertEqual(self.nackl_balance(), 6 * NACKL)
        self.assertEqual(self.locked_to(), 10 * NACKL)
        self.assertEqual(self.call("getTotalBridged", {"tokenId": 1})["response"],
                         {"minted": "0", "burned": "0"})

    def test_nb_an_lock_of_another_chain_does_not_pay(self):
        self.nackl(chain=1)
        self.nackl(chain=2)
        self.lock(5 * NACKL, chain=2)
        self.refused(self.confirm_nackl(5 * NACKL, chain=1), 300, 236)
        self.assertEqual(self.locked(chain=2), 5 * NACKL)
        self.assertEqual(self.locked(chain=1), 0)

    def test_nb_an_short_lock_refuses_the_confirmation_until_it_is_covered(self):
        self.nackl()
        self.lock(3 * NACKL)
        self.refused(self.confirm_nackl(5 * NACKL), 300, 236)
        self.assertEqual(self.locked(), 3 * NACKL)
        self.assertEqual(self.nackl_balance(), 3 * NACKL)
        self.assertEqual(int(self.call("testFinalized", {"depositId": "300"})["response"]["count"]), 0)
        self.lock(2 * NACKL)
        self.paid(self.confirm_nackl(5 * NACKL), 5 * NACKL)
        self.finalized(300, 5 * NACKL)
        self.assertEqual(self.locked(), 0)

    def test_nb_an_a_later_deposit_is_paid_while_an_earlier_one_is_refused(self):
        self.nackl()
        self.lock(3 * NACKL)
        self.refused(self.confirm_nackl(5 * NACKL, deposit=400), 400, 236)
        self.paid(self.confirm_nackl(2 * NACKL, deposit=401), 2 * NACKL, deposit=401)
        self.finalized(401, 2 * NACKL)
        self.assertEqual(self.locked(), NACKL)

    def test_nb_an_owner_cannot_mint_or_take_nackl(self):
        self.nackl()
        self.lock(5 * NACKL)
        nonce = int(self.call("getNonces")["response"]["mintNonce"]) + 1
        self.call("mintAndSendTokenBridged", {
            "recipient": SENDER, "value": str(NACKL), "nonce": str(nonce), "chainId": "1",
            "tokenId": 1}, signed=True, expect=242)
        self.assertEqual(self.locked(), 5 * NACKL)
        self.assertEqual(self.nackl_balance(), 5 * NACKL)

    def test_nb_an_nackl_deposit_ignores_max_tvl(self):
        self.nackl(max_tvl=10 * NACKL, daily_limit=10 * NACKL)
        self.lock(10 * NACKL)
        self.deployed(self.finalize(deposit=310, token=NACKL_TOKEN, amount=10 * NACKL), 310)
        self.set_bridge_token(NACKL_TOKEN, 1, 10 * NACKL, 10 * NACKL, enabled=False)
        self.finalize(deposit=312, token=NACKL_TOKEN, amount=NACKL, expect=243)

    def test_nb_an_finalize_refuses_a_deposit_above_the_lock(self):
        self.nackl()
        self.lock(3 * NACKL)
        self.finalize(deposit=320, token=NACKL_TOKEN, amount=4 * NACKL, expect=236)
        self.lock(NACKL)
        self.deployed(self.finalize(deposit=320, token=NACKL_TOKEN, amount=4 * NACKL), 320)

    def test_nb_an_upgrade_carries_the_locks(self):
        self.nackl()
        self.lock(4 * NACKL)
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        self.assertEqual(self.locked(), 4 * NACKL)
        self.assertEqual(self.locked_to(), 4 * NACKL)
        self.bind(1)
        self.lock(4 * NACKL)
        self.paid(self.confirm_nackl(8 * NACKL), 8 * NACKL)
        self.finalized(300, 8 * NACKL)

    def test_nb_an_upgrade_from_1_17_reads_the_three_field_registry(self):
        self.nackl()
        self.lock(4 * NACKL)
        self.call("testUpgradeFromLegacy", {"usdcMaxWithdrawal": str(TRANSFER),
                                            "nacklMaxWithdrawal": str(3 * NACKL), "withLocks": False})
        self.assertTrue(self.token_limits(1)["listed"])
        self.assertEqual(self.locked(), 4 * NACKL)
        self.assertEqual(self.locked_to(), 0)
        self.assertTrue(self.token_limits(3)["listed"])

    def test_upgrade_maps_legacy_configs_to_max_tvl_and_a_daily_limit(self):
        for with_locks in (False, True):
            with self.subTest(with_locks=with_locks):
                self.held = 0
                self.setUp()
                self.nackl(max_tvl=500 * NACKL, daily_limit=400 * NACKL)
                self.register(USDC_TOKEN, 3, TVL, DAILY, chain=1, enabled=False)
                self.lock(4 * NACKL)
                self.withdraw(TRANSFER)
                self.call("testUpgradeFromLegacy", {"usdcMaxWithdrawal": str(2 * TRANSFER),
                                                    "nacklMaxWithdrawal": str(3 * NACKL),
                                                    "withLocks": with_locks})
                nackl = self.token_limits(1)
                self.assertEqual((nackl["listed"], int(nackl["evmToken"], 0), int(nackl["maxTvl"]),
                                  int(nackl["dailyLimit"]), int(nackl["outstanding"]),
                                  nackl["depositsEnabled"]),
                                 (True, NACKL_TOKEN, 500 * NACKL, 3 * NACKL, 4 * NACKL, True))
                usdc = self.token_limits(3)
                self.assertEqual((usdc["listed"], int(usdc["evmToken"], 0), int(usdc["maxTvl"]),
                                  int(usdc["dailyLimit"]), int(usdc["outstanding"]),
                                  usdc["depositsEnabled"]),
                                 (True, USDC_TOKEN, TVL, 2 * TRANSFER, TVL - 2 * TRANSFER, False))
                self.assertEqual(int(self.token_limits(3, chain=2)["dailyLimit"]), 2 * TRANSFER)
                self.assertEqual(self.locked_to(), 4 * NACKL if with_locks else 0)
                self.assertEqual(self.window(3), (2 * TRANSFER, 0))
                self.bind(1)
                self.refund(self.withdraw(2 * TRANSFER + 1), 2 * TRANSFER + 1, 1_000_000_000, 247)
                self.assertEqual(self.withdraw(2 * TRANSFER)["messages"], [])
                self.lock(3 * NACKL + 1)
                self.assertEqual(self.reason(), 247)
                self.assertEqual(self.lock(3 * NACKL)["messages"], [])
                self.assertEqual(self.locked(), 7 * NACKL)

    def test_only_usdc_and_nackl_can_be_registered(self):
        self.nackl()
        for token, token_id in ((SECOND_TOKEN, 4), (THIRD_TOKEN, 5), (SECOND_TOKEN, 2), (SECOND_TOKEN, 0)):
            self.set_bridge_token(token, token_id, 100, 1000, expect=242)
            self.assertFalse(self.token_limits(token_id)["listed"])
        self.finalize(token=SECOND_TOKEN, expect=241)
        self.refused(self.confirm_token(), 100, 241)
        self.assertTrue(self.token_limits(3)["listed"])

    def test_unregistered_proven_token_cannot_mint_usdc(self):
        before = self.call("getTotalBridged", {"tokenId": 3})["response"]
        self.finalize(token=SECOND_TOKEN, expect=241)
        self.refused(self.confirm_token(), 100, 241)
        self.assertEqual(self.call("getTotalBridged", {"tokenId": 3})["response"], before)

    def test_second_token_has_independent_mint_burn_and_chain_accounting(self):
        self.register(SECOND_TOKEN, 4, 10**18, 10**19)
        before_usdc = self.limits()["outstanding"]
        self.finalize(deposit=100, token=SECOND_TOKEN, amount=10**18)
        result = self.confirm_token()
        self.assertTrue(result["vm_success"])
        self.assertEqual(int(self.token_limits()["outstanding"]), 10**18)
        self.assertEqual(self.limits()["outstanding"], before_usdc)
        self.assertEqual(int(self.call("getTotalBridged", {"tokenId": 4})["response"]["minted"]), 10**18)
        self.withdraw_token(10**18)
        self.assertEqual(int(self.token_limits()["outstanding"]), 0)
        self.assertEqual(self.limits()["outstanding"], before_usdc)
        self.assertEqual(int(self.call("getTotalBridged", {"tokenId": 4})["response"]["burned"]), 10**18)

    def test_third_token_needs_only_registration(self):
        self.register(SECOND_TOKEN, 4, 10**18, 10**19)
        self.register(THIRD_TOKEN, 5, 123, 1230)
        self.finalize(deposit=101, token=THIRD_TOKEN, amount=123)
        self.confirm_token(token=THIRD_TOKEN, amount=123, deposit=101)
        self.assertEqual(int(self.token_limits(5)["outstanding"]), 123)
        self.assertEqual(int(self.token_limits(4)["outstanding"]), 0)
        self.withdraw_token(123, token_id=5)
        self.assertEqual(int(self.token_limits(5)["outstanding"]), 0)

    def test_several_tokens_round_trip_with_separate_books(self):
        usdc_before = int(self.limits()["outstanding"])
        self.register(SECOND_TOKEN, 4, 10**18, 10**19)
        self.register(THIRD_TOKEN, 5, 500, 5000)
        self.finalize(deposit=200, token=SECOND_TOKEN, amount=10**18)
        self.finalize(deposit=201, token=THIRD_TOKEN, amount=500)
        self.finalize(deposit=202, amount=TRANSFER)
        self.confirm_token(token=THIRD_TOKEN, amount=500, deposit=201)
        self.confirm_token(token=SECOND_TOKEN, amount=10**18, deposit=200)
        self.confirm(deposit=202)
        self.assertEqual(int(self.token_limits(4)["outstanding"]), 10**18)
        self.assertEqual(int(self.token_limits(5)["outstanding"]), 500)
        self.assertEqual(int(self.limits()["outstanding"]), usdc_before + TRANSFER)
        for token_id, minted in ((4, 10**18), (5, 500)):
            self.assertEqual(int(self.call("getTotalBridged", {"tokenId": token_id})["response"]["minted"]), minted)
        burn = self.withdraw_token(200, token_id=5)
        self.assertTrue(burn["vm_success"])
        self.assertEqual(int(self.token_limits(5)["outstanding"]), 300)
        self.assertEqual(int(self.token_limits(4)["outstanding"]), 10**18)
        self.assertEqual(int(self.limits()["outstanding"]), usdc_before + TRANSFER)
        self.withdraw_token(10**18, token_id=4)
        self.assertEqual(int(self.token_limits(4)["outstanding"]), 0)
        self.assertEqual(int(self.token_limits(5)["outstanding"]), 300)
        self.withdraw(TRANSFER)
        self.assertEqual(int(self.limits()["outstanding"]), usdc_before)
        self.assertEqual(int(self.call("getTotalBridged", {"tokenId": 5})["response"]["burned"]), 200)
        self.assertEqual(int(self.call("getTotalBridged", {"tokenId": 4})["response"]["burned"]), 10**18)

    def test_several_tokens_have_their_own_caps(self):
        self.register(SECOND_TOKEN, 4, 10**18, 10**19)
        self.register(THIRD_TOKEN, 5, 500, 5000)
        self.finalize(deposit=210, token=SECOND_TOKEN, amount=10**18)
        self.deployed(self.finalize(deposit=211, token=THIRD_TOKEN, amount=501), 211)
        self.register(THIRD_TOKEN, 5, 500, 5000, enabled=False)
        self.finalize(deposit=212, token=THIRD_TOKEN, amount=500, expect=243)
        self.finalize(deposit=213, token=SECOND_TOKEN, amount=10**18)

    def test_several_tokens_stay_separate_per_source_chain(self):
        self.register(SECOND_TOKEN, 4, 10**18, 10**19, chain=1)
        self.register(SECOND_TOKEN, 4, 10**18, 10**19, chain=2)
        self.register(THIRD_TOKEN, 5, 500, 5000, chain=2)
        self.finalize(deposit=220, token=SECOND_TOKEN, amount=10**18, chain=2)
        self.confirm_token(token=SECOND_TOKEN, amount=10**18, deposit=220, chain=2)
        self.finalize(deposit=221, token=THIRD_TOKEN, amount=500, chain=2)
        self.confirm_token(token=THIRD_TOKEN, amount=500, deposit=221, chain=2)
        self.assertEqual(int(self.token_limits(4, chain=1)["outstanding"]), 0)
        self.assertEqual(int(self.token_limits(4, chain=2)["outstanding"]), 10**18)
        self.assertEqual(int(self.token_limits(5, chain=2)["outstanding"]), 500)
        self.finalize(deposit=222, token=THIRD_TOKEN, amount=500, chain=1, expect=241)

    def test_token_identity_cannot_be_reassigned(self):
        self.register(SECOND_TOKEN, 4, 100, 1000)
        self.register(THIRD_TOKEN, 4, 100, 1000, expect=242)
        self.register(SECOND_TOKEN, 5, 100, 1000, expect=242)
        self.assertEqual(int(self.token_limits(4)["evmToken"], 0), SECOND_TOKEN)
        self.assertFalse(self.token_limits(5)["listed"])

    def test_lowering_or_closing_deposits_does_not_strand_a_prior_payout(self):
        self.register(SECOND_TOKEN, 4, 10**18, 10**19)
        self.confirm_token()
        self.register(SECOND_TOKEN, 4, 10**18, 10**18, enabled=False)
        config = self.token_limits()
        self.assertEqual(int(config["outstanding"]), 10**18)
        self.assertEqual(int(config["dailyLimit"]), 10**18)
        self.finalize(token=SECOND_TOKEN, amount=1, expect=243)
        self.withdraw_token(10**18)
        self.assertEqual(int(self.token_limits()["outstanding"]), 0)

    def test_second_token_cannot_spend_another_chain_inventory(self):
        for chain in (1, 2): self.register(SECOND_TOKEN, 4, 10**18, 10**19, chain=chain)
        self.confirm_token(chain=1)
        result = self.withdraw_token(10**18, chain=2)
        self.assertEqual(int(self.call("testLastRefusal")["response"]["reason"]), 236)
        self.assertEqual(int(self.token_limits(chain=1)["outstanding"]), 10**18)
        self.assertEqual(int(self.token_limits(chain=2)["outstanding"]), 0)
        self.withdraw_token(10**18, chain=1)
        self.assertEqual(int(self.token_limits(chain=1)["outstanding"]), 0)

    def test_registry_survives_upgrade_with_per_token_principal(self):
        self.register(SECOND_TOKEN, 4, 10**18, 10**19)
        self.confirm_token()
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        config = self.token_limits()
        self.assertTrue(config["listed"])
        self.assertEqual(int(config["evmToken"], 0), SECOND_TOKEN)
        self.assertEqual((int(config["maxTvl"]), int(config["dailyLimit"])), (10**18, 10**19))
        self.assertEqual(int(config["outstanding"]), 10**18)
        self.bind(1)
        self.withdraw_token(10**18)
        self.assertEqual(int(self.token_limits()["outstanding"]), 0)

    def test_legacy_upgrade_prefix_keeps_usdc_balances_and_rejects_unknown_assets(self):
        before = self.limits()["outstanding"]
        self.register(SECOND_TOKEN, 4, 100, 1000)
        self.call("testLegacyUpgrade")
        self.assertEqual(self.limits()["outstanding"], before)
        self.assertFalse(self.token_limits()["listed"])
        self.bind(1)
        self.refund(self.withdraw(TRANSFER), TRANSFER, 1_000_000_000, 247)
        self.register(USDC_TOKEN, 3, TVL, DAILY)
        self.assertEqual(self.withdraw(TRANSFER)["messages"], [])
        self.assertEqual(int(self.limits()["outstanding"]), int(before) - TRANSFER)

    def test_unregistered_usdc_is_refused_until_the_owner_sets_a_daily_limit(self):
        self.outstanding_fixture(3, TRANSFER)
        self.bind(3)
        self.assertEqual(self.limits(3), {"maxTvl": "0", "dailyLimit": "0", "outstanding": str(TRANSFER)})
        self.assertEqual(self.window(3, chain=3), (0, 0))
        self.refund(self.withdraw(TRANSFER, chain=3), TRANSFER, 1_000_000_000, 247)
        self.register(USDC_TOKEN, 3, TVL, TRANSFER, chain=3, expect=0)
        self.register(USDC_TOKEN, 3, TVL, 0, chain=3, expect=242)
        config = self.token_limits(token_id=3, chain=3)
        self.assertEqual(int(config["dailyLimit"]), TRANSFER)
        result = self.withdraw(TRANSFER, chain=3)
        self.assertEqual(result["messages"], [])
        self.assertEqual(int(self.limits(chain=3)["outstanding"]), 0)

    def test_usdc_to_a_recipient_that_is_not_20_bytes_is_refunded_with_246(self):
        outstanding = self.limits()["outstanding"]
        for recipient in ["11" * 21, "11" * 19, "11" * 64]:
            self.refund(self.withdraw(TRANSFER, recipient=recipient), TRANSFER, 1_000_000_000, 246)
        result = self.call("testWithdrawPaddedRecipient", {"dstChainId": "1"},
                           source=SENDER, ecc=TRANSFER, shell=1_000_000_000)
        self.refund(result, TRANSFER, 1_000_000_000, 246)
        self.assertEqual(self.limits()["outstanding"], outstanding)
        self.assertEqual(self.window(), (DAILY, 0))
        self.assertEqual(self.withdraw(TRANSFER)["messages"], [])

    def test_unregistered_usdc_with_nothing_outstanding_is_refused_with_247(self):
        self.bind(3)
        self.assertEqual(self.limits(3)["outstanding"], "0")
        self.refund(self.withdraw(TRANSFER, chain=3), TRANSFER, 1_000_000_000, 247)

    def test_tvl_reduction_cannot_invalidate_an_accepted_deposit(self):
        amount = 10**18
        self.register(SECOND_TOKEN, 4, amount * 10, amount)
        self.confirm_token(deposit=100)
        self.finalize(deposit=101, amount=amount, token=SECOND_TOKEN)
        self.register(SECOND_TOKEN, 4, amount, amount, expect=242)
        self.confirm_token(deposit=101)
        self.assertEqual(int(self.token_limits()["outstanding"]), amount * 2)

    def test_usdc_registration_has_no_protocol_caps(self):
        self.register(USDC_TOKEN, 3, 1000 * TVL, 1000 * DAILY)
        self.assertEqual(self.limits(), {"maxTvl": str(1000 * TVL), "dailyLimit": str(1000 * DAILY),
                                         "outstanding": str(TVL - TRANSFER)})
        self.register(USDC_TOKEN, 3, 1000 * TVL - 1, DAILY, expect=242)
        self.register(USDC_TOKEN, 3, 1000 * TVL, 0, expect=242)
        self.register(USDC_TOKEN, 3, 1000 * TVL, 1)
        self.assertEqual(self.window(), (1, 0))

    def test_issue_98_values(self):
        limits = self.limits()
        self.assertEqual(int(limits["maxTvl"]), TVL)
        self.assertEqual(int(limits["dailyLimit"]), DAILY)
        self.assertEqual(self.limits(9), {"maxTvl": "0", "dailyLimit": "0", "outstanding": "0"})
        config = self.token_limits(3, chain=9)
        self.assertEqual((config["listed"], int(config["evmToken"], 0), config["maxTvl"],
                          config["dailyLimit"], config["outstanding"], config["depositsEnabled"]),
                         (False, 0, "0", "0", "0", False))

    def test_finalize_refuses_before_accept_within_the_gas_credit(self):
        self.call("testStopAtAccept")
        result = self.finalize(anchor=False, expect=224)
        self.assertLess(result["gas_used"], GAS_CREDIT)
        result = self.finalize(expect=ACCEPT_REACHED)
        self.assertLess(result["gas_used"], GAS_CREDIT)
        # Every refusal of a proven receipt comes before accept, so the bridge pays for none.
        foreign = [vectors.deposit_log(43, 1, 1, 43, USDC_TOKEN)]
        for kwargs, code in (({"logs": [TRANSFER_LOG], "log_index": 0}, 244),
                             ({"logs": foreign, "log_index": 0}, 222),
                             ({"token": SECOND_TOKEN}, 241),
                             ({"receipt": vectors.receipt([TRANSFER_LOG], status=0), "log_index": 0}, 308)):
            result = self.finalize(expect=code, **kwargs)
            self.assertLess(result["gas_used"], GAS_CREDIT, code)
        # A receipt with 120 transfers before its deposit is still checked within the credit.
        logs = [TRANSFER_LOG] * 120 + [vectors.deposit_log(42, 7, 1, 43, USDC_TOKEN)]
        result = self.finalize(logs=logs, log_index=120, expect=ACCEPT_REACHED)
        self.assertLess(result["gas_used"], GAS_CREDIT)
        self.call("setPaused", {"paused": True}, signed=True)
        result = self.finalize(expect=231)
        self.assertLess(result["gas_used"], GAS_CREDIT)

    def test_a_deposit_over_the_gas_credit_is_finalized_from_a_wallet(self):
        # 250 transfers before the deposit in its receipt: checking it takes more gas than an
        # external message may spend before accept, so a node refuses the external message.
        # A wallet sends the same arguments as an internal message, whose value pays
        # for the check.
        logs = [TRANSFER_LOG] * 250 + [vectors.deposit_log(42, 8, 1, 43, USDC_TOKEN)]
        v = vectors.synthetic(vectors.receipt(logs))
        self.anchor(v)
        self.deployed(self.submit(v, log_index=250, source=SENDER, shell=2_000_000_000), 8)
        self.call("testStopAtAccept")
        result = self.submit(v, log_index=250, expect=ACCEPT_REACHED)
        self.assertGreater(result["gas_used"], GAS_CREDIT)

    def test_no_per_transfer_cap_on_usdc(self):
        big = (1 << 64) - 1
        self.deployed(self.finalize(deposit=8, amount=big), 8)
        self.confirm(deposit=8, amount=big)
        self.assertEqual(int(self.limits()["outstanding"]), TVL - TRANSFER + big)
        self.register(USDC_TOKEN, 3, TVL, big)
        self.assertEqual(self.withdraw(big)["messages"], [])
        self.assertEqual(int(self.limits()["outstanding"]), TVL - TRANSFER)
        self.assertEqual(self.window(), (big, big))

    def test_the_tvl_cap_is_left_to_the_evm_bridge(self):
        self.seed(TVL)
        self.deployed(self.finalize(deposit=5, amount=TRANSFER), 5)
        self.confirm(deposit=5)
        self.assertEqual(int(self.limits()["outstanding"]), TVL + TRANSFER)

    def tip3_limits(self):
        return {k: int(v) for k, v in self.call("getTip3MintLimits")["response"].items()}

    def set_tip3_limits(self, cap, daily, **kwargs):
        return self.call("setTip3MintLimits", {"cap": str(cap), "dailyLimit": str(daily)},
                         signed=True, **kwargs)

    def tip3_mint(self, amount, *, source=SENDER, expect=0):
        return self.call("onTransferReceived", {"from": "0:" + "cd" * 32, "value1": BRIDGE,
                          "value": str(amount), "value3": str(amount)}, source=source, expect=expect)

    def test_tip3_gateway_is_explicitly_configured_and_requires_its_wallet(self):
        queued = self.tip3_mint(1)
        self.assertEqual(queued["messages"], [])
        self.assertEqual(self.pending_tip3(), 1)
        self.set_tip3_limits(TRANSFER, TRANSFER)
        self.tip3_mint(1, source="0:" + "ef" * 32, expect=207)
        self.tip3_mint(0, expect=204)
        self.tip3_mint(TRANSFER)
        self.assertEqual(self.tip3_limits()["minted"], TRANSFER)
        self.tip3_mint(1)
        self.assertEqual(self.pending_tip3(), 2)
        self.claim_tip3(1, expect=235)
        self.assertEqual(self.tip3_limits()["minted"], TRANSFER)
        self.assertEqual(self.bridged(), (TVL - TRANSFER, 0))

    def test_tip3_gateway_enforces_utc_day_and_never_resets_the_total_budget(self):
        self.at(10 * 86400 + 86399)
        self.set_tip3_limits(3 * TRANSFER, TRANSFER)
        self.tip3_mint(TRANSFER)
        queued = self.tip3_mint(1)
        self.assertEqual(queued["messages"], [])
        self.claim_tip3(1, expect=247)
        self.set_tip3_limits(3 * TRANSFER, TRANSFER)
        queued = self.tip3_mint(1)
        self.assertEqual(queued["messages"], [])
        self.claim_tip3(1, expect=247)
        self.at(11 * 86400)
        self.tip3_mint(TRANSFER)
        self.assertEqual(self.tip3_limits(), {"cap": 3 * TRANSFER, "dailyLimit": TRANSFER,
                                             "minted": 2 * TRANSFER, "todayMinted": TRANSFER})
        self.set_tip3_limits(TRANSFER, TRANSFER, expect=235)
        self.set_tip3_limits(3 * TRANSFER, 0)
        self.at(12 * 86400)
        queued = self.tip3_mint(1)
        self.assertEqual(queued["messages"], [])
        self.claim_tip3(1, expect=247)

    def test_tip3_pause_and_upgrade_preserve_the_mint_budget(self):
        self.set_tip3_limits(3 * TRANSFER, 2 * TRANSFER)
        self.tip3_mint(TRANSFER)
        before = self.tip3_limits()
        self.call("setPaused", {"paused": True}, signed=True)
        queued = self.tip3_mint(1)
        self.assertEqual(queued["messages"], [])
        self.assertEqual(self.pending_tip3(), 1)
        self.claim_tip3(1, expect=231)
        self.call("setPaused", {"paused": False}, signed=True)
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        self.assertEqual(self.tip3_limits(), before)
        self.tip3_mint(TRANSFER)
        queued = self.tip3_mint(1)
        self.assertEqual(queued["messages"], [])
        self.claim_tip3(1, expect=247)

    def pending_tip3(self):
        return int(self.call("getPendingTip3Conversion", {"owner": "0:" + "cd" * 32})[
            "response"]["amount"])

    def claim_tip3(self, amount, *, source="0:" + "cd" * 32, expect=0):
        return self.call("claimTip3Conversion", {"amount": str(amount)}, source=source, expect=expect)

    def test_tip3_deferred_conversion_can_be_claimed_after_the_utc_reset(self):
        self.at(10 * 86400 + 86399)
        self.set_tip3_limits(2 * TRANSFER, TRANSFER)
        self.tip3_mint(TRANSFER)
        # The TIP-3 wallet has committed the transfer before this callback.
        queued = self.tip3_mint(TRANSFER)
        self.assertEqual(queued["messages"], [])
        self.assertEqual(self.pending_tip3(), TRANSFER)
        self.assertEqual(self.tip3_limits()["minted"], TRANSFER)
        self.claim_tip3(TRANSFER, expect=247)
        self.claim_tip3(1, source=SENDER, expect=249)
        self.claim_tip3(0, expect=204)
        self.assertEqual(self.pending_tip3(), TRANSFER)
        self.at(11 * 86400)
        paid = self.claim_tip3(TRANSFER)
        self.assertEqual(self.pending_tip3(), 0)
        self.assertEqual(self.tip3_limits()["minted"], 2 * TRANSFER)
        self.assertEqual(paid["messages"][0]["destination"], "0:" + "cd" * 32)
        self.claim_tip3(1, expect=249)

    def test_tip3_pending_claim_survives_pause_upgrade_and_closed_budget(self):
        self.set_tip3_limits(2 * TRANSFER, TRANSFER)
        self.call("setPaused", {"paused": True}, signed=True)
        self.tip3_mint(TRANSFER)
        self.assertEqual(self.pending_tip3(), TRANSFER)
        self.assertEqual(self.tip3_limits()["minted"], 0)
        self.claim_tip3(TRANSFER, expect=231)
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        self.assertEqual(self.pending_tip3(), TRANSFER)
        self.set_tip3_limits(2 * TRANSFER, 0)
        self.claim_tip3(TRANSFER, expect=247)
        self.set_tip3_limits(2 * TRANSFER, TRANSFER)
        self.claim_tip3(TRANSFER + 1, expect=249)
        self.claim_tip3(TRANSFER // 2)
        self.assertEqual(self.pending_tip3(), TRANSFER // 2)
        self.claim_tip3(TRANSFER // 2)
        self.assertEqual(self.pending_tip3(), 0)
        self.assertEqual(self.tip3_limits()["minted"], TRANSFER)

    def test_tip3_transfer_above_mint_width_remains_claimable_in_chunks(self):
        large = 1 << 64
        self.set_tip3_limits(large, large)
        queued = self.tip3_mint(large)
        self.assertEqual(queued["messages"], [])
        self.assertEqual(self.pending_tip3(), large)
        self.claim_tip3(large, expect=214)
        self.assertEqual(self.pending_tip3(), large)
        self.claim_tip3(TRANSFER)
        self.assertEqual(self.pending_tip3(), large - TRANSFER)
        self.assertEqual(self.tip3_limits()["minted"], TRANSFER)

    def test_deposit_credit_does_not_use_the_tip3_wallet_owner_identity(self):
        self.prepare_payout_voucher()
        payout = self.delivered_payout(self.confirm())
        self.assertEqual(int(payout["value"]["other"]["3"]), TRANSFER)
        self.assertNotEqual(payout["source"], BRIDGE)
        self.assertEqual(int(self.limits()["outstanding"]), TVL)

    def voucher_payment(self, *, source=BRIDGE, ecc=None, expect=0, function="pay"):
        params = {"recipient": "43", "tokenId": 3, "amount": str(TRANSFER)} if function == "pay" else {}
        result = json.loads(command([
            DEBUGGER, "run", "-i", str(self.payout_voucher), "-a", str(self.voucher_abi), "--json",
            "--address", self.payout_address, "--internal", "--message-source", source,
            "--message-value", "1000000000", "--message-ecc",
            json.dumps({"3": str(TRANSFER)} if ecc is None else ecc),
            "-m", function, "-p", json.dumps(params)]))
        self.assertEqual(result["exit_code"], expect)
        if expect:
            self.assertEqual(result["messages"], [])
        return result

    def test_voucher_payment_requires_the_bridge_and_exact_currency(self):
        self.prepare_payout_voucher()
        self.voucher_payment(source=SENDER, expect=207)
        self.voucher_payment(ecc={}, expect=217)
        self.voucher_payment(ecc={"4": str(TRANSFER)}, expect=221)
        self.voucher_payment(ecc={"3": str(TRANSFER - 1)}, expect=204)
        self.voucher_payment(ecc={"3": str(TRANSFER), "4": "1"}, expect=217)
        self.assertEqual(len(self.voucher_payment()["messages"]), 1)

    def test_paid_voucher_cannot_pay_again_or_release_the_replay_marker(self):
        self.prepare_payout_voucher()
        self.delivered_payout(self.confirm())
        self.voucher_payment(expect=248)
        self.voucher_payment(function="release", ecc={}, expect=248)

    def test_confirmation_enforces_the_sender_and_no_cap(self):
        self.confirm(source=SENDER, expect=207)
        self.confirm(amount=TRANSFER + 1)
        self.assertEqual(int(self.limits()["outstanding"]), TVL + 1)

    def test_each_network_has_its_own_balance(self):
        self.seed(TVL, TVL)
        self.withdraw(TRANSFER, chain=1)
        self.assertEqual(int(self.limits(1)["outstanding"]), TVL - TRANSFER)
        self.assertEqual(int(self.limits(2)["outstanding"]), TVL)
        self.finalize(chain=1)
        self.confirm(chain=1)
        self.assertEqual(int(self.limits(1)["outstanding"]), TVL)

    def test_another_networks_inventory_cannot_cover_a_burn(self):
        self.seed(0, TRANSFER)
        self.refund(self.withdraw(TRANSFER, chain=1), TRANSFER, 1_000_000_000, 236)
        self.assertEqual(int(self.limits(1)["outstanding"]), 0)
        self.assertEqual(int(self.limits(2)["outstanding"]), TRANSFER)

    def test_a_chain_without_an_evm_bridge_refuses_before_any_limit(self):
        self.assertEqual(self.evm_bridge(1), EVM_BRIDGE)
        self.bind(1, 0)
        self.assertEqual(self.evm_bridge(1), 0)
        self.assertEqual(self.evm_bridge(2), EVM_BRIDGE)
        self.refund(self.withdraw(TRANSFER + 1, chain=1), TRANSFER + 1, 1_000_000_000, 239)
        self.refund(self.withdraw(1_000_000, chain=1), 1_000_000, 1_000_000_000, 239)
        self.refund(self.withdraw(1_000_000, chain=7), 1_000_000, 1_000_000_000, 239)
        self.assertEqual(int(self.limits(1)["outstanding"]), TVL - TRANSFER)
        self.bind(1)
        self.assertTrue(self.withdraw(1_000_000, chain=1)["vm_success"])
        self.assertEqual(int(self.limits(1)["outstanding"]), TVL - TRANSFER - 1_000_000)

    def test_owner_recovery_credits_only_the_source_chain_without_a_tvl_cap(self):
        self.seed(0, TVL)
        args = {"recipient": SENDER, "value": str(TRANSFER), "nonce": "1", "chainId": "2"}
        self.call("mintAndSendBridged", args, signed=True)
        self.assertEqual(int(self.limits(2)["outstanding"]), TVL + TRANSFER)
        args.update(chainId="1", value=str(TRANSFER + 1), nonce="2")
        self.call("mintAndSendBridged", args, signed=True)
        self.assertEqual(int(self.limits(1)["outstanding"]), TRANSFER + 1)
        self.assertEqual(int(self.limits(2)["outstanding"]), TVL + TRANSFER)
        self.withdraw(TRANSFER + 1, chain=1)
        self.assertEqual(int(self.limits(1)["outstanding"]), 0)
        args.update(value=str(TRANSFER), nonce="3")
        self.call("mintAndSendBridged", args, signed=True)
        self.assertEqual(int(self.limits(1)["outstanding"]), TRANSFER)
        self.fund(TVL - TRANSFER, chain=2)
        self.assertEqual(int(self.limits(2)["outstanding"]), 2 * TVL)

    def test_refund_preserves_large_ecc_amount_and_limits_shell(self):
        for amount in (1 << 64, (1 << 64) + 1, (1 << 128) + 1):
            for incoming in (1, 50_000_000, 100_000_000, 1_000_000_000):
                with self.subTest(amount=amount, incoming=incoming):
                    self.refund(self.withdraw(amount, shell=incoming), amount, incoming, 214)
                    self.assertEqual(int(self.limits()["outstanding"]), TVL - TRANSFER)

    def test_finalization_does_not_save_an_external_timestamp(self):
        self.seed(0)
        now = int(time.time() * 1000)
        self.finalize(header={"time": now + 600_000, "expire": int(time.time()) + 240})
        self.assertEqual(int(self.limits()["outstanding"]), 0)
        self.call("setPaused", {"paused": True}, signed=True,
                  header={"time": now, "expire": int(time.time()) + 240})

    def test_same_message_is_rejected_but_another_deposit_is_allowed(self):
        self.seed(0)
        header = {"time": int(time.time() * 1000), "expire": int(time.time()) + 240}
        self.finalize(header=header)
        self.finalize(header=header, expect=400)
        self.finalize(deposit=1, header=header)

    def test_replay_protection_survives_upgrade(self):
        header = {"time": int(time.time() * 1000), "expire": int(time.time()) + 240}
        self.call("setPaused", {"paused": True}, signed=True, header=header)
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        self.call("setPaused", {"paused": True}, signed=True, header=header, expect=400)

    def test_expiry_window_is_bounded(self):
        now = int(time.time())
        self.finalize(header={"expire": now + 600}, expect=401)
        self.finalize(header={"expire": now - 1}, expect=402)

    def test_a_chain_balance_alone_does_not_pay_out_an_empty_inventory(self):
        self.seed(0)
        self.outstanding_fixture(1, TRANSFER)
        self.assertEqual(int(self.limits(1)["outstanding"]), TRANSFER)
        self.refund(self.withdraw(1_000_000, chain=1), 1_000_000, 1_000_000_000, 233)

    def test_an_upgrade_keeps_both_inventory_checks(self):
        self.seed(TRANSFER)
        self.outstanding_fixture(1, 0)
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        self.bind(1)
        self.refund(self.withdraw(1_000_000, chain=1), 1_000_000, 1_000_000_000, 236)
        self.outstanding_fixture(1, TRANSFER)
        result = self.withdraw(1_000_000, chain=1)
        self.assertTrue(result["vm_success"])
        self.assertEqual(int(self.limits(1)["outstanding"]), TRANSFER - 1_000_000)
        bridged = self.call("getTotalBridged", {"tokenId": 3})["response"]
        self.assertEqual(int(bridged["burned"]), 1_000_000)

    def test_fund_treasury_resigned_retry_is_rejected_and_nonce_survives_upgrade(self):
        self.seed(0)
        nonce = int(self.call("getNonces")["response"]["mintNonce"]) + 1
        self.fund(TRANSFER, nonce=nonce)
        before = (self.bridged(), int(self.limits(1)["outstanding"]))
        self.fund(TRANSFER, nonce=nonce, expect=215)
        self.fund(TRANSFER, nonce=nonce + 2, expect=215)
        self.assertEqual((self.bridged(), int(self.limits(1)["outstanding"])), before)
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        self.bind(1)
        self.fund(TRANSFER, nonce=nonce, expect=215)
        self.assertEqual((self.bridged(), int(self.limits(1)["outstanding"])), before)
        self.fund(TRANSFER, nonce=nonce + 1)
        self.assertEqual(self.bridged(), (2 * TRANSFER, 0))
        self.assertEqual(int(self.limits(1)["outstanding"]), 2 * TRANSFER)

    def test_split_counter_upgrade_migrates_zero_and_orphan_usdc(self):
        for amount, with_registry in ((TRANSFER, True), (0, True), (TRANSFER, False)):
            with self.subTest(amount=amount, with_registry=with_registry):
                self.seed(0, amount)
                self.call("testUpgradeFromSplitCounter", {"chainId": "2", "amount": str(amount),
                    "withRegistry": with_registry, "format": 1})
                self.assertEqual(int(self.limits(2)["outstanding"]), amount)
                stored = self.call("testStoredOutstanding", {"chainId": "2", "tokenId": "3"})["response"]
                self.assertEqual(int(stored["value0"]), amount)
                self.bind(2)
                self.register(USDC_TOKEN, 3, TVL, DAILY, chain=2, enabled=False)
                self.assertEqual(int(self.limits(2)["outstanding"]), amount)
                if amount:
                    self.assertEqual(self.withdraw(amount, chain=2)["messages"], [])
                    self.assertEqual(int(self.limits(2)["outstanding"]), 0)

    def test_upgrade_rejects_unknown_or_mixed_counter_formats(self):
        self.seed(TRANSFER)
        before = (self.bridged(), int(self.limits(1)["outstanding"]))
        for format_value in (2, 3):
            with self.subTest(format_value=format_value):
                self.call("testUpgradeFromSplitCounter", {"chainId": "1", "amount": str(TRANSFER),
                    "withRegistry": True, "format": format_value}, expect=242)
                self.assertEqual((self.bridged(), int(self.limits(1)["outstanding"])), before)

    def test_registry_holds_funded_counters_for_every_token_across_upgrades(self):
        self.seed(0)
        self.register(SECOND_TOKEN, 4, TVL, DAILY, enabled=False)
        self.fund(TRANSFER)
        self.fund(2 * TRANSFER, token_id=4)
        for _ in range(3):
            for token_id, expected in ((3, TRANSFER), (4, 2 * TRANSFER)):
                stored = self.call("testStoredOutstanding", {"chainId": "1", "tokenId": str(token_id)})["response"]
                self.assertEqual(int(stored["value0"]), expected)
                self.assertEqual(self.bridged(token_id), (expected, 0))
            self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)

    def test_fund_treasury_keeps_headroom_for_the_largest_voucher_confirmation(self):
        # The voucher confirmation adds the deposit to this counter after its voucher is spent:
        # a counter near 2^128 would abort it there, with nothing paid and nothing to retry.
        ceiling, largest_deposit = 2**127 - 1, 2**64 - 1
        before = TVL - TRANSFER
        for amount in (ceiling + 1, 2**128 - 1):
            self.fund(amount, expect=214)
        self.assertEqual(int(self.limits(1)["outstanding"]), before)
        self.fund(ceiling - before)
        self.assertEqual(self.bridged(), (ceiling, 0))
        self.fund(1, expect=214)
        self.fund(1, chain=2, expect=214)
        self.assertEqual(int(self.limits(2)["outstanding"]), 0)
        self.assertEqual(int(self.limits(1)["outstanding"]), ceiling)
        self.deployed(self.finalize(deposit=5, amount=largest_deposit), 5)
        self.confirm(deposit=5, amount=largest_deposit)
        self.assertEqual(int(self.limits(1)["outstanding"]), ceiling + largest_deposit)
        self.assertEqual(self.bridged(), (ceiling + largest_deposit, 0))

    def test_fund_treasury_accepts_a_sum_larger_than_one_deposit(self):
        # One deposit is at most 2^64 - 1; a chain's balance is their sum and goes past that.
        largest_deposit = 2**64 - 1
        self.seed(0)
        self.fund(largest_deposit)
        self.deployed(self.finalize(deposit=5, amount=largest_deposit), 5)
        self.confirm(deposit=5, amount=largest_deposit)
        made = int(self.limits(1)["outstanding"])
        self.assertEqual(made, 2 * largest_deposit)
        self.fund(made)
        self.assertEqual(int(self.limits(1)["outstanding"]), 2 * made)
        self.assertEqual(self.bridged(), (2 * made, 0))

    def test_fund_treasury_is_additive_without_mint_and_persists_across_upgrade(self):
        self.seed(TRANSFER, TRANSFER)
        self.withdraw(TRANSFER)
        balances = self.call("getNonces")["response"]
        header = {"time": int(time.time() * 1000), "expire": int(time.time()) + 240}
        first_nonce = int(balances["mintNonce"]) + 1
        result = self.fund(TRANSFER + 1, header=header, nonce=first_nonce)
        self.assertEqual(result["messages"], [])
        self.fund(2 * TRANSFER)
        self.assertEqual(self.bridged(), (5 * TRANSFER + 1, TRANSFER))
        expected_nonces = {**balances, "mintNonce": str(first_nonce + 1)}
        self.assertEqual(self.call("getNonces")["response"], expected_nonces)
        self.assertEqual(int(self.limits(1)["outstanding"]), 3 * TRANSFER + 1)
        self.assertEqual(int(self.limits(2)["outstanding"]), TRANSFER)
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        self.assertEqual(self.bridged(), (5 * TRANSFER + 1, TRANSFER))
        self.assertEqual(int(self.limits(1)["outstanding"]), 3 * TRANSFER + 1)
        self.assertEqual(int(self.limits(2)["outstanding"]), TRANSFER)
        self.assertEqual(self.window(), (DAILY, TRANSFER))
        self.fund(TRANSFER + 1, header=header, nonce=first_nonce, expect=400)
        self.bind(1)
        self.assertEqual(self.withdraw(3 * TRANSFER + 1)["messages"], [])
        self.assertEqual(int(self.limits(1)["outstanding"]), 0)
        self.assertEqual(self.bridged(), (5 * TRANSFER + 1, 4 * TRANSFER + 1))

    def test_fund_treasury_refuses_unauthorized_or_unbound_credits(self):
        self.set_bridge_token(NACKL_TOKEN, 1, TVL, DAILY)
        self.register(USDC_TOKEN, 3, TVL, DAILY, chain=4)
        self.bind(3)
        before = self.bridged()
        self.fund(TRANSFER, signed=False, expect=209)
        self.fund(TRANSFER, chain=0, expect=242)
        self.fund(TRANSFER, chain=3, expect=241)
        self.fund(TRANSFER, chain=4, expect=239)
        self.fund(TRANSFER, token_id=1, expect=242)
        self.fund(TRANSFER, token_id=4, expect=241)
        self.fund(0, expect=204)
        self.assertEqual(self.bridged(), before)
        self.assertEqual(int(self.limits(1)["outstanding"]), TVL - TRANSFER)
        for chain in (2, 3, 4):
            self.assertEqual(int(self.limits(chain)["outstanding"]), 0)
        self.assertEqual(int(self.token_limits(token_id=1)["outstanding"]), 0)

    def test_fund_treasury_rejects_a_chain_sum_above_the_ceiling(self):
        self.seed(0)
        # A legacy upgrade can carry a larger chain counter than global inventory.
        self.outstanding_fixture(1, 2**127 - 1)
        self.fund(1, expect=214)
        self.assertEqual(self.bridged(), (0, 0))
        self.assertEqual(int(self.limits(1)["outstanding"]), 2**127 - 1)

    def test_fund_treasury_credits_only_the_registered_token(self):
        self.seed(TRANSFER)
        self.register(SECOND_TOKEN, 4, TVL, DAILY, enabled=False)
        self.fund(TRANSFER, token_id=4, chain=2, expect=241)
        self.fund(TRANSFER, token_id=4)
        self.assertEqual(self.bridged(4), (TRANSFER, 0))
        self.assertEqual(self.bridged(3), (TRANSFER, 0))
        self.assertEqual(int(self.token_limits(token_id=4)["outstanding"]), TRANSFER)
        self.assertEqual(int(self.limits(1)["outstanding"]), TRANSFER)

    def test_zerostate_backing_reaches_the_first_withdrawal(self):
        encoder = self.root / "BridgeZerostateData.tvc"
        shutil.copyfile(REPO / "contracts/an/zerostate/BridgeZerostateData.tvc", encoder)
        result = json.loads(command([
            DEBUGGER, "run", "-i", str(encoder), "-a",
            str(REPO / "contracts/an/zerostate/BridgeZerostateData.abi.json"),
            "--address", "0:" + "22" * 32, "--json", "--decode-out-messages",
            "--abi-header", json.dumps({"expire": int(time.time()) + 240}),
            "-m", "getBridgeData", "-p", json.dumps({
                "pubkey": "0x" + self.keys["public"], "mintNonce": "0",
                "usdcWallet": "0:" + "00" * 32, "totalMinted": "0",
                "mintAccumulatorNonce": "0",
                "mintedKeys": ["3"], "mintedValues": [str(TRANSFER + 1)],
                "burnedKeys": [], "burnedValues": [], "usdcChainId": "2",
                "depositVoucherCode": self.voucher_code,
            }),
        ]))
        self.assertEqual(result["exit_code"], 0)
        wire = self.call("testZerostateRegistry", {"cell": result["response"]["value0"],
                                                 "chainId": "2"})["response"]
        self.assertEqual(wire["legacyEmpty"], True)
        self.assertEqual(int(wire["stored"]), TRANSFER + 1)
        self.assertEqual(int(wire["format"]), 2)
        self.call("testLoadZerostate", {"cell": result["response"]["value0"]})
        self.bind(2)
        self.register(USDC_TOKEN, 3, 0, DAILY, chain=2, enabled=False)
        self.assertEqual(self.bridged(), (TRANSFER + 1, 0))
        self.assertEqual(int(self.limits(1)["outstanding"]), 0)
        self.assertEqual(int(self.limits(2)["outstanding"]), TRANSFER + 1)
        self.assertEqual(self.withdraw(TRANSFER + 1, chain=2)["messages"], [])
        self.assertEqual(self.bridged(), (TRANSFER + 1, TRANSFER + 1))
        self.assertEqual(int(self.limits(2)["outstanding"]), 0)

    def test_daily_window_refuses_and_recovers_after_25_hours(self):
        start = (int(time.time()) // HOUR) * HOUR + 60
        self.seed(TVL, TVL)
        self.register(USDC_TOKEN, 3, TVL, 3 * TRANSFER)
        self.nackl(daily_limit=5 * NACKL)
        self.at(start)
        self.assertEqual(self.withdraw(TRANSFER)["messages"], [])
        self.at(start + HOUR)
        self.assertEqual(self.withdraw(2 * TRANSFER)["messages"], [])
        self.assertEqual(self.window(), (3 * TRANSFER, 3 * TRANSFER))
        for later in (2 * HOUR, 24 * HOUR, 25 * HOUR - 61):
            with self.subTest(later=later):
                self.at(start + later)
                self.refund(self.withdraw(1), 1, 1_000_000_000, 247)
                self.assertEqual(self.window(), (3 * TRANSFER, 3 * TRANSFER))
                self.assertEqual(int(self.limits()["outstanding"]), TVL - 3 * TRANSFER)
        self.assertEqual(self.withdraw(TRANSFER, chain=2)["messages"], [])
        self.assertEqual(self.window(chain=2), (DAILY, TRANSFER))
        self.assertEqual(self.lock(5 * NACKL)["messages"], [])
        self.assertEqual(self.window(1), (5 * NACKL, 5 * NACKL))
        self.lock(1)
        self.assertEqual(self.reason(), 247)
        self.assertEqual(self.window(), (3 * TRANSFER, 3 * TRANSFER))
        self.at(start + 25 * HOUR - 60)
        self.assertEqual(self.window(), (3 * TRANSFER, 2 * TRANSFER))
        self.assertEqual(self.withdraw(TRANSFER)["messages"], [])
        self.refund(self.withdraw(1), 1, 1_000_000_000, 247)
        self.assertEqual(self.window(), (3 * TRANSFER, 3 * TRANSFER))
        self.at(start + 26 * HOUR)
        self.assertEqual(self.window(), (3 * TRANSFER, TRANSFER))
        self.refund(self.withdraw(2 * TRANSFER + 1), 2 * TRANSFER + 1, 1_000_000_000, 247)
        self.assertEqual(self.withdraw(2 * TRANSFER)["messages"], [])
        self.assertEqual(self.window(1), (5 * NACKL, 5 * NACKL))
        self.assertEqual(int(self.limits()["outstanding"]), TVL - 6 * TRANSFER)
        self.assertEqual(int(self.limits(2)["outstanding"]), TVL - TRANSFER)

    def test_one_withdrawal_above_the_daily_limit_is_refused_and_a_raise_applies_at_once(self):
        self.register(USDC_TOKEN, 3, TVL, TRANSFER)
        self.refund(self.withdraw(TRANSFER + 1), TRANSFER + 1, 1_000_000_000, 247)
        self.assertEqual(self.window(), (TRANSFER, 0))
        self.register(USDC_TOKEN, 3, TVL, TRANSFER + 1)
        self.assertEqual(self.withdraw(TRANSFER + 1)["messages"], [])
        self.assertEqual(self.window(), (TRANSFER + 1, TRANSFER + 1))

    def test_the_daily_window_survives_upgrade(self):
        start = (int(time.time()) // HOUR) * HOUR + 60
        self.register(USDC_TOKEN, 3, TVL, 2 * TRANSFER)
        self.at(start)
        self.withdraw(2 * TRANSFER)
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        self.at(start + HOUR)
        self.assertEqual(self.window(), (2 * TRANSFER, 2 * TRANSFER))
        self.bind(1)
        self.refund(self.withdraw(1), 1, 1_000_000_000, 247)
        self.at(start + 25 * HOUR)
        self.assertEqual(self.withdraw(TRANSFER)["messages"], [])

    def test_upgrade_preserves_both_networks(self):
        self.seed(TRANSFER, 2 * TRANSFER)
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        self.assertEqual(int(self.limits(1)["outstanding"]), TRANSFER)
        self.assertEqual(int(self.limits(2)["outstanding"]), 2 * TRANSFER)

    def test_production_voucher_forwards_the_second_token_and_round_trips_its_currency(self):
        amount = 10**18
        self.register(SECOND_TOKEN, 4, amount, amount * 10)
        usdc_before = self.limits()["outstanding"]
        deploy = self.finalize(token=SECOND_TOKEN, amount=amount)["messages"][0]
        voucher = self.root / "second-token-voucher.tvc"
        voucher.write_bytes(base64.b64decode(deploy["state_init"]))
        params = {"depositId": "0", "contractAddr": "42", "dappId": "0", "chainId": "1",
                  "amount": str(amount), "anAccount": "43", "evmToken": str(SECOND_TOKEN)}
        result = json.loads(command([
            DEBUGGER, "run", "-i", str(voucher), "-a", str(self.voucher_abi), "--json",
            "--address", deploy["destination"], "--internal", "--message-source", BRIDGE,
            "--message-value", "2000000000", "-m", "constructor", "-p", json.dumps(params)]))
        self.assertEqual(result["exit_code"], 0)
        self.assertEqual(len(result["messages"]), 1)
        callback = json.loads(command(["tvm-cli", "-j", "decode", "msg",
                                       result["messages"][0]["boc"], "--abi", str(self.abi)]))
        body = callback["BodyCall"]["confirmTokenDeposit"]
        self.assertEqual(int(body["evmToken"], 0), SECOND_TOKEN)
        self.assertEqual(callback["Header"]["destination"], BRIDGE)
        self.call("confirmTokenDeposit", body, source=callback["Header"]["source"])
        self.assertEqual(int(self.token_limits()["outstanding"]), amount)
        self.assertEqual(self.limits()["outstanding"], usdc_before)
        self.withdraw_token(amount)
        self.assertEqual(int(self.token_limits()["outstanding"]), 0)
        self.assertEqual(self.limits()["outstanding"], usdc_before)

    def test_voucher_constructor_replay_cannot_send_a_second_confirmation(self):
        deploy = self.finalize()["messages"][0]
        self.assertEqual(int(self.limits()["outstanding"]), TVL - TRANSFER)
        voucher = self.root / "voucher-case.tvc"
        voucher.write_bytes(base64.b64decode(deploy["state_init"]))
        abi = self.voucher_abi
        params = {"depositId": "0", "contractAddr": "42", "dappId": "0", "chainId": "1",
                  "amount": str(TRANSFER), "anAccount": "43", "evmToken": str(USDC_TOKEN)}
        call = [DEBUGGER, "run", "-i", str(voucher), "-a", str(abi), "--json",
                "--address", deploy["destination"], "--internal", "--message-source", BRIDGE,
                "--message-value", "2000000000", "-m", "constructor", "-p", json.dumps(params)]
        first = json.loads(command(call))
        self.assertEqual(first["exit_code"], 0)
        self.assertEqual(len(first["messages"]), 1)
        self.confirm()
        second = json.loads(command(call))
        self.assertEqual(second["exit_code"], 51)
        self.assertEqual(second["messages"], [])
        self.assertEqual(int(self.limits()["outstanding"]), TVL)

    def test_voucher_deletes_itself_only_when_the_bridge_releases_it(self):
        deploy = self.finalize()["messages"][0]
        voucher = self.root / "voucher-release.tvc"
        voucher.write_bytes(base64.b64decode(deploy["state_init"]))
        params = {"depositId": "0", "contractAddr": "42", "dappId": "0", "chainId": "1",
                  "amount": str(TRANSFER), "anAccount": "43", "evmToken": str(USDC_TOKEN)}
        built = json.loads(command([
            DEBUGGER, "run", "-i", str(voucher), "-a", str(self.voucher_abi), "--json",
            "--address", deploy["destination"], "--internal", "--message-source", BRIDGE,
            "--message-value", "2000000000", "-m", "constructor", "-p", json.dumps(params)]))
        self.assertEqual(built["exit_code"], 0)
        confirm = json.loads(command(["tvm-cli", "-j", "decode", "msg", built["messages"][0]["boc"], "--abi", str(self.abi)]))
        self.assertEqual(confirm["Header"]["bounce"], "false")
        call = [DEBUGGER, "run", "-i", str(voucher), "-a", str(self.voucher_abi), "--json",
                "--address", deploy["destination"], "--internal", "--message-value", "100000000",
                "-m", "release", "-p", "{}", "--message-source"]
        stranger = json.loads(command(call + [SENDER]))
        self.assertEqual(stranger["exit_code"], 207)
        self.assertEqual(stranger["messages"], [])
        released = json.loads(command(call + [BRIDGE]))
        self.assertEqual(released["exit_code"], 0)
        self.assertEqual([m["destination"] for m in released["messages"]], [BRIDGE])
        header = json.loads(command(["tvm-cli", "-j", "decode", "msg", released["messages"][0]["boc"], "--abi", str(self.abi)]))
        self.assertEqual(header["Header"]["bounce"], "false")

    # ------------------------------------------------------------ deposit receipt

    def test_a_proven_deposit_deploys_its_voucher(self):
        self.deployed(self.finalize(deposit=7), 7)

    def test_legacy_typed_and_arbitrum_receipts_all_prove(self):
        for i, tx_type in enumerate((0, 1, 2, 3, 4, 0x64, 0x68, 0x6a, 0x78)):
            with self.subTest(tx_type=tx_type):
                log = vectors.deposit_log(42, 10 + i, TRANSFER // 10, 43, USDC_TOKEN)
                receipt = vectors.receipt([TRANSFER_LOG, log], tx_type=tx_type)
                self.deployed(self.finalize(receipt=receipt), 10 + i)

    def test_the_deposit_log_is_the_one_at_log_index(self):
        logs = [vectors.deposit_log(42, 30, 1, 43, USDC_TOKEN), TRANSFER_LOG,
                vectors.deposit_log(42, 31, 2, 43, USDC_TOKEN)]
        self.deployed(self.finalize(logs=logs, log_index=0), 30)
        self.deployed(self.finalize(logs=logs, log_index=2), 31)
        self.finalize(logs=logs, log_index=1, expect=244)
        self.finalize(logs=logs, log_index=3, expect=307)
        self.finalize(logs=[], log_index=0, expect=307)

    def test_a_deposit_from_an_untrusted_emitter_is_refused(self):
        for emitter in (43, 0):
            with self.subTest(emitter=emitter):
                self.trust(1, 0)
                log = vectors.deposit_log(emitter, 40, 1, 43, USDC_TOKEN)
                self.finalize(logs=[log], log_index=0, expect=222)
        self.trust(2, 43)
        self.finalize(logs=[vectors.deposit_log(43, 40, 1, 43, USDC_TOKEN)], log_index=0, expect=222)

    def test_light_client_deployment_requires_a_supported_beacon_chain(self):
        lc = REPO / "contracts/an/0.81.1_compiled/exchange/EthBeaconLightClient.tvc"
        code = json.loads(command([DEBUGGER, "state-decode", "-s", str(lc)]))["code"]
        self.call("setLightClientCode", {"code": code}, signed=True)
        for chain in (0, 421614, 1, 11155111, 560048):
            supported = chain in (1, 11155111, 560048)
            params = {"l1ChainId": str(chain)}
            args = dict(params, pubkey="0x" + self.keys["public"], bootstrapCommittee="0", bootstrapPeriod="0")
            result = self.call("deployLightClient", args, signed=True, expect=0 if supported else 227)
            address = self.call("getLightClient", params)["response"]["value0"]
            if supported:
                self.assertTrue(address.startswith("0:"))
                self.assertEqual([m["destination"] for m in result["messages"]], [address] * 2)
            else:
                self.assertFalse(result.get("messages"))
                self.assertEqual(address, "")

    def test_light_client_retry_after_missing_deploy_or_initialize(self):
        lc = REPO / "contracts/an/0.81.1_compiled/exchange/EthBeaconLightClient"
        abi = str(lc.with_suffix(".abi.json"))
        code = json.loads(command([DEBUGGER, "state-decode", "-s", str(lc.with_suffix(".tvc"))]))["code"]
        self.call("setLightClientCode", {"code": code}, signed=True)
        chain = {"l1ChainId": "11155111"}
        args = dict(chain, pubkey="0x" + self.keys["public"], bootstrapCommittee="42", bootstrapPeriod="2")

        def registered():
            return self.call("getLightClient", chain)["response"]["value0"]

        def deploy(expire):
            messages = self.call("deployLightClient", args, signed=True, header={"expire": expire})["messages"]
            self.assertEqual([m["destination"] for m in messages], [registered()] * 2)
            return messages

        before = registered()
        refused = self.call("deployLightClient", dict(args, pubkey="0"), signed=True, expect=232)
        self.assertFalse(refused.get("messages"))
        self.assertEqual(registered(), before)

        # Lose both messages, then repeat the call with a fresh signature.
        expiry = int(time.time()) + 240
        first = deploy(expiry)
        address = registered()
        second = deploy(expiry + 1)
        self.assertEqual(registered(), address)
        self.assertEqual(first[0]["state_init"], second[0]["state_init"])

        tvc = self.root / "client.tvc"

        def run(method, message=None, expect=0):
            params, extra = {}, []
            if message:
                decoded = json.loads(command(["tvm-cli", "-j", "decode", "msg", message["boc"], "--abi", abi]))
                params = decoded["BodyCall"][method]
                extra = ["--internal", "--message-source", BRIDGE, "--message-value", decoded["Header"]["value"]]
            result = json.loads(command([DEBUGGER, "run", "-i", str(tvc), "-a", abi, "--json",
                                         "--address", address, "-m", method, "-p", json.dumps(params)] + extra))
            self.assertEqual(result["exit_code"], expect, method)
            return result.get("response")

        for initialized_late in (False, True):
            tvc.write_bytes(base64.b64decode(second[0]["state_init"]))
            run("constructor", second[0])
            self.assertEqual(int(run("getConfig")["ownerPubkey"], 0), 0)
            # If only initialize was lost, the account already exists. Deliver
            # the retry's initialize to that state without replacing its code.
            retry = deploy(expiry + 2) if initialized_late else second
            self.assertEqual(registered(), address)
            run("initialize", retry[1])
            config = run("getConfig")
            self.assertEqual(int(config["ownerPubkey"], 0), int(args["pubkey"], 0))
            self.assertEqual(int(config["l1ChainId"], 0), int(chain["l1ChainId"]))
            self.assertEqual(int(run("getCommitteeState")["currentCommittee"], 0), 42)
            run("initialize", retry[1], expect=257)

    def test_an_l1_bridge_is_trusted_under_one_chain_only(self):
        self.trust(2, 42, expect=228)
        self.assertFalse(self.trusted(2, 42))
        self.trust(1, 42)
        self.trust(2, 42, allowed=False)
        self.assertTrue(self.trusted(1, 42))
        self.assertEqual(self.trusted_chain(42), 1)
        self.trust(1, 42, allowed=False)
        self.assertFalse(self.trusted(1, 42))
        self.assertIsNone(self.trusted_chain(42))
        self.trust(2, 42)
        self.assertEqual(self.trusted_chain(42), 2)
        self.trust(1, 42, expect=228)
        self.assertFalse(self.trusted(1, 42))

    def test_a_deposit_made_on_one_chain_does_not_mint_under_another(self):
        v = vectors.synthetic(vectors.receipt([vectors.deposit_log(42, 49, 1, 43, USDC_TOKEN)]))
        self.anchor(v, chain=2)
        self.trust(2, 42, expect=228)
        self.submit(v, chain=2, log_index=0, expect=222)
        self.anchor(v, chain=1)
        self.deployed(self.submit(v, chain=1, log_index=0), 49)

    def test_an_upgrade_drops_the_trusted_set_and_the_chain_it_was_bound_to(self):
        self.call("updateCode", {"newcode": self.bridge_code, "userCell": ""}, signed=True)
        self.assertFalse(self.trusted(1, 42))
        self.assertIsNone(self.trusted_chain(42))
        self.trust(2, 42)
        self.assertEqual(self.trusted_chain(42), 2)

    def test_another_event_of_the_bridge_is_refused(self):
        withdrawal = vectors.keccak256(b"WithdrawalPaid(uint256,address,uint256,bytes32,uint256,address)")
        for topic0 in (withdrawal, vectors.LEGACY_DEPOSIT_TOPIC0, b"\0" * 32):
            with self.subTest(topic0=topic0.hex()):
                log = vectors.deposit_log(42, 41, 1, 43, USDC_TOKEN, topic0=topic0)
                self.finalize(logs=[log], log_index=0, expect=244)

    def test_a_deposit_log_of_another_shape_is_refused(self):
        legacy = vectors.deposit_log(42, 42, 1, 43, USDC_TOKEN, drop_words=1,
                                     topic0=vectors.LEGACY_DEPOSIT_TOPIC0)
        for log in (vectors.deposit_log(42, 42, 1, 43, USDC_TOKEN, drop_words=1),
                    vectors.deposit_log(42, 42, 1, 43, USDC_TOKEN, extra_words=1),
                    vectors.deposit_log(42, 42, 1, 43, USDC_TOKEN, extra_topics=1),
                    vectors.deposit_log(42, 42, 1, 43, USDC_TOKEN, drop_words=4), legacy):
            with self.subTest(log=log[2].hex()[:16]):
                self.finalize(logs=[log], log_index=0, expect=244)

    def test_a_deposit_log_inside_another_logs_data_is_refused(self):
        inner = vectors.rlp(list(vectors.deposit_log(42, 43, 1, 43, USDC_TOKEN)))
        outer = (b"\x77" * 20, [vectors.keccak256(b"Forward(bytes)")], inner)
        self.finalize(logs=[outer], log_index=0, expect=244)
        self.finalize(logs=[outer], log_index=1, expect=307)
        carrier = (vectors.deposit_log(42, 0, 0, 0, 0)[0], [vectors.DEPOSIT_TOPIC0], inner)
        self.finalize(logs=[carrier], log_index=0, expect=244)

    def test_a_block_that_is_not_accepted_is_refused(self):
        self.finalize(anchor=False, expect=224)
        v = vectors.synthetic(vectors.receipt([vectors.deposit_log(EMITTER[2], 44, 1, 43, USDC_TOKEN)]))
        self.anchor(v, chain=2)
        self.submit(v, chain=1, log_index=0, expect=224)
        self.deployed(self.submit(v, chain=2, log_index=0), 44, chain=2)

    def test_a_repeated_deposit_id_reaches_the_same_voucher(self):
        self.deployed(self.finalize(deposit=45, amount=1), 45)
        self.deployed(self.finalize(deposit=45, amount=2, number=9_000_001), 45)

    def test_a_tampered_block_receipt_or_proof_is_refused(self):
        v = vectors.synthetic(vectors.receipt([TRANSFER_LOG, vectors.deposit_log(42, 46, 1, 43, USDC_TOKEN)]))
        self.anchor(v)

        def flip(h, at):
            b = bytearray.fromhex(h)
            b[at] ^= 1
            return b.hex()

        leaf = v["receiptProof"][-1]
        for case, change, code in (
                ("header", {"header": flip(v["header"], 100)}, 224),
                ("receipt", {"receiptProof": v["receiptProof"][:-1] + [flip(leaf, len(leaf) // 2 - 40)]}, 302),
                ("root node", {"receiptProof": [flip(v["receiptProof"][0], 50)] + v["receiptProof"][1:]}, 302),
                ("node dropped", {"receiptProof": v["receiptProof"][:-1]}, 303),
                ("node added", {"receiptProof": v["receiptProof"] + [leaf]}, 303),
                ("no proof", {"receiptProof": []}, 303),
                ("another transaction", {"txIndex": v["txIndex"] + 1}, 302),
                ("past the last transaction", {"txIndex": 0x7f}, 305)):
            with self.subTest(case=case):
                self.submit(dict(v, **change), expect=code)
        self.deployed(self.submit(v), 46)

    def test_a_failed_transaction_is_refused(self):
        receipt = vectors.receipt([vectors.deposit_log(42, 47, 1, 43, USDC_TOKEN)], status=0)
        self.finalize(receipt=receipt, log_index=0, expect=308)

    def test_deposit_fields_are_checked_after_the_proof(self):
        self.finalize(logs=[vectors.deposit_log(42, 48, 0, 43, USDC_TOKEN)], log_index=0, expect=204)
        self.finalize(logs=[vectors.deposit_log(42, 48, 1 << 64, 43, USDC_TOKEN)], log_index=0, expect=214)
        self.finalize(logs=[vectors.deposit_log(42, 48, 1, 0, USDC_TOKEN)], log_index=0, expect=230)
        self.finalize(logs=[vectors.deposit_log(42, 48, 1, 43, SECOND_TOKEN)], log_index=0, expect=241)

    def test_live_arbitrum_sepolia_receipts_prove(self):
        for name in ("arbitrum_sepolia_326615634.json", "arbitrum_sepolia_326657966.json"):
            with self.subTest(vector=name):
                live = json.loads((REPO / "scripts/deposit-receipt/fixtures" / name).read_text())
                args = dict(live["finalizeDeposit"])
                chain = args.pop("chainId")
                log = live["logs"][0]
                got = self.call("testReceiptLog", args)["response"]
                self.assertEqual(int(got["emitter"], 0), int(log["address"], 16))
                self.assertEqual(int(got["topic0"], 0), int(log["topics"][0], 16))
                # These are the deployed bridge's five-field Deposit: proven, then refused.
                self.call("testAnchor", {"chainId": str(chain), "blockHash": live["blockHash"]})
                self.trust(chain, int(log["address"], 16))
                self.submit({**args}, chain=chain, log_index=args["logIndex"], expect=244)

if __name__ == "__main__":
    unittest.main()
