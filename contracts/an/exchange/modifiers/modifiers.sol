pragma gosh-solidity >=0.80;

import "./errors.sol";

abstract contract eccBridgeModifiers is eccBridgeErrors {
    struct BridgeTokenConfig {
        uint256 evmToken;
        uint128 maxTvl;
        uint128 dailyLimit;
        uint128 outstanding;
        bool depositsEnabled;
    }

    struct WithdrawalBucket {
        uint32 hour;
        uint128 amount;
    }

    uint8 constant REGISTRY_FORMAT = 2;

    uint64 constant MIN_BALANCE = 100 vmshell;

    uint32 constant USDC_ECC_ID = 3;
    uint32 constant NACKL_ECC_ID = 1;

    // Leave room for later uint64 voucher confirmations below uint128.max.
    uint128 constant MAX_CONFIGURED_BACKING = type(uint128).max >> 1;

    address constant USDC_BRIDGE_ADDRESS = address.makeAddrStd(0, 0x1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c);

    // External address constants for directed events
    uint constant bitCntAddress = 256;
    uint128 constant UsdcMintedEmit          = 616;
    uint128 constant WithdrawalInitiatedEmit = 618;
    uint128 constant DepositFinalizedEmit    = 619;
    uint128 constant WithdrawalRefusedEmit   = 620;
    uint128 constant DepositRefusedEmit      = 621;

    modifier accept() {
        tvm.accept();
        _;
    }

    modifier onlyOwnerPubkey(uint256 rootpubkey) {
        require(msg.pubkey() == rootpubkey, ERR_NOT_OWNER);
        _;
    }
}
