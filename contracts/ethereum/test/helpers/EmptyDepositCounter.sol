// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

/// @title EmptyDepositCounter
/// @notice Test-only stand-in for a bridge that has taken no deposits: the deposit relayer reads
///         `depositCounter()` to find deposits, and this answers zero. Never deployed to production.
contract EmptyDepositCounter {
    function depositCounter() external pure returns (uint256) {
        return 0;
    }
}
