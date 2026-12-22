// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

import "forge-std/Test.sol";
import "../script/BridgeBootstrap.sol";
import "../script/DeployRealBridge.s.sol";

library BootstrapCommands {
    function make(string memory verifier) internal pure returns (string[] memory command) {
        command = new string[](13);
        command[0] = "/usr/bin/env";
        command[1] = "-i";
        command[2] = verifier;
        command[3] = "--checkpoint";
        command[4] = "/public/checkpoint.json";
        command[5] = "--sha256";
        command[6] = "public-pin";
        command[7] = "--endpoint";
        command[8] = "https://one.example/graphql";
        command[9] = "--independent-endpoint";
        command[10] = "https://two.example/graphql";
        command[11] = "--evm-chain-id";
        command[12] = string("421614");
    }
}

contract BootstrapHarness is BridgeBootstrap {
    bytes private answer;

    function setAnswer(bytes memory value) external {
        answer = value;
    }

    function check(uint256 commitment, uint256 anchor, uint64 seed, uint64 stride, uint64 cursor)
        external
    {
        _verifyBridgeBootstrap(BootstrapInput(commitment, anchor, seed, stride, cursor));
    }

    function checkedU64(uint256 value) external pure returns (uint64) {
        return _checkedBootstrapU64(value);
    }

    function _bootstrapCommand() internal view override returns (string[] memory) {
        return
            BootstrapCommands.make(string.concat(vm.projectRoot(), "/script/BridgeBootstrap.sol"));
    }

    function _bootstrapFFI(string[] memory command) internal override returns (bytes memory) {
        require(
            command.length == 13 && keccak256(bytes(command[0])) == keccak256("/usr/bin/env")
                && keccak256(bytes(command[1])) == keccak256("-i"),
            "not an empty-environment call"
        );
        require(
            keccak256(bytes(command[3])) == keccak256("--checkpoint")
                && keccak256(bytes(command[5])) == keccak256("--sha256")
                && keccak256(bytes(command[7])) == keccak256("--endpoint")
                && keccak256(bytes(command[9])) == keccak256("--independent-endpoint")
                && keccak256(bytes(command[11])) == keccak256("--evm-chain-id")
                && keccak256(bytes(command[12])) == keccak256(bytes(vm.toString(block.chainid))),
            "public verifier arguments mismatch"
        );
        return answer;
    }
}

contract BootstrapProductionHarness is DeployRealBridge {
    function _readWireInputs() internal pure override returns (WireInputs memory w) {
        w.wireVerifyBlock = true;
        w.genesisBkSetCommitment = 11;
        w.genesisPrevAnchor = 12;
        w.genesisSeedSeqNo = 1024;
        w.genesisBundleStride = 1024;
        w.withdrawAccFr = 1;
        w.usdcTokenId = 3;
    }

    function _bootstrapCommand() internal view override returns (string[] memory) {
        return BootstrapCommands.make(
            string.concat(vm.projectRoot(), "/script/nonexistent-bootstrap-verifier-test")
        );
    }

    function _bootstrapFFI(string[] memory) internal pure override returns (bytes memory) {
        revert("Bootstrap verifier refused");
    }
}

contract BridgeBootstrapTest is Test {
    BootstrapHarness private harness;

    function setUp() public {
        vm.chainId(421614);
        harness = new BootstrapHarness();
    }

    function testExactVerifiedTuplePasses() public {
        harness.setAnswer(
            abi.encode(uint256(11), uint256(12), uint64(1024), uint64(1024), uint64(512))
        );
        harness.check(11, 12, 1024, 1024, 512);
    }

    function testEveryDeploymentWordMustMatchVerifiedTuple() public {
        harness.setAnswer(
            abi.encode(uint256(11), uint256(12), uint64(1024), uint64(1024), uint64(512))
        );
        vm.expectRevert("Bootstrap checkpoint differs from deployment inputs");
        harness.check(10, 12, 1024, 1024, 512);
        vm.expectRevert("Bootstrap checkpoint differs from deployment inputs");
        harness.check(11, 13, 1024, 1024, 512);
        vm.expectRevert("Bootstrap checkpoint differs from deployment inputs");
        harness.check(11, 12, 2048, 1024, 512);
        vm.expectRevert("Bootstrap checkpoint differs from deployment inputs");
        harness.check(11, 12, 1024, 16384, 512);
        vm.expectRevert("Bootstrap checkpoint differs from deployment inputs");
        harness.check(11, 12, 1024, 1024, 0);
    }

    function testMissingOrTrailingVerifierOutputIsRefused() public {
        harness.setAnswer("");
        vm.expectRevert("Bootstrap verifier returned an invalid tuple");
        harness.check(11, 12, 1024, 1024, 512);
        harness.setAnswer(
            abi.encode(
                uint256(11), uint256(12), uint64(1024), uint64(1024), uint64(512), uint256(0)
            )
        );
        vm.expectRevert("Bootstrap verifier returned an invalid tuple");
        harness.check(11, 12, 1024, 1024, 512);
    }

    function testProductionDeployRefusesVerifierFailureBeforeBroadcast() public {
        BootstrapProductionHarness deployer = new BootstrapProductionHarness();
        vm.expectRevert("Bootstrap verifier refused");
        deployer.deploy();
    }

    function testGenesisInputCannotTruncateToUint64() public {
        assertEq(harness.checkedU64(type(uint64).max), type(uint64).max);
        vm.expectRevert("Bootstrap input exceeds uint64");
        harness.checkedU64(uint256(type(uint64).max) + 1);
    }
}
