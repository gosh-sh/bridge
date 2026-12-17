"""The helpers the scenario reads a job's log and a receipt with (conftest.py). Collected before
test_arbitrum_e2e.py and without its fixtures: a helper that reads wrongly fails here, in a
second, and not hours into a run."""

import pytest

from conftest import DEPOSIT_TOPIC, deposit_log, field, given_up, log_lines, plain, unsettled, usdc_owed

# A line as the deposit relayer prints it to a job's log: tracing's colour codes included.
LINE = ("\x1b[2m2026-11-21T01:52:29.140484Z\x1b[0m \x1b[32m INFO\x1b[0m \x1b[2mdeposit_relayer_daemon\x1b[0m"
        "\x1b[2m:\x1b[0m handed finalizeDeposit from the operator's wallet to the node "
        "\x1b[3mdeposit_id\x1b[0m\x1b[2m=\x1b[0m2 \x1b[3mmessage_id\x1b[0m\x1b[2m=\x1b[0mabc "
        "\x1b[3mvalue\x1b[0m\x1b[2m=\x1b[0m966250000\n")
HANDED = "handed finalizeDeposit from the operator's wallet to the node"


def test_plain_strips_the_colour_codes():
    assert "deposit_id=2 message_id=abc value=966250000" in plain(LINE)


def test_log_lines_match_the_message_and_the_whole_id():
    text = LINE + LINE.replace("=\x1b[0m2 ", "=\x1b[0m21 ")
    assert len(log_lines(text, HANDED, 2)) == 1
    assert len(log_lines(text, HANDED, 21)) == 1
    assert log_lines(text, HANDED, 1) == []
    assert log_lines(text, "daemon: finalized", 2) == []


def test_field_reads_one_value():
    line = log_lines(LINE, HANDED, 2)[0]
    assert field(line, "value") == "966250000"
    assert field(line, "answer") is None


def relayer_line(message, deposit_id):
    return LINE.replace(HANDED, message).replace("=\x1b[0m2 ", f"=\x1b[0m{deposit_id} ")


def test_given_up_finds_every_line_that_ends_a_deposit():
    endings = ["deposit parked; check the wallet and the bridge, then run finalize-one manually",
               "deposit parked after max attempts; run finalize-one manually",
               "daemon: deposit cannot be finalized from its receipt; recorded in unprovable_deposit_ids",
               "deposit not credited: its voucher's callback failed; parked for the bridge owner",
               "deposit needs a send from a wallet: its receipt check takes more gas than an external message"]
    for ending in endings:
        text = relayer_line("daemon: finalized", 1) + relayer_line(ending, 2)
        assert len(given_up(text, 2)) == 1, ending
        assert given_up(text, 1) == [], ending


def test_given_up_passes_a_deposit_that_only_waits():
    waits = relayer_line("wallet-path deposit waits; nothing was sent", 2) + LINE
    assert given_up(waits, 2) == []


def test_unsettled_names_every_place_the_relayer_still_keeps_a_deposit():
    """The deposit relayer's state file: a deposit it is done with is behind its cursor and in
    none of its lists. An empty list is not written to the file at all."""
    assert unsettled({"last_processed_deposit_id": 2}, 2) == []
    assert unsettled({"last_processed_deposit_id": 2, "wallet_attempts": [{"deposit_id": 1}]}, 2) == []
    assert unsettled({"last_processed_deposit_id": 2, "wallet_attempts": [{"deposit_id": 2}]}, 2) == \
        ["wallet_attempts"]
    assert unsettled({"last_processed_deposit_id": 2, "outstanding_deposits": [{"deposit_id": 2}]}, 2) == \
        ["outstanding_deposits"]
    for name in ("wallet_deposit_ids", "parked_deposit_ids", "unprovable_deposit_ids"):
        assert unsettled({"last_processed_deposit_id": 2, name: [1, 2]}, 2) == [name]
    assert unsettled({"last_processed_deposit_id": 1}, 2) == ["not processed yet"]
    assert unsettled({}, 0) == ["not processed yet"]
    both = {"last_processed_deposit_id": 2, "wallet_attempts": [{"deposit_id": 2}],
            "outstanding_deposits": [{"deposit_id": 2}]}
    assert unsettled(both, 2) == ["wallet_attempts", "outstanding_deposits"]


def test_the_deposit_topic_is_the_bridge_event():
    assert DEPOSIT_TOPIC == "0x935bca73ba823197b8e5564da08c2c294de3811fc4a4cb482e6af4fd08623c0e"


def test_deposit_log_finds_the_bridges_deposit():
    bridge, other = "0x" + "ab" * 20, "0x" + "11" * 20
    seven = "0x" + "00" * 31 + "07"
    receipt = {"logs": [{"address": other, "topics": [DEPOSIT_TOPIC, seven]},
                        {"address": bridge, "topics": ["0x" + "00" * 32]},
                        {"address": bridge.upper().replace("0X", "0x"), "topics": [DEPOSIT_TOPIC, seven]}]}
    assert deposit_log(receipt, bridge) == (2, 7)
    with pytest.raises(AssertionError):
        deposit_log({"logs": receipt["logs"][:2]}, bridge)


class WordsOf:
    """An Arbitrum reader that answers `words` with the words given, and keeps what it was asked."""

    def __init__(self, words):
        self.words_given, self.asked = words, []

    def words(self, to, signature, args=b"", block="latest"):
        self.asked.append((to, signature, args))
        return self.words_given


def test_usdc_owed_is_the_liabilities_of_the_bridges_usdc():
    arb = WordsOf([0xAA, 6, 1, 10**10, 10**10, 2_020_000])
    assert usdc_owed(arb, "0xbridge") == 2_020_000
    assert arb.asked == [("0xbridge", "tokenInfo(uint32)", (3).to_bytes(32, "big"))]


@pytest.mark.parametrize("first, second", [("usdc", "nackl"), ("nackl", "usdc")])
def test_credit_wait_requires_both_deposit_blocks(monkeypatch, first, second):
    from unittest.mock import Mock

    import test_arbitrum_e2e as scenario

    arb, run = Mock(), Mock()
    blocks = {"usdc": "0x" + "ab" * 32, "nackl": "0x" + "cd" * 32}
    receipts = {tx: Mock(side_effect=[OSError("RPC unavailable"), None, {"blockHash": blocks[tx]}])
                for tx in blocks}
    arb.receipt.side_effect = lambda tx: receipts[tx]()
    run.log.return_value = "proveBlock sent\nthe bridge accepts the deposit block"
    accepted = {blocks[first]}
    failures = [AssertionError("getter unavailable")]

    def an(method, chain, block):
        assert (method, chain) == ("accepted", scenario.ARB_CHAIN)
        if failures:
            raise failures.pop()
        return {"ACCEPTED": "true" if block in accepted else "false"}

    def wait(what, check, timeout, interval=10, log=None):
        if timeout == 300:
            assert not check()
            assert not check()
            return check()
        if timeout == scenario.ANCHOR_SECS:
            assert not check()
            assert not check()
            accepted.add(blocks[second])
        assert check(), what

    monkeypatch.setattr(scenario, "wait_for", wait)
    scenario.test_61_deposit_block_anchored(run, an, arb, {"deposit_tx": "usdc", "nackl_deposit_tx": "nackl"})
    assert blocks[second] in accepted
