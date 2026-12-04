// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

import "./IBridgeWithdrawalVerifier.sol";
import "./ShplonkAggregatorVerifierBase.sol";

/// @title BridgeWithdrawalAggregatorVerifier
/// @notice R15 adapter: verifies Circuit 4 via SHPLONK aggregator Yul verifier.
/// @dev `proof` calldata = `instances (12 acc + 12 inner + 1 vk_digest) ‖ snark_proof`.
///      Re-exposed inner PIs at indices 12..23 must match `pub`; the tail slot
///      at index 24 must equal the immutable `vkDigest` set at deploy time.
contract BridgeWithdrawalAggregatorVerifier is
    IBridgeWithdrawalVerifier,
    ShplonkAggregatorVerifierBase
{
    uint256 private constant NUM_INNER = 12;

    constructor(address _shplonkVerifier, bytes32 _vkDigest)
        ShplonkAggregatorVerifierBase(_shplonkVerifier, _vkDigest)
    { }

    /// @inheritdoc IBridgeWithdrawalVerifier
    function verifyWithdrawal(bytes calldata proof, WithdrawalPublicInputs calldata pub)
        external
        view
        override
        returns (bool isValid)
    {
        if (proof.length < (NUM_ACCUMULATOR_INSTANCES + NUM_INNER + 1) * 32) {
            return false;
        }
        if (!_instancesCanonical(proof, NUM_ACCUMULATOR_INSTANCES + NUM_INNER + 1)) return false;

        if (_readInstance(proof, 12) != pub.tokenId) return false;
        if (_readInstance(proof, 13) != pub.amount) return false;
        if (_readInstance(proof, 14) != pub.recipientHi) return false;
        if (_readInstance(proof, 15) != pub.recipientLo) return false;
        if (_readInstance(proof, 16) != pub.dstChainId) return false;
        if (_readInstance(proof, 17) != pub.senderAccFr) return false;
        if (_readInstance(proof, 18) != pub.dappFr) return false;
        if (_readInstance(proof, 19) != pub.accFr) return false;
        if (_readInstance(proof, 20) != pub.nullifier) return false;
        if (_readInstance(proof, 21) != pub.finalRoot) return false;
        if (_readInstance(proof, 22) != pub.anchorLayer) return false;
        if (_readInstance(proof, 23) != pub.dstBridge) return false;
        if (_readInstance(proof, NUM_ACCUMULATOR_INSTANCES + NUM_INNER) != uint256(vkDigest)) {
            return false;
        }

        return _verifyShplonk(proof);
    }
}
