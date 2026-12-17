// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

import "forge-std/Test.sol";

import "../src/AckiNackiBridge.sol";
import "../src/MockBlockHeaderOracle.sol";
import "../src/IPrimaryVerifier.sol";
import "../src/IFallbackVerifier.sol";
import "../src/ILayerHashesMovementVerifier.sol";

import "./helpers/VerifyBlockConfigLib.sol";
import "./mocks/MockPrimaryVerifier.sol";
import "./mocks/MockFallbackVerifier.sol";
import "./mocks/MockLayerHashesMovementVerifier.sol";
import "./mocks/MockERC20.sol";
import { MockAaveLib } from "./helpers/MockAaveLib.sol";

/// @title AckiNackiBridgeApplyBkSetUpdateOrderingTest
/// @notice After `applyBkSetUpdate(N)`, `verifyBlock` accepts for
///         `blockSeqNo <= N` the set that signed that block. The bridge
///         keeps every retired set, so rotations may land any number of
///         bundles ahead of the layer cursor. `verifyBlock` refuses a block
///         with fewer layers than a bundle boundary carries at
///         `bundleStride`.
///
/// @dev The pre-existing `AckiNackiBridgeApplyBkSetUpdate.t.sol` covers the
///      other rotation invariants (canonicity, Merkle fold, monotonicity, ...).
///      This suite is scoped strictly to the ordering hazard.
contract AckiNackiBridgeApplyBkSetUpdateOrderingTest is Test {
    AckiNackiBridge internal bridge;
    MockPrimaryVerifier internal primary;
    MockFallbackVerifier internal fallbackVerifier;

    uint256 internal constant L2 = 0xA11CE;
    uint256 internal constant L3 = 0xB0B;
    /// @dev Rotation seq_no. Small so `_primeLayerCursor` fast-forwards
    ///      with a single `verifyBlock` in tests that need one.
    uint64 internal constant N = 5;

    /// @dev BN254 scalar field order.
    uint256 internal constant R =
        0x30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001;

    bytes32 internal constant SIB_H01 = bytes32(uint256(0x1234));
    bytes32 internal constant SIB_H4_7 = bytes32(uint256(0x5678));
    bytes32 internal constant SIB_H8_15 = bytes32(uint256(0x9ABC));

    event BkSetUpdated(
        uint256 indexed oldCommitment, uint256 indexed newCommitment, uint64 indexed blockSeqNo
    );

    function setUp() public {
        MockBlockHeaderOracle oracle = new MockBlockHeaderOracle();
        MockERC20 usdc = new MockERC20("Mock USDC", "mUSDC", 6);
        primary = new MockPrimaryVerifier();
        fallbackVerifier = new MockFallbackVerifier();
        MockLayerHashesMovementVerifier layer = new MockLayerHashesMovementVerifier();

        primary.setShouldAccept(true);
        fallbackVerifier.setShouldAccept(true);
        layer.setShouldAccept(true);

        AckiNackiBridge.VerifyBlockConfig memory vb = VerifyBlockConfigLib.with(
            IPrimaryVerifier(address(primary)),
            IFallbackVerifier(address(fallbackVerifier)),
            ILayerHashesMovementVerifier(address(layer)),
            L2,
            0
        );

        bridge = new AckiNackiBridge(
            address(oracle),
            address(usdc),
            MockAaveLib.pool(address(usdc)),
            MockAaveLib.aToken(address(usdc)),
            vb,
            VerifyBlockConfigLib.disabledWithdraw()
        );
    }

    // -----------------------------------------------------------------
    // Case 1 — direct rotation ahead of a fresh layer cursor
    // -----------------------------------------------------------------

    /// @notice Fresh deploy, `storedLastSeenBlockSeqNo == 0`. The first
    ///         rotation may apply; `verifyBlock(N)` then still binds to OLD.
    function test_applyBkSetUpdate_aheadOfLayerCursor_primary_thenVerifyOld() public {
        _assertPristine();
        _applyPrimary(_merkleRoot(L2, L3), N, L2, L3);

        assertEq(bridge.storedBkSetCommitment(), L3);
        assertEq(bridge.storedPrevBkSetCommitment(), L2);
        assertEq(bridge.storedLastBkSetUpdateSeqNo(), N);
        assertEq(bridge.storedLastSeenBlockSeqNo(), 0, "rotation must not advance the layer cursor");

        _primeLayerCursor(N, L2);
        assertEq(bridge.storedLastSeenBlockSeqNo(), N);
    }

    /// @notice Symmetric on the Fallback path.
    function test_applyBkSetUpdate_aheadOfLayerCursor_fallback_thenVerifyOld() public {
        _assertPristine();
        _applyFallback(_merkleRoot(L2, L3), N, L2, L3);
        _primeLayerCursor(N, L2);
        assertEq(bridge.storedLastSeenBlockSeqNo(), N);
        assertEq(bridge.storedBkSetCommitment(), L3);
    }

    // -----------------------------------------------------------------
    // Case 2 — equality boundary (`blockSeqNo == storedLastSeenBlockSeqNo`)
    // -----------------------------------------------------------------

    /// @notice The invariant is `<=`, not `<`. The combined-block correct-order
    ///         path lands here: `verifyBlock(N)` sets `storedLastSeen == N`,
    ///         then `applyBkSetUpdate(N)` must proceed.
    function test_applyBkSetUpdate_atLayerCursor_succeeds() public {
        _primeLayerCursor(N, L2);
        assertEq(bridge.storedLastSeenBlockSeqNo(), N, "layer cursor at N");

        vm.expectEmit(true, true, true, true);
        emit BkSetUpdated(L2, L3, N);
        _applyPrimary(_merkleRoot(L2, L3), N, L2, L3);

        assertEq(bridge.storedBkSetCommitment(), L3, "commitment rotated");
        assertEq(bridge.storedLastBkSetUpdateSeqNo(), N, "update cursor advanced");
        assertEq(bridge.storedLastSeenBlockSeqNo(), N, "rotation must not advance the layer cursor");
    }

    // -----------------------------------------------------------------
    // Case 3 — combined block (rotation + bundle boundary at same block N)
    // -----------------------------------------------------------------

    /// @notice Correct order: `verifyBlock(N)` first, then `applyBkSetUpdate(N)`.
    ///         Both succeed; both cursors advance to `N`.
    function test_applyBkSetUpdate_combinedBlock_correctOrder_succeeds() public {
        _primeLayerCursor(N, L2);

        uint256 root = _merkleRoot(L2, L3);
        vm.expectEmit(true, true, true, true);
        emit BkSetUpdated(L2, L3, N);
        _applyPrimary(root, N, L2, L3);

        assertEq(bridge.storedBkSetCommitment(), L3);
        assertEq(bridge.storedPrevBkSetCommitment(), L2);
        assertEq(bridge.storedLastBkSetUpdateSeqNo(), N);
        assertEq(bridge.storedLastSeenBlockSeqNo(), N);
    }

    /// @notice Apply first, then `verifyBlock(N)` under OLD. The rotation
    ///         block is signed by the outgoing set; accepting the previous
    ///         commitment is what makes apply-ahead safe.
    function test_applyBkSetUpdate_thenVerifyBlock_acceptsPrevCommitment() public {
        _assertPristine();
        _applyPrimary(_merkleRoot(L2, L3), N, L2, L3);
        _primeLayerCursor(N, L2);
        assertEq(bridge.storedLastSeenBlockSeqNo(), N);
        assertEq(bridge.storedBkSetCommitment(), L3);
        assertEq(bridge.storedPrevBkSetCommitment(), L2);
    }

    // -----------------------------------------------------------------
    // Case 4 — rotations ahead of the layer cursor
    // -----------------------------------------------------------------

    /// @notice Fallback path forwards a non-zero baked `lastSeen`.
    function test_applyBkSetUpdate_fallback_forwardsBakedLastSeen() public {
        fallbackVerifier.setExpectedLastSeenBlockSeqNo(3);
        _applyFallbackWithLastSeen(_merkleRoot(L2, L3), N, 3, L2, L3);
        assertEq(bridge.storedLastBkSetUpdateSeqNo(), N);
    }

    /// @notice After the cursor covers the first rotation, a further
    ///         rotation may apply even if it is ahead of the cursor.
    function test_applyBkSetUpdate_secondRotation_afterCover_mayLeadCursor() public {
        _primeLayerCursor(N, L2);
        _applyPrimary(_merkleRoot(L2, L3), N, L2, L3);

        uint256 l4 = 0xC0DE;
        _applyPrimary(_merkleRoot(L3, l4), N + 3, L3, l4);
        assertEq(bridge.storedLastBkSetUpdateSeqNo(), N + 3);
        assertEq(bridge.storedLastSeenBlockSeqNo(), N);
        _primeLayerCursor(N + 1, L3);
        assertEq(bridge.storedLastSeenBlockSeqNo(), N + 1);
    }

    // -----------------------------------------------------------------
    // Case 4-B — bundle-aware burst (shellnet BK-rotation pattern)
    // -----------------------------------------------------------------
    //
    // The default `bundleStride == 1` suite above exercises the degenerate
    // case where every block is a bundle boundary. Shellnet rotates in
    // bursts of several key-blocks within one bundle window (`W² = 16384`
    // under L2). These tests stand up a fresh bridge with a production
    // stride, where a bundle boundary carries at least two layers.

    uint64 internal constant STRIDE = 16384;

    function _rebuildBridgeWithStride(uint64 stride) internal {
        MockBlockHeaderOracle oracle = new MockBlockHeaderOracle();
        MockERC20 usdc = new MockERC20("Mock USDC", "mUSDC", 6);
        MockLayerHashesMovementVerifier layer = new MockLayerHashesMovementVerifier();
        layer.setShouldAccept(true);
        AckiNackiBridge.VerifyBlockConfig memory vb = VerifyBlockConfigLib.withStride(
            IPrimaryVerifier(address(primary)),
            IFallbackVerifier(address(fallbackVerifier)),
            ILayerHashesMovementVerifier(address(layer)),
            L2,
            0,
            stride
        );
        bridge = new AckiNackiBridge(
            address(oracle),
            address(usdc),
            MockAaveLib.pool(address(usdc)),
            MockAaveLib.aToken(address(usdc)),
            vb,
            VerifyBlockConfigLib.disabledWithdraw()
        );
    }

    /// @notice Two rotations in one bundle window, with the boundary below
    ///         them verified in between.
    function test_applyBkSetUpdate_sameBundleWindow_appliesBackToBack() public {
        _rebuildBridgeWithStride(STRIDE);
        uint64 n1 = STRIDE + 10;
        uint64 n2 = n1 + 3;

        _applyPrimary(_merkleRoot(L2, L3), n1, L2, L3);
        _verifyN(STRIDE, L2, 2);
        assertEq(bridge.storedLastSeenBlockSeqNo(), STRIDE);

        uint256 l4 = 0xC0DE;
        _applyPrimary(_merkleRoot(L3, l4), n2, L3, l4);
        assertEq(bridge.storedBkSetCommitment(), l4);
        assertEq(bridge.storedPrevBkSetCommitment(), L3);
        assertEq(bridge.storedLastBkSetUpdateSeqNo(), n2);
    }

    /// @notice The shellnet burst as it lands: several rotations before the
    ///         next owed boundary, none of them at or past it, apply one after
    ///         another with the cursor never moving — no `verifyBlock` between
    ///         them.
    function test_applyBkSetUpdate_burstBeforeBoundary_appliesAtUnmovedCursor() public {
        _rebuildBridgeWithStride(STRIDE);
        uint256 l4 = 0xC0DE;
        uint256 l5 = 0xD00D;

        _applyPrimary(_merkleRoot(L2, L3), 10, L2, L3);
        _applyPrimary(_merkleRoot(L3, l4), 13, L3, l4);
        _applyPrimary(_merkleRoot(l4, l5), STRIDE - 1, l4, l5);

        assertEq(bridge.storedLastSeenBlockSeqNo(), 0);
        assertEq(bridge.storedBkSetCommitment(), l5);
        assertEq(bridge.storedPrevBkSetCommitment(), l4);
        assertEq(bridge.storedLastBkSetUpdateSeqNo(), STRIDE - 1);
    }

    /// @notice With the verifier triple wired, a zero `bundleStride` is
    ///         refused at construction: `verifyBlock` would take a block of
    ///         any order.
    function test_constructor_zeroBundleStride_revertsInvalidBundleStride() public {
        MockBlockHeaderOracle oracle = new MockBlockHeaderOracle();
        MockERC20 usdc = new MockERC20("Mock USDC", "mUSDC", 6);
        MockLayerHashesMovementVerifier layer = new MockLayerHashesMovementVerifier();
        AckiNackiBridge.VerifyBlockConfig memory vb = VerifyBlockConfigLib.withStride(
            IPrimaryVerifier(address(primary)),
            IFallbackVerifier(address(fallbackVerifier)),
            ILayerHashesMovementVerifier(address(layer)),
            L2,
            0,
            0
        );
        AckiNackiBridge.BridgeWithdrawConfig memory wd = VerifyBlockConfigLib.disabledWithdraw();
        MockAaveLib.pool(address(usdc));
        vm.expectRevert(AckiNackiBridge.InvalidBundleStride.selector);
        new AckiNackiBridge(
            address(oracle),
            address(usdc),
            MockAaveLib.pool(address(usdc)),
            MockAaveLib.aToken(address(usdc)),
            vb,
            wd
        );
    }

    // -----------------------------------------------------------------
    // Case 5 — `_expectedBkSetFor` negatives
    // -----------------------------------------------------------------

    /// @notice After apply(N) a later block signed by the outgoing set
    ///         reverts. This is the point of rotating.
    function test_verifyBlock_afterRotation_rejectsPrevCommitmentPastN() public {
        _applyPrimary(_merkleRoot(L2, L3), N, L2, L3);
        uint256 anchor = bridge.expectedPrevAnchor(1);
        vm.expectRevert(
            abi.encodeWithSelector(AckiNackiBridge.BkSetCommitmentMismatch.selector, L2, L3)
        );
        _verify(N + 1, L2, anchor);
    }

    /// @notice At or below N the new set is not yet the signer.
    function test_verifyBlock_afterRotation_rejectsNewCommitmentAtOrBeforeN() public {
        _applyPrimary(_merkleRoot(L2, L3), N, L2, L3);
        uint256 anchor = bridge.expectedPrevAnchor(1);
        vm.expectRevert(
            abi.encodeWithSelector(AckiNackiBridge.BkSetCommitmentMismatch.selector, L3, L2)
        );
        _verify(N, L3, anchor);
    }

    // -----------------------------------------------------------------
    // Case 6 — every retired set stays
    // -----------------------------------------------------------------

    /// @notice seq_no runs 18 ahead of height: the true boundary at height
    ///         `STRIDE` has seq_no `STRIDE + 18`. Two rotations land between
    ///         `STRIDE` and it, then that bundle arrives signed by the set
    ///         after the second rotation. A bridge that kept one outgoing set
    ///         and gated rotations on `blockSeqNo / bundleStride` refused the
    ///         second rotation and then the bundle.
    function test_divergedCounters_twoRotationsBeforeTheBoundary() public {
        _rebuildBridgeWithStride(STRIDE);
        uint256 l4 = 0xC0DE;
        _applyPrimary(_merkleRoot(L2, L3), STRIDE + 3, L2, L3);
        _applyPrimary(_merkleRoot(L3, l4), STRIDE + 6, L3, l4);
        assertEq(bridge.storedLastBkSetUpdateSeqNo(), STRIDE + 6);

        _verifyN(STRIDE + 18, l4, 2);
        assertEq(bridge.storedLastSeenBlockSeqNo(), STRIDE + 18);
    }

    /// @notice Three rotations ahead of the layer cursor. Each block takes
    ///         the set that signed it: the one whose rotation block is the
    ///         first at or above it, or the current one above the last.
    function test_eachBlockNeedsItsOwnSet() public {
        _rebuildBridgeWithStride(STRIDE);
        uint256 l4 = 0xC0DE;
        uint256 l5 = 0xD00D;
        assertEq(bridge.storedPrevBkSetCommitment(), 0, "no rotation yet");
        assertEq(bridge.expectedBkSetCommitment(1), L2, "genesis set before any rotation");

        _applyPrimary(_merkleRoot(L2, L3), 100, L2, L3);
        _applyPrimary(_merkleRoot(L3, l4), 200, L3, l4);
        _applyPrimary(_merkleRoot(l4, l5), 300, l4, l5);

        assertEq(bridge.expectedBkSetCommitment(1), L2);
        assertEq(bridge.expectedBkSetCommitment(100), L2);
        assertEq(bridge.expectedBkSetCommitment(101), L3);
        assertEq(bridge.expectedBkSetCommitment(200), L3);
        assertEq(bridge.expectedBkSetCommitment(201), l4);
        assertEq(bridge.expectedBkSetCommitment(300), l4);
        assertEq(bridge.expectedBkSetCommitment(301), l5);
        assertEq(bridge.storedPrevBkSetCommitment(), l4, "the set the latest rotation replaced");

        _verifyN(150, L3, 2);
        _verifyN(250, l4, 2);
        _verifyN(400, l5, 2);
        assertEq(bridge.storedLastSeenBlockSeqNo(), 400);
    }

    /// @notice Nine rotations: the search lands on the right set on both
    ///         sides of every rotation block, with an odd and an even number
    ///         of entries.
    function test_expectedBkSetCommitment_manyRetiredSets() public {
        uint256 current = L2;
        for (uint64 i = 1; i <= 9; i++) {
            uint256 next = 0x10000 + i;
            _applyPrimary(_merkleRoot(current, next), i * 10, current, next);
            current = next;
            for (uint64 j = 1; j <= i; j++) {
                uint256 signer = j == 1 ? L2 : 0x10000 + j - 1;
                assertEq(bridge.expectedBkSetCommitment(j * 10 - 9), signer, "first block");
                assertEq(bridge.expectedBkSetCommitment(j * 10), signer, "rotation block");
            }
            assertEq(bridge.expectedBkSetCommitment(i * 10 + 1), current, "above the last");
        }
    }

    /// @notice A block below a rotation is refused with a set that did not
    ///         sign it: an older retired set or the current one.
    function test_verifyBlock_wrongRetiredSet_reverts() public {
        _rebuildBridgeWithStride(STRIDE);
        uint256 l4 = 0xC0DE;
        uint256 l5 = 0xD00D;
        _applyPrimary(_merkleRoot(L2, L3), 100, L2, L3);
        _applyPrimary(_merkleRoot(L3, l4), 200, L3, l4);
        _applyPrimary(_merkleRoot(l4, l5), 300, l4, l5);

        (uint256[10] memory layers, uint256 anchor) = _twoLayerBlock(150);
        vm.expectRevert(
            abi.encodeWithSelector(AckiNackiBridge.BkSetCommitmentMismatch.selector, L2, L3)
        );
        _submit(150, L2, 2, layers, anchor);

        vm.expectRevert(
            abi.encodeWithSelector(AckiNackiBridge.BkSetCommitmentMismatch.selector, l5, L3)
        );
        _submit(150, l5, 2, layers, anchor);

        assertEq(bridge.storedLastSeenBlockSeqNo(), 0, "nothing accepted");
        _submit(150, L3, 2, layers, anchor);
        assertEq(bridge.storedLastSeenBlockSeqNo(), 150);
    }

    // -----------------------------------------------------------------
    // Case 7 — `verifyBlock` only at bundle boundaries
    // -----------------------------------------------------------------

    /// @notice At stride 16384 a one-layer block lies between two bundle
    ///         boundaries and is refused after the bridge has a cursor.
    function test_verifyBlock_betweenBoundaries_reverts() public {
        _rebuildBridgeWithStride(STRIDE);
        _verifyN(STRIDE, L2, 2);

        uint256[10] memory layers;
        layers[0] = 1;
        uint256 anchor = bridge.expectedPrevAnchor(1);
        vm.expectRevert(
            abi.encodeWithSelector(AckiNackiBridge.NotBundleBoundary.selector, uint8(1))
        );
        _submit(STRIDE + 128, L2, 1, layers, anchor);
        assertEq(bridge.storedLastSeenBlockSeqNo(), STRIDE, "cursor unchanged");

        _verifyN(2 * STRIDE, L2, 2);
        assertEq(bridge.storedLastSeenBlockSeqNo(), 2 * STRIDE);
    }

    /// @notice The first block after deployment obeys the same rule: one
    ///         layer is refused, two and three are accepted.
    function test_verifyBlock_firstBlock_betweenBoundaries_reverts() public {
        _rebuildBridgeWithStride(STRIDE);
        uint256[10] memory layers;
        layers[0] = 1;
        uint256 anchor = bridge.expectedPrevAnchor(1);
        vm.expectRevert(
            abi.encodeWithSelector(AckiNackiBridge.NotBundleBoundary.selector, uint8(1))
        );
        _submit(128, L2, 1, layers, anchor);
        _assertPristine();

        _verifyN(STRIDE, L2, 2);
        _verifyN(2 * STRIDE, L2, 3);
        assertEq(bridge.storedLastSeenBlockSeqNo(), 2 * STRIDE);
    }

    /// @notice At a level-1 stride (1024) every key block with one layer is
    ///         a bundle boundary candidate: the rule refuses nothing.
    function test_verifyBlock_levelOneStride_acceptsOneLayer() public {
        _rebuildBridgeWithStride(1024);
        _verifyN(1024, L2, 1);
        assertEq(bridge.storedLastSeenBlockSeqNo(), 1024);
    }

    // -----------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------

    /// @dev Assert every rotation-side state field is at construction defaults
    ///      and the layer cursor has not moved. Used before/after a call that
    ///      must not mutate state.
    function _assertPristine() internal view {
        assertEq(bridge.storedBkSetCommitment(), L2, "BK commitment unchanged");
        assertEq(bridge.storedLastBkSetUpdateSeqNo(), 0, "BK-update cursor unchanged");
        assertEq(bridge.storedLastSeenBlockSeqNo(), 0, "layer cursor unchanged");
    }

    /// @dev Fast-forward `storedLastSeenBlockSeqNo` to `target` via a single
    ///      `verifyBlock` submission. `verifyBlock`'s only monotonicity
    ///      requirement is strict-greater, so any positive `target` works from
    ///      a fresh state.
    function _primeLayerCursor(uint64 target, uint256 bkSet) internal {
        _verify(target, bkSet, bridge.expectedPrevAnchor(1));
    }

    function _verify(uint64 target, uint256 bkSet, uint256 prevAnchor) internal {
        uint256[10] memory layers;
        layers[0] = 1;
        bridge.verifyBlock(
            AckiNackiBridge.FinalizationType.Primary,
            hex"00",
            hex"00",
            1,
            bkSet,
            target,
            1,
            layers,
            prevAnchor
        );
    }

    /// @dev Verify a block at `target` carrying `nl` layers, against the
    ///      anchor the bridge expects.
    function _verifyN(uint64 target, uint256 bkSet, uint8 nl) internal {
        uint256[10] memory layers;
        for (uint256 i = 0; i < nl; i++) {
            layers[i] = uint256(target) * 10 + i + 1;
        }
        _submit(target, bkSet, nl, layers, bridge.expectedPrevAnchor(nl));
    }

    /// @dev Layers and anchor of a two-layer block at `target`, read before
    ///      `vm.expectRevert` so that the cheatcode applies to `verifyBlock`.
    function _twoLayerBlock(uint64 target)
        internal
        view
        returns (uint256[10] memory layers, uint256 anchor)
    {
        layers[0] = uint256(target) * 10 + 1;
        layers[1] = uint256(target) * 10 + 2;
        anchor = bridge.expectedPrevAnchor(2);
    }

    function _submit(
        uint64 target,
        uint256 bkSet,
        uint8 nl,
        uint256[10] memory layers,
        uint256 anchor
    ) internal {
        bridge.verifyBlock(
            AckiNackiBridge.FinalizationType.Primary,
            hex"00",
            hex"00",
            1,
            bkSet,
            target,
            nl,
            layers,
            anchor
        );
    }

    function _applyPrimary(uint256 blockId, uint64 seqNo, uint256 oldL2, uint256 newL3) internal {
        bridge.applyBkSetUpdate(
            AckiNackiBridge.FinalizationType.Primary,
            hex"00",
            blockId,
            seqNo,
            0,
            oldL2,
            newL3,
            SIB_H01,
            SIB_H4_7,
            SIB_H8_15
        );
    }

    function _applyFallback(uint256 blockId, uint64 seqNo, uint256 oldL2, uint256 newL3) internal {
        _applyFallbackWithLastSeen(blockId, seqNo, 0, oldL2, newL3);
    }

    function _applyFallbackWithLastSeen(
        uint256 blockId,
        uint64 seqNo,
        uint64 lastSeen,
        uint256 oldL2,
        uint256 newL3
    ) internal {
        bridge.applyBkSetUpdate(
            AckiNackiBridge.FinalizationType.Fallback,
            hex"00",
            blockId,
            seqNo,
            lastSeen,
            oldL2,
            newL3,
            SIB_H01,
            SIB_H4_7,
            SIB_H8_15
        );
    }

    /// @dev Depth-4 fold of the L2/L3 pair up to the block-id root, mapped into
    ///      BN254 `Fr`. Mirrors the helper in
    ///      `AckiNackiBridgeApplyBkSetUpdate.t.sol`.
    function _merkleRoot(uint256 l2, uint256 l3) internal pure returns (uint256) {
        bytes32 h23 = sha256(abi.encodePacked(_le(l2), _le(l3)));
        bytes32 h0_3 = sha256(abi.encodePacked(SIB_H01, h23));
        bytes32 h0_7 = sha256(abi.encodePacked(h0_3, SIB_H4_7));
        return uint256(sha256(abi.encodePacked(h0_7, SIB_H8_15))) % R;
    }

    /// @dev Little-endian `Fr::to_repr()` image, matching the bytes the AN
    ///      node hashes into leaves L2/L3.
    function _le(uint256 value) internal pure returns (bytes32) {
        uint256 reversed;
        for (uint256 i = 0; i < 32; i++) {
            reversed = (reversed << 8) | (value & 0xff);
            value >>= 8;
        }
        return bytes32(reversed);
    }
}
