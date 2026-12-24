pragma gosh-solidity >=0.80;
pragma AbiHeader expire;

import "./modifiers/modifiers.sol";

// The confirmation call the voucher makes. eccBridge itself is not imported: it links
// EthTrie, whose KECCAK256 the voucher's compiler cannot assemble.
interface IDepositConfirmation {
    function confirmTokenDeposit(
        uint256 depositId, uint256 contractAddr, uint256 dappId,
        uint256 chainId, uint128 amount, uint256 anAccount, uint256 evmToken
    ) external;
}

/// @title DepositVoucher
/// @notice Deterministic one-shot marker contract for inbound bridge deposits
///         from any source chain. Its address is derived from `_depositHash`,
///         so re-deploying with the same hash collides with the existing
///         account and the second constructor call is a no-op — natural
///         replay protection. If eccBridge cannot pay the deposit, it calls
///         `release` and the voucher deletes itself, so the deposit can be finalized again.
contract DepositVoucher is eccBridgeModifiers {
    string constant version = "1.6.0";

    /// @notice Hash of the proof-bound deposit identity (deposit_id,
    ///         contract_addr, dapp_id, chain_id). Forms the deterministic
    ///         address of this voucher. amount/recipient are deliberately NOT
    ///         hashed: they are fixed by the proof, so keying the replay slot on
    ///         the identity alone makes one L1 deposit = one voucher = one mint,
    ///         and a replay can never re-route the payout (same identity ⇒ same
    ///         voucher).
    uint256 static _depositHash;

    uint256 _recipient;
    uint128 _amount;
    bool _paid;

    /// @notice Deploy callback: forwards confirmation to eccBridge so it mints
    ///         the registered ECC for the proof-bound recipient. Only callable by eccBridge.
    /// @dev    The identity params (depositId, contractAddr, dappId, chainId)
    ///         are bound to `_depositHash`; amount + recipient (anAccount) ride
    ///         through with the proven token to `confirmTokenDeposit` for the payout.
    constructor(
        uint256 depositId,
        uint256 contractAddr,
        uint256 dappId,
        uint256 chainId,
        uint128 amount,
        uint256 anAccount,
        uint256 evmToken
    ) {
        tvm.accept();
        require(msg.sender == USDC_BRIDGE_ADDRESS, ERR_INVALID_SENDER);
        require(
            tvm.hash(abi.encode(depositId, contractAddr, dappId, chainId)) == _depositHash,
            ERR_HASH_MISMATCH
        );
        require(anAccount != 0, ERR_ZERO_RECIPIENT);
        require(amount > 0, ERR_ZERO_AMOUNT);
        _recipient = anAccount;
        _amount = amount;
        IDepositConfirmation(USDC_BRIDGE_ADDRESS).confirmTokenDeposit{value: 0.5 vmshell, flag: 1, bounce: false}(
            depositId, contractAddr, dappId, chainId, amount, anAccount, evmToken
        );
    }

    /// @notice Forwards the bridge-funded payout exactly once. The recipient
    ///         and amount were fixed by the proof-bound constructor. A plain
    ///         recipient transfer originates from this voucher, never from the
    ///         bridge that owns the TIP-3 wallet.
    function pay(uint32 tokenId) external {
        require(msg.sender == USDC_BRIDGE_ADDRESS, ERR_INVALID_SENDER);
        require(!_paid, ERR_MESSAGE_IS_EXIST);
        uint32[] keys = msg.currencies.keys();
        require(keys.length == 1, ERR_MULTIPLE_ECC);
        require(keys[0] == tokenId, ERR_UNSUPPORTED_TOKEN);
        require(msg.currencies[tokenId] == varuint32(_amount), ERR_ZERO_AMOUNT);
        tvm.accept();
        _paid = true;
        mapping(uint32 => varuint32) ecc;
        ecc[tokenId] = varuint32(_amount);
        address.makeAddrStd(0, _recipient).transfer({
            value: 1 vmshell, bounce: false, flag: 1, currencies: ecc
        });
    }

    function release() external {
        require(msg.sender == USDC_BRIDGE_ADDRESS, ERR_INVALID_SENDER);
        require(!_paid, ERR_MESSAGE_IS_EXIST);
        selfdestruct(USDC_BRIDGE_ADDRESS);
    }

    function getVersion() external pure returns (string, string) {
        return (version, "DepositVoucher");
    }
}
