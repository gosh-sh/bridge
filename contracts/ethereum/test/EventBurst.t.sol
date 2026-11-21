// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

import "forge-std/Test.sol";

import "../src/AckiNackiBridge.sol";
import "../src/MockBlockHeaderOracle.sol";
import "../src/IPrimaryVerifier.sol";
import "../src/IFallbackVerifier.sol";
import "../src/ILayerHashesMovementVerifier.sol";
import "../src/IBridgeWithdrawalVerifier.sol";

import "./helpers/VerifyBlockConfigLib.sol";
import "./helpers/EventBurst.sol";
import "./helpers/EmptyDepositCounter.sol";
import "./mocks/MockPrimaryVerifier.sol";
import "./mocks/MockFallbackVerifier.sol";
import "./mocks/MockLayerHashesMovementVerifier.sol";
import "./mocks/MockBridgeWithdrawalVerifier.sol";
import "./mocks/MockERC20.sol";
import { MockAaveLib } from "./helpers/MockAaveLib.sol";

/// @title EventBurstTest
/// @notice `EventBurst.depositAfter` leaves exactly `events` logs of its own in front of the
///         bridge's `Deposit` log in one receipt, and the deposit is an ordinary one.
contract EventBurstTest is Test {
    AckiNackiBridge internal bridge;
    MockERC20 internal usdc;
    EventBurst internal burst;

    uint256 internal constant DAPP_FR = 0xD499F4CEC0FFEE01;
    uint256 internal constant ACC_FR = 0xAC0F4CEDEADBEEF1;
    uint256 internal constant AMOUNT = 5e6;
    bytes32 internal constant AN_ACCOUNT = bytes32(uint256(0xA11CE));

    address internal user = address(0xF00D);

    function setUp() public {
        usdc = new MockERC20("Mock USDC", "mUSDC", 6);
        bridge = new AckiNackiBridge(
            address(new MockBlockHeaderOracle()),
            address(usdc),
            MockAaveLib.pool(address(usdc)),
            MockAaveLib.aToken(address(usdc)),
            VerifyBlockConfigLib.with(
                IPrimaryVerifier(address(new MockPrimaryVerifier())),
                IFallbackVerifier(address(new MockFallbackVerifier())),
                ILayerHashesMovementVerifier(address(new MockLayerHashesMovementVerifier())),
                0xBE5E7,
                0xA10C
            ),
            VerifyBlockConfigLib.withWithdraw(
                IBridgeWithdrawalVerifier(address(new MockBridgeWithdrawalVerifier())),
                DAPP_FR,
                ACC_FR
            )
        );
        burst = new EventBurst();

        usdc.mint(user, AMOUNT);
        vm.prank(user);
        usdc.approve(address(burst), AMOUNT);
    }

    /// @dev Runs one `depositAfter` and returns the logs of that call, in order.
    function _run(uint256 events) internal returns (Vm.Log[] memory logs) {
        vm.recordLogs();
        vm.prank(user);
        burst.depositAfter(events, address(bridge), address(usdc), AMOUNT, AN_ACCOUNT);
        logs = vm.getRecordedLogs();
    }

    function _assertBurstThenDeposit(Vm.Log[] memory logs, uint256 events) internal view {
        uint256 depositAt = type(uint256).max;
        uint256 own;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].emitter == address(burst)) {
                assertEq(logs[i].topics[0], EventBurst.Burst.selector);
                assertEq(logs[i].topics.length, 3);
                assertEq(logs[i].data.length, 32);
                own++;
            } else if (
                logs[i].emitter == address(bridge)
                    && logs[i].topics[0] == AckiNackiBridge.Deposit.selector
            ) {
                assertEq(depositAt, type(uint256).max, "one Deposit log");
                depositAt = i;
            }
        }
        assertEq(own, events, "helper logs");
        assertEq(depositAt, events, "no other log precedes Deposit");
        // The helper's logs all come first.
        for (uint256 i = 0; i < events; i++) {
            assertEq(logs[i].emitter, address(burst));
        }
    }

    function test_depositSitsBehindTwoHundredEvents() public {
        Vm.Log[] memory logs = _run(200);
        _assertBurstThenDeposit(logs, 200);

        Vm.Log memory dep = logs[200];
        assertEq(uint256(dep.topics[1]), 0, "depositId");
        assertEq(address(uint160(uint256(dep.topics[2]))), address(burst), "sender");

        assertEq(bridge.depositCounter(), 1);
        assertEq(bridge.liabilitiesOf(bridge.usdcTokenId()), AMOUNT);
        assertEq(usdc.balanceOf(user), 0);
        assertEq(usdc.balanceOf(address(burst)), 0);
    }

    function test_depositWithoutEvents() public {
        Vm.Log[] memory logs = _run(0);
        // The Deposit log, then the bridge's own supply-to-Aave log.
        assertEq(logs.length, 2);
        _assertBurstThenDeposit(logs, 0);
        assertEq(bridge.depositCounter(), 1);
        assertEq(bridge.liabilitiesOf(bridge.usdcTokenId()), AMOUNT);
    }
}

/// @title EmptyDepositCounterTest
contract EmptyDepositCounterTest is Test {
    function test_depositCounterIsZero() public {
        EmptyDepositCounter counter = new EmptyDepositCounter();
        assertEq(counter.depositCounter(), 0);
    }
}
