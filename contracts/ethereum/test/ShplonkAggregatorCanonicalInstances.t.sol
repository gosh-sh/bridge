// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

import "forge-std/Test.sol";

import "../src/IShplonkHalo2Verifier.sol";
import "../src/IBridgeWithdrawalVerifier.sol";
import "../src/PrimaryAggregatorVerifier.sol";
import "../src/FallbackAggregatorVerifier.sol";
import "../src/LayerHashesAggregatorVerifier.sol";
import "../src/BridgeWithdrawalAggregatorVerifier.sol";

/// @dev Stands in for the Yul verifier, which reduces every instance word
///      `mod BN254_R` and so cannot tell `x` from `x + k·BN254_R`.
contract AcceptingShplonk is IShplonkHalo2Verifier {
    function verify(bytes calldata) external pure override returns (bool) {
        return true;
    }
}

/// @title ShplonkAggregatorCanonicalInstancesTest
/// @notice Every adapter refuses calldata in which any of its instance words
///         (12 accumulator limbs, the inner public inputs, the VK digest) is
///         not a canonical BN254 scalar. The arguments are read back from the
///         calldata, so a raised word always matches its argument and only
///         the canonical-form check can refuse it.
contract ShplonkAggregatorCanonicalInstancesTest is Test {
    uint256 internal constant BN254_R =
        0x30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001;
    uint256 internal constant ACC = 12;
    bytes32 internal constant DIGEST = bytes32(uint256(0xD16E57));

    address internal shplonk;

    function setUp() public {
        shplonk = address(new AcceptingShplonk());
    }

    function _word(bytes memory b, uint256 i) internal pure returns (uint256 v) {
        assembly {
            v := mload(add(add(b, 0x20), mul(i, 32)))
        }
    }

    function _setWord(bytes memory b, uint256 i, uint256 v) internal pure {
        assembly {
            mstore(add(add(b, 0x20), mul(i, 32)), v)
        }
    }

    /// @dev `numInner` small distinct inner words, the digest at the tail and
    ///      one trailing word standing for the proof.
    function _calldata(uint256 numInner) internal pure returns (bytes memory cd) {
        cd = new bytes((ACC + numInner + 2) * 32);
        for (uint256 i = 0; i < ACC + numInner; i++) {
            _setWord(cd, i, i + 1);
        }
        _setWord(cd, ACC + numInner, uint256(DIGEST));
    }

    function _primary(bytes memory cd) internal returns (bool) {
        PrimaryAggregatorVerifier v = new PrimaryAggregatorVerifier(shplonk, DIGEST);
        return v.verifyPrimaryAttestation(
            cd, _word(cd, 12), _word(cd, 13), _word(cd, 14), _word(cd, 15)
        );
    }

    function _fallback(bytes memory cd) internal returns (bool) {
        FallbackAggregatorVerifier v = new FallbackAggregatorVerifier(shplonk, DIGEST);
        return v.verifyFallbackAttestation(
            cd, _word(cd, 12), _word(cd, 13), _word(cd, 14), _word(cd, 15)
        );
    }

    function _layerHashes(bytes memory cd) internal returns (bool) {
        LayerHashesAggregatorVerifier v = new LayerHashesAggregatorVerifier(shplonk, DIGEST);
        uint256[10] memory layers;
        for (uint256 i = 0; i < 10; i++) {
            layers[i] = _word(cd, 15 + i);
        }
        return v.verifyLayerHashesMovement(
            cd, _word(cd, 12), _word(cd, 13), _word(cd, 14), layers, _word(cd, 25)
        );
    }

    function _withdrawal(bytes memory cd) internal returns (bool) {
        BridgeWithdrawalAggregatorVerifier v =
            new BridgeWithdrawalAggregatorVerifier(shplonk, DIGEST);
        IBridgeWithdrawalVerifier.WithdrawalPublicInputs memory pub;
        pub.tokenId = _word(cd, 12);
        pub.amount = _word(cd, 13);
        pub.recipientHi = _word(cd, 14);
        pub.recipientLo = _word(cd, 15);
        pub.dstChainId = _word(cd, 16);
        pub.senderAccFr = _word(cd, 17);
        pub.dappFr = _word(cd, 18);
        pub.accFr = _word(cd, 19);
        pub.nullifier = _word(cd, 20);
        pub.finalRoot = _word(cd, 21);
        pub.anchorLayer = _word(cd, 22);
        pub.dstBridge = _word(cd, 23);
        return v.verifyWithdrawal(cd, pub);
    }

    function _verify(uint256 adapter, bytes memory cd) internal returns (bool) {
        if (adapter == 0) return _primary(cd);
        if (adapter == 1) return _fallback(cd);
        if (adapter == 2) return _layerHashes(cd);
        return _withdrawal(cd);
    }

    function _numInner(uint256 adapter) internal pure returns (uint256) {
        if (adapter == 2) return 14;
        if (adapter == 3) return 12;
        return 4;
    }

    function _name(uint256 adapter) internal pure returns (string memory) {
        if (adapter == 0) return "primary";
        if (adapter == 1) return "fallback";
        if (adapter == 2) return "layer hashes";
        return "withdrawal";
    }

    function test_canonicalCalldata_isAccepted() public {
        for (uint256 a = 0; a < 4; a++) {
            assertTrue(_verify(a, _calldata(_numInner(a))), _name(a));
        }
    }

    function test_wordRaisedByR_isRefused_inEveryInstanceSlot() public {
        for (uint256 a = 0; a < 4; a++) {
            uint256 slots = ACC + _numInner(a) + 1;
            for (uint256 i = 0; i < slots; i++) {
                bytes memory cd = _calldata(_numInner(a));
                _setWord(cd, i, _word(cd, i) + BN254_R);
                assertFalse(_verify(a, cd), string.concat(_name(a), ": slot ", vm.toString(i)));
            }
        }
    }

    function test_wordEqualToR_isRefused() public {
        for (uint256 a = 0; a < 4; a++) {
            bytes memory cd = _calldata(_numInner(a));
            _setWord(cd, 0, BN254_R);
            assertFalse(_verify(a, cd), _name(a));
        }
    }

    function test_largestCanonicalWord_isAccepted() public {
        for (uint256 a = 0; a < 4; a++) {
            bytes memory cd = _calldata(_numInner(a));
            _setWord(cd, 0, BN254_R - 1);
            _setWord(cd, ACC, BN254_R - 1);
            assertTrue(_verify(a, cd), _name(a));
        }
    }

    /// @dev Words after the instances are the proof itself: curve points and
    ///      evaluations the Yul verifier checks on its own.
    function test_wordAfterTheInstances_isNotChecked() public {
        for (uint256 a = 0; a < 4; a++) {
            bytes memory cd = _calldata(_numInner(a));
            _setWord(cd, ACC + _numInner(a) + 1, type(uint256).max);
            assertTrue(_verify(a, cd), _name(a));
        }
    }
}
