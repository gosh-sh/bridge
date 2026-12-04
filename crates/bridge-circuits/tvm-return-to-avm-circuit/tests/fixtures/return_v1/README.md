# TVM return event capture

`return.boc` is the external outbound message exported by the GOSH TVM ordinary transaction executor. The fixture starts with a local account at `0:44…44` and counter 256. Its incoming internal message from `0:aa…aa` carries 2,000,000,000 base units for execution and 1,000,001 units of ECC 3. The compiled contract reads the attached currency, increments its counter, burns the currency, and emits `TvmReturnV1`. The executor applies both actions in the same transaction. The trace reports compute exit 0 and action success with result 0.

| Field | Captured value |
|---|---|
| Compiler | `sold 0.80.1+commit.373cfa2d.mod.Linux.g++`, target `gosh` |
| Executor | `tvm-cli` release `v3.1.0.an`, TVM SDK commit `fd76a8a928f6affcfc1aeddb7cc42f6cd11297a2` |
| Code representation hash | `4fc88869396dcb6dabbcdeb9a9ea6886ec35a20d5c299de3da69744826cb704f` |
| Output representation hash | `f9b834d8de4e27951f496d3508b33993f02398b25dacc92c72160308598e9907` |
| Output header | `ext_out_msg_info$11`, standard workchain 0 source, 256-bit external destination 622, created_lt 1700000010001, created_at 1700000010 |
| Output body | One referenced ordinary cell, 960 data bits, zero references. The 32-bit selector `0x21b0b275` is followed by fixed-width big-endian unsigned fields in compiler ABI order. |

The captured BOC covers a local transaction. The DApp routing key and the historical opening are supplied separately by the vector. Deployment of the fixture uses an address override and a seeded nonce for deterministic tests.

## Reproduce

From this directory, execute the tracked TVC with Python 3 and the released TVM CLI.

```sh
python3 replay.py --cli /path/to/tvm-cli
```

To recompile the Solidity fixture, compare its ABI and TVC byte for byte, and execute it, supply the matching compiler.

```sh
python3 replay.py --cli /path/to/tvm-cli --sold /path/to/sold-0.80.1
```

The script uses the SDK's default blockchain configuration via an unreachable loopback endpoint. It deploys to a temporary account, executes `burn-input.boc`, checks the amount and currency ID in the executor's action trace, and compares the single external message with `return.boc`.
