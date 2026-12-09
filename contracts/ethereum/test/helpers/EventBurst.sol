// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

import "../../src/IERC20.sol";

interface IBridgeDeposit {
    function deposit(address token, uint256 amount, bytes32 anAccount) external;
}

/// @title EventBurst
/// @notice Test-only. Emits `events` logs of its own and then deposits through the bridge in the
///         same transaction, so the bridge's `Deposit` log sits behind `events` other logs in the
///         receipt. Never deployed to production.
contract EventBurst {
    /// @dev Shaped like an ERC-20 `Transfer`: three topics and one data word.
    event Burst(address indexed from, address indexed to, uint256 value);

    /// @notice Pull `amount` of `token` from the caller (who must have approved this contract),
    ///         approve `bridge`, emit `events` logs, then deposit for `anAccount`.
    function depositAfter(
        uint256 events,
        address bridge,
        address token,
        uint256 amount,
        bytes32 anAccount
    ) external {
        require(IERC20(token).transferFrom(msg.sender, address(this), amount), "pull failed");
        require(IERC20(token).approve(bridge, amount), "approve failed");
        for (uint256 i = 0; i < events; i++) {
            emit Burst(msg.sender, address(this), i);
        }
        IBridgeDeposit(bridge).deposit(token, amount, anAccount);
    }
}
