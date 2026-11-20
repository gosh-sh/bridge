pragma gosh-solidity >=0.80;

import "./EthTrie.sol";

/// Walks of Ethereum Merkle-Patricia proofs and receipts that give the same
/// answers and the same refusals as `EthTrie.prove` and `EthTrie.receiptLog`
/// for a fraction of the gas. A branch child is stepped over by its marker byte
/// instead of a generic RLP item skip, the path of a leaf or extension is
/// compared as one integer instead of nibble by nibble, and a log is stepped
/// over by its header.
///
/// What it relies on, beyond what `EthTrie.prove` does: every node is checked
/// against its parent's reference before it is read, so each node is a real
/// node of an Ethereum trie. Such a node is a branch of 17 items whose 16
/// children are each the empty string (0x80), a 32-byte reference (0xa0 and 32
/// bytes) or an inline node (a list under 32 bytes), or a leaf or extension of
/// two items whose first is a hex-prefix path of 1 to 33 bytes.
///
/// The answers match `EthTrie`'s when `root` is the root of a trie built by an
/// Ethereum node, such as the transactions or receipts root of a verified
/// header: the hash checks carry that trust down from the root. Under a forged
/// root a node that Ethereum never builds can be read differently by the two
/// libraries, and `nibbles` above 64 is refused with `ERR_PATH` before any
/// hash is checked. The caller must therefore pass a trusted `root` and a
/// `nibbles` of its own choosing, not one taken from the proof.
///
/// The arithmetic in the two loops is unchecked: a length is read from an RLP
/// header and takes at most 8 bytes, so the sums stay far below 2^256, and the
/// nibble counts are bounded by `nibbles`, at most 64.
library EthTrieFast {
    uint16 constant ERR_SHORT = 300;
    uint16 constant ERR_RLP = 301;
    uint16 constant ERR_NODE_HASH = 302;
    uint16 constant ERR_PATH = 303;
    uint16 constant ERR_INLINE = 304;
    uint16 constant ERR_ABSENT = 305;
    uint16 constant ERR_NO_LOG = 307;
    uint16 constant ERR_RECEIPT_STATUS = 308;

    uint8 constant STR = 0;
    uint8 constant LIST = 1;
    uint8 constant BYTE = 2;

    /// The next byte, from the next cell when this one is used up.
    function _next(TvmSlice s) internal pure returns (uint, TvmSlice) {
        if (s.bits() == 0) {
            require(s.refs() > 0, ERR_SHORT);
            s = s.loadRef().toSlice();
        }
        return (s.loadUint(8), s);
    }

    /// The next `n` bits (n <= 256) as a big-endian integer, whatever cells
    /// they are spread over.
    function _bits(TvmSlice s, uint n) internal pure returns (uint256 v, TvmSlice) {
        while (true) {
            uint have = s.bits();
            if (have >= n) {
                if (n > 0) {
                    v = (v << n) | uint256(s.loadUint(uint9(n)));
                }
                return (v, s);
            }
            // Fewer than n <= 256 bits are left here: take them and go on in the next cell.
            require(s.refs() > 0, ERR_SHORT);
            if (have > 0) {
                v = (v << have) | uint256(s.loadUint(uint9(have)));
            }
            n -= have;
            s = s.loadRef().toSlice();
        }
    }

    function _skipBits(TvmSlice s, uint n) internal pure returns (TvmSlice) {
        while (true) {
            uint have = s.bits();
            if (have >= n) {
                s.skip(uint10(n));
                return s;
            }
            // The rest of this cell is stepped over by leaving it.
            require(s.refs() > 0, ERR_SHORT);
            n -= have;
            s = s.loadRef().toSlice();
        }
    }

    /// Bytes the item whose first byte is `p` takes, header included.
    function _itemSizeFrom(uint8 p, TvmSlice s) internal pure returns (uint) {
        uint8 kind;
        uint len;
        uint hdr;
        (kind, len, hdr, s) = EthTrie._hdrFrom(p, s);
        if (kind == BYTE) return 1;
        return hdr + len;
    }

    /// As `EthTrie.prove`: walks `proof` (node RLPs, root first) from `root`
    /// along `key`, which holds `nibbles` nibbles right-aligned, and returns
    /// the leaf value as a slice at its payload and the payload length.
    function prove(uint256 root, uint256 key, uint nibbles, bytes[] proof)
        internal pure returns (TvmSlice, uint)
    {
        require(nibbles <= 64, ERR_PATH);
        uint256 want = root;
        uint k = 0;
        uint count = proof.length;
        uint i = 0;
        while (i < count) {
            bytes node = proof[i];
            require(gosh.keccak256(node) == want, ERR_NODE_HASH);
            TvmSlice s = TvmSlice(node);
            unchecked {
                i++;
                // The node is a list: its header, then the first byte of its first item.
                uint p;
                uint len;
                if (s.bits() >= 8) p = s.loadUint(8); else (p, s) = _next(s);
                require(p >= 0xc0, ERR_RLP);
                if (p <= 0xf7) {
                    len = p - 0xc0;
                } else {
                    (len, s) = _bits(s, (p - 0xf7) * 8);
                }
                if (s.bits() >= 8) p = s.loadUint(8); else (p, s) = _next(s);

                // A branch starts with a child: empty, a reference, or an
                // inline node. A leaf or extension starts with its path, a
                // string of 1 to 33 bytes. Only 0xa0 is both, a reference and
                // a 32-byte path; there the node is a leaf or extension
                // exactly when the item after those 32 bytes ends it.
                bool branch;
                if (p == 0x80) {
                    branch = true;
                } else if (p == 0xa0) {
                    TvmSlice t = s;
                    uint q;
                    if (t.bits() >= 264) {
                        t.skip(256);
                        q = t.loadUint(8);
                    } else {
                        t = _skipBits(t, 256);
                        (q, t) = _next(t);
                    }
                    uint second;
                    if (q == 0xa0) {
                        second = 33;
                    } else if (q <= 0x80) {
                        second = 1;
                    } else {
                        second = _itemSizeFrom(uint8(q), t);
                    }
                    branch = 33 + second != len;
                } else {
                    branch = p >= 0xc0;
                }

                if (branch) {
                    require(k < nibbles, ERR_PATH);
                    uint at = (key >> (4 * (nibbles - 1 - k))) & 0xf;
                    k++;
                    for (uint j = 0; j < at; j++) {
                        if (p == 0xa0) {
                            if (s.bits() >= 256) s.skip(256); else s = _skipBits(s, 256);
                        } else if (p != 0x80) {
                            require(p >= 0xc0 && p <= 0xf7, ERR_RLP);
                            s = _skipBits(s, (p - 0xc0) * 8);
                        }
                        if (s.bits() >= 8) p = s.loadUint(8); else (p, s) = _next(s);
                    }
                    require(p != 0x80, ERR_ABSENT);
                    require(p == 0xa0, ERR_INLINE);
                    if (s.bits() >= 256) want = s.loadUint(256); else (want, s) = _bits(s, 256);
                    continue;
                }

                // Leaf or extension: [hex-prefix path, value or child].
                uint first;
                uint more;
                uint pathItem;
                if (p < 0x80) {
                    first = p;
                    more = 0;
                    pathItem = 1;
                } else {
                    require(p > 0x80 && p <= 0xa1, ERR_RLP);
                    if (s.bits() >= 8) first = s.loadUint(8); else (first, s) = _next(s);
                    more = p - 0x81;
                    pathItem = more + 2;
                }
                uint256 path;
                (path, s) = _bits(s, more * 8);
                uint flag = first >> 4;
                uint e = 2 * more;
                if (flag & 1 == 1) {
                    require(more < 32, ERR_PATH);
                    path |= (first & 0xf) << (8 * more);
                    e++;
                }
                require(k + e <= nibbles, ERR_PATH);
                uint256 expected = key >> (4 * (nibbles - k - e));
                if (e < 64) {
                    expected &= (uint256(1) << (4 * e)) - 1;
                }
                require(path == expected, ERR_PATH);
                k += e;
                if (flag >= 2) {
                    require(k == nibbles && i == count, ERR_PATH);
                    uint8 kind;
                    uint vlen;
                    uint hdr;
                    (kind, vlen, hdr, s) = EthTrie._hdr(s);
                    require(kind == STR && pathItem + hdr + vlen == len, ERR_RLP);
                    return (s, vlen);
                }
                if (s.bits() >= 8) p = s.loadUint(8); else (p, s) = _next(s);
                require(p == 0xa0 && pathItem + 33 == len, ERR_RLP);
                if (s.bits() >= 256) want = s.loadUint(256); else (want, s) = _bits(s, 256);
            }
        }
        revert(ERR_PATH);
    }

    /// As `EthTrie.receiptLog`: log `index` of a receipt whose transaction
    /// succeeded, as a slice at the log's RLP header. `r` and `len` are a
    /// receipt-trie value as `prove` returns it, typed or legacy; the receipt
    /// must fill it exactly. Each log before `index` is stepped over by its
    /// header.
    function receiptLog(TvmSlice r, uint len, uint index) internal pure returns (TvmSlice) {
        uint8 p;
        (p, r) = EthTrie._byte(r);
        uint typed = 0;
        if (p < 0xc0) {
            (p, r) = EthTrie._byte(r);      // typed receipt: drop the type byte
            typed = 1;
        }
        uint8 kind;
        uint n;
        uint hdr;
        uint t;
        (kind, n, hdr, r) = EthTrie._hdrFrom(p, r);
        require(kind == LIST && typed + hdr + n == len, ERR_RLP);
        (kind, n, hdr, r) = EthTrie._hdr(r);    // status: 1, the single byte 0x01
        require(kind == BYTE && n == 1, ERR_RECEIPT_STATUS);
        (t, r) = EthTrie._skipItem(r);          // cumulativeGasUsed
        (t, r) = EthTrie._skipItem(r);          // logsBloom
        uint logsLen;
        (kind, logsLen, hdr, r) = EthTrie._hdr(r);
        require(kind == LIST, ERR_RLP);
        uint used = 0;
        uint i = 0;
        while (i < index) {
            require(used < logsLen, ERR_NO_LOG);
            unchecked {
                i++;
                // One item: its header gives the bytes to step over.
                uint h;
                if (r.bits() >= 8) h = r.loadUint(8); else (h, r) = _next(r);
                uint size = 0;
                uint lenBytes = 0;
                if (h >= 0xf8) {
                    lenBytes = h - 0xf7;
                } else if (h >= 0xc0) {
                    size = h - 0xc0;
                } else if (h >= 0xb8) {
                    lenBytes = h - 0xb7;
                } else if (h >= 0x80) {
                    size = h - 0x80;
                }
                if (lenBytes > 0) {
                    uint lb = lenBytes * 8;
                    if (uint(r.bits()) >= lb) size = r.loadUint(uint9(lb)); else (size, r) = _bits(r, lb);
                }
                // A length takes at most 8 bytes, so nothing here overflows.
                used += 1 + lenBytes + size;
                uint nb = size * 8;
                if (uint(r.bits()) >= nb) {
                    r.skip(uint10(nb));
                } else {
                    r = _skipBits(r, nb);
                }
            }
        }
        require(used < logsLen, ERR_NO_LOG);
        return r;
    }
}
