pragma gosh-solidity >=0.80;
pragma AbiHeader expire;

import "../exchange/modifiers/modifiers.sol";

/// @title BridgeZerostateData
/// @notice Builds the data cell a premined eccBridge is upgraded with.
///         The tuple below is the one `eccBridge.onCodeUpgrade` decodes; the
///         two must be changed together, and `scripts/check_zerostate_data_encoder.py`
///         fails if they drift apart.
/// @dev Never deployed: it is executed in tvm-debugger at an arbitrary address,
///      which is why it carries no constructor and its code hash does not matter.
contract BridgeZerostateData is eccBridgeModifiers {
    function getBridgeData(
        uint256 pubkey, address usdcWallet,
        uint128 totalMinted, uint64 mintNonce, uint64 mintAccumulatorNonce,
        uint32[] mintedKeys, uint128[] mintedValues,
        uint32[] burnedKeys, uint128[] burnedValues,
        uint256 usdcChainId, TvmCell depositVoucherCode
    ) public pure returns (TvmCell) {
        require(mintedKeys.length == mintedValues.length
                && burnedKeys.length == burnedValues.length, ERR_TOKEN_CONFIG);
        mapping(uint32 => uint128) totalMintedBridgeByToken;
        mapping(uint32 => uint128) totalBurnedBridgeByToken;
        for (uint i = 0; i < mintedKeys.length; i++) {
            totalMintedBridgeByToken[mintedKeys[i]] = mintedValues[i];
        }
        for (uint i = 0; i < burnedKeys.length; i++) {
            totalBurnedBridgeByToken[burnedKeys[i]] = burnedValues[i];
        }
        // Retain the eleven-field envelope, with an empty legacy counter slot.
        TvmCell userCell;
        mapping(uint256 => uint128) legacyOutstanding;
        uint128 minted = totalMintedBridgeByToken[USDC_ECC_ID];
        uint128 burned = totalBurnedBridgeByToken[USDC_ECC_ID];
        require(minted <= MAX_CONFIGURED_BACKING && burned <= minted, ERR_OVERFLOW);
        require(minted == burned || usdcChainId != 0, ERR_TOKEN_CONFIG);
        userCell = _initialRegistry(usdcChainId, minted - burned, depositVoucherCode);
        mapping(uint32 => mapping(uint256 => bool)) messages;
        return abi.encode(pubkey, usdcWallet, totalMinted, mintNonce, mintAccumulatorNonce,
                          totalMintedBridgeByToken, totalBurnedBridgeByToken, depositVoucherCode,
                          userCell, legacyOutstanding, messages);
    }
    function _initialRegistry(uint256 chainId, uint128 outstanding, TvmCell voucherCode)
        private pure returns (TvmCell)
    {
        mapping(uint256 => mapping(uint32 => BridgeTokenConfig)) bridgeTokens;
        mapping(uint256 => mapping(uint256 => uint32)) bridgeTokenIds;
        mapping(uint256 => mapping(uint160 => uint128)) nacklLockedTo;
        mapping(uint256 => uint128) nacklMaxTvl;
        mapping(uint256 => mapping(uint32 => mapping(uint8 => WithdrawalBucket))) withdrawalWindow;
        if (outstanding != 0) {
            bridgeTokens[chainId][USDC_ECC_ID].outstanding = outstanding;
        }
        return abi.encode(voucherCode, bridgeTokens, bridgeTokenIds,
                          abi.encode(nacklLockedTo, REGISTRY_FORMAT, withdrawalWindow, nacklMaxTvl));
    }

    /// @notice Upgrade payload for a pre-registry bridge: install the new
    ///         voucher code with an empty token registry, then register each lane.
    function getTokenUpgradeData(TvmCell voucherCode) public pure returns (TvmCell) {
        mapping(uint256 => mapping(uint32 => BridgeTokenConfig)) bridgeTokens;
        mapping(uint256 => mapping(uint256 => uint32)) bridgeTokenIds;
        return abi.encode(voucherCode, bridgeTokens, bridgeTokenIds);
    }
}
