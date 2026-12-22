// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

import "forge-std/Script.sol";

/// @notice Owner-only pre-broadcast binding to the independently approved AN checkpoint.
/// @dev The verifier is a trusted executable built from this checkout, not a proof supplied
///      by the GraphQL provider. It runs with an empty environment and public arguments only.
abstract contract BridgeBootstrap is Script {
    struct BootstrapInput {
        uint256 bkCommitment;
        uint256 prevAnchor;
        uint64 seedSeqNo;
        uint64 bundleStride;
        uint64 lastUpdateSeqNo;
    }

    function _verifyBridgeBootstrap(BootstrapInput memory expected) internal {
        string[] memory command = _bootstrapCommand();
        require(command.length == 13, "Bootstrap command shape mismatch");
        string memory verifier = command[2];
        require(
            bytes(verifier).length != 0 && bytes(verifier)[0] == bytes1("/"),
            "Bootstrap verifier requires an absolute path"
        );
        bytes memory result = _bootstrapFFI(command);
        require(result.length == 160, "Bootstrap verifier returned an invalid tuple");
        (uint256 commitment, uint256 anchor, uint64 seed, uint64 stride, uint64 cursor) =
            abi.decode(result, (uint256, uint256, uint64, uint64, uint64));
        require(
            commitment == expected.bkCommitment && anchor == expected.prevAnchor
                && seed == expected.seedSeqNo && stride == expected.bundleStride
                && cursor == expected.lastUpdateSeqNo,
            "Bootstrap checkpoint differs from deployment inputs"
        );
    }

    function _bootstrapCommand() internal view virtual returns (string[] memory command) {
        string memory verifier = vm.envString("BRIDGE_BOOTSTRAP_VERIFIER");
        command = new string[](13);
        command[0] = "/usr/bin/env";
        command[1] = "-i";
        command[2] = verifier;
        command[3] = "--checkpoint";
        command[4] = vm.envString("BRIDGE_BOOTSTRAP_CHECKPOINT");
        command[5] = "--sha256";
        command[6] = vm.envString("BRIDGE_BOOTSTRAP_CHECKPOINT_SHA256");
        command[7] = "--endpoint";
        command[8] = vm.envString("BRIDGE_BOOTSTRAP_GRAPHQL");
        command[9] = "--independent-endpoint";
        command[10] = vm.envString("BRIDGE_BOOTSTRAP_INDEPENDENT_GRAPHQL");
        command[11] = "--evm-chain-id";
        command[12] = vm.toString(block.chainid);
    }

    function _checkedBootstrapU64(uint256 value) internal pure returns (uint64) {
        require(value <= type(uint64).max, "Bootstrap input exceeds uint64");
        return uint64(value);
    }

    function _bootstrapFFI(string[] memory command) internal virtual returns (bytes memory) {
        return vm.ffi(command);
    }
}
