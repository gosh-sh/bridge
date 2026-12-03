// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "./helpers/NacklBridgeFixture.sol";

/// @title AckiNackiBridgeWithdrawAmountBoundTest
/// @notice `withdrawByProof` pays `pub.amount` as given. The Circuit 4 Yul
///         verifier reduces the amount word `mod BN254_R`, so one proof for
///         `A` also verifies for `A + k·BN254_R`. Acki Nacki never emits an
///         amount above `type(uint64).max`; the bridge refuses anything larger
///         before the proof is checked.
/// @dev The fixture's withdrawal verifier accepts every proof, which is what
///      the production verifier does for `A + k·BN254_R` once the proof for
///      `A` exists.
contract AckiNackiBridgeWithdrawAmountBoundTest is NacklBridgeFixture {
    uint256 internal constant BN254_R =
        0x30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001;
    uint256 internal constant MAX_AMOUNT = type(uint64).max;

    function _outOfRange(uint256 amount) internal pure returns (bytes memory) {
        return abi.encodeWithSelector(AckiNackiBridge.WithdrawalAmountOutOfRange.selector, amount);
    }

    function _unlimitNackl() internal {
        bridge.setTokenLimits(1, type(uint256).max, type(uint256).max);
    }

    function test_nacklAmountPlusR_isRefused_nothingMinted() public {
        _unlimitNackl();
        IBridgeWithdrawalVerifier.WithdrawalPublicInputs memory pub =
            _pub(bridge, PAYOUT + BN254_R, 7, RECIPIENT);

        vm.expectRevert(_outOfRange(PAYOUT + BN254_R));
        bridge.withdrawByProof(hex"00", pub);

        assertEq(nackl.totalSupply(), 0, "nothing minted");
        assertEq(_minted(bridge), 0);
        assertEq(_windowUsed(), 0, "window untouched");
        assertFalse(bridge.isNullifierUsed(7), "the proof stays unspent");
    }

    function test_nacklAmountPlusR_thenHonestAmount_paysOnce() public {
        _unlimitNackl();
        vm.expectRevert(_outOfRange(PAYOUT + BN254_R));
        bridge.withdrawByProof(hex"00", _pub(bridge, PAYOUT + BN254_R, 7, RECIPIENT));

        bridge.withdrawByProof(hex"00", _pub(bridge, PAYOUT, 7, RECIPIENT));

        assertEq(nackl.balanceOf(RECIPIENT), PAYOUT);
        assertEq(nackl.totalSupply(), PAYOUT);
    }

    function test_nacklAmountJustAboveUint64_isRefused() public {
        _unlimitNackl();
        vm.expectRevert(_outOfRange(MAX_AMOUNT + 1));
        bridge.withdrawByProof(hex"00", _pub(bridge, MAX_AMOUNT + 1, 7, RECIPIENT));
        assertEq(nackl.totalSupply(), 0);
    }

    function test_nacklAmountAtUint64Max_isPaid() public {
        _unlimitNackl();
        bridge.withdrawByProof(hex"00", _pub(bridge, MAX_AMOUNT, 7, RECIPIENT));
        assertEq(nackl.balanceOf(RECIPIENT), MAX_AMOUNT);
    }

    /// @dev The bound is checked before the proof and before the window, so
    ///      the answer does not depend on the token's limits or its treasury.
    function test_usdcAmountPlusR_isRefusedBeforeWindowAndTreasury() public {
        IBridgeWithdrawalVerifier.WithdrawalPublicInputs memory pub =
            _pub(bridge, 1e6 + BN254_R, 7, RECIPIENT);
        pub.tokenId = bridge.usdcTokenId();

        vm.expectRevert(_outOfRange(1e6 + BN254_R));
        bridge.withdrawByProof(hex"00", pub);
        assertFalse(bridge.isNullifierUsed(7));
    }

    function test_amountBoundIsCheckedBeforeTheProof() public {
        withdrawalVerifier.setShouldAccept(false);
        vm.expectRevert(_outOfRange(MAX_AMOUNT + 1));
        bridge.withdrawByProof(hex"00", _pub(bridge, MAX_AMOUNT + 1, 7, RECIPIENT));
    }
}
