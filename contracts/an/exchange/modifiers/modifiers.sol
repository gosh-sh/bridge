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
    uint128 constant USDC_DECIMALS_FACTOR = 1_000_000;

    // Keep the existing owner accounting ceiling below uint128.max so later
    // voucher confirmations have room to credit their uint64 amounts.
    uint128 constant MAX_CONFIGURED_BACKING = type(uint128).max >> 1;

    address constant ACCUMULATOR_ADDRESS = address.makeAddrStd(0, 0x3535353535353535353535353535353535353535353535353535353535353535);
    address constant USDC_BRIDGE_ADDRESS = address.makeAddrStd(0, 0x1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a);

    // External address constants for directed events
    uint constant bitCntAddress = 256;
    uint128 constant UsdcMigratedEmit        = 615;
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
