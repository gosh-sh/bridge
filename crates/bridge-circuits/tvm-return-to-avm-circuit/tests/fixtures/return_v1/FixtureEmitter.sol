pragma gosh-solidity >=0.80.1;

/// Local execution fixture with one immutable route and a seeded nonce.
contract FixtureEmitter {
    uint256 constant ROUTE = 0x7bc082977f1d1a776c4bd00b04b0de875060a606cc48eaf42cb7eb03a7fad1c9;
    uint32 constant ASSET = 3;
    uint64 lastNonce;

    event TvmReturnV1(
        uint256 route, uint64 nonce, uint32 asset, uint64 amount,
        uint256 recipientDapp, uint256 recipientAccount
    );

    constructor() {
        tvm.accept();
        lastNonce = 256;
    }

    function burnToAvm(uint256 recipientDapp, uint256 recipientAccount) external {
        require(msg.isInternal && recipientDapp != 0 && recipientAccount != 0, 101);
        mapping(uint32 => varuint32) currencies = msg.currencies;
        uint32[] keys = currencies.keys();
        require(keys.length == 1 && keys[0] == ASSET, 102);
        varuint32 paid = currencies[ASSET];
        require(paid > 0 && paid <= varuint32(type(uint64).max), 103);
        require(lastNonce < type(uint64).max, 104);
        uint64 amount = uint64(paid);
        lastNonce++;
        gosh.burnecc(amount, ASSET);
        emit TvmReturnV1{dest: address.makeAddrExtern(622, 256)}(
            ROUTE, lastNonce, ASSET, amount, recipientDapp, recipientAccount
        );
    }
}
