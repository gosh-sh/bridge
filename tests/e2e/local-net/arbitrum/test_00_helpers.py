"""The helpers the scenario reads a job's log and a receipt with (conftest.py). Collected before
test_arbitrum_e2e.py and without its fixtures: a helper that reads wrongly fails here, in a
second, and not hours into a run."""

import pytest

from conftest import DEPOSIT_TOPIC, deposit_log, field, log_lines, plain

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
