#!/usr/bin/env python3
"""Check the ceremony operands in the generated snark-verifier Yul format."""

from dataclasses import dataclass
from pathlib import Path
import re
import sys


# Hermez PPoT points from the published powersOfTau28_hez_final_08.ptau
# (snarkjs README, BN254 table), sections tauG1[0] and tauG2[0:2]. They also
# match tvm-sdk v3.1.0.an's KZG_*_BYTES after removing Montgomery encoding.
# EIP-197 uses x.c1, x.c0, y.c1, y.c0. Negate both y coefficients of [s]G2.
G0 = (1, 2)
G2 = (
    0x198e9393920d483a7260bfb731fb5d25f1aa493335a9e71297e485b7aef312c2,
    0x1800deef121f1e76426a00665e5c4479674322d4f75edadd46debd5cd992f6ed,
    0x090689d0585ff075ec9e99ad690c3395bc4b313370b38ef355acdadcd122975b,
    0x12c85ea5db8c6deb4aab71808dcb408fe3d1e7690c43d37b4ce6cc0166fa7daa,
)
NEG_S_G2 = (
    0x26186a2d65ee4d2f9c9a5b91f86597d35f192cd120caf7e935d8443d1938e23d,
    0x30441fd1b5d3370482c42152a8899027716989a6996c2535bc9f7fee8aaef79e,
    0x16f363f103c80d7bbc8ad3c6867e0822bbc6000be91a4689755c7df40221c145,
    0x2b1cbb3e521edf5a622d82762a44a5e63f1e50b332d71154a4a7958d6011deff,
)
VERIFIERS = ("BridgeWithdrawal", "Fallback", "LayerHashes", "Primary")
WORD = 32
NUMBER = r"(?:0x[0-9a-fA-F]+|0|[1-9][0-9]*)"
STORE = re.compile(rf"mstore\(({NUMBER}),(.+)\)")
LOAD = re.compile(rf"mload\(({NUMBER})\)")
SCALAR = re.compile(
    rf"{NUMBER}|keccak256\({NUMBER},{NUMBER}\)|mod\({LOAD.pattern},f_q\)"
    rf"|mulmod\((?:{NUMBER}|{LOAD.pattern}),{LOAD.pattern},f_q\)|sub\(f_q,{LOAD.pattern}\)"
)
CALL = re.compile(
    rf"success:=and\(eq\(staticcall\(gas\(\),({NUMBER}),({NUMBER}),({NUMBER}),"
    rf"({NUMBER}),({NUMBER})\),1\),success\)"
)
WRAPPER = ["pragmasolidity0.8.19;", "contractHalo2Verifier{",
           "fallback(bytescalldata)externalreturns(bytesmemory){", 'assembly("memory-safe"){']


@dataclass(frozen=True)
class Precompile:
    address: int
    input_offset: int
    input_size: int
    output_offset: int
    output_size: int

    def inplace(self, input_words, output_words):
        return (self.input_offset % WORD == 0 and self.input_offset == self.output_offset
                and self.input_size == input_words * WORD and self.output_size == output_words * WORD)


def store_at(line, offset):
    match = STORE.fullmatch(line)
    if not match or int(match[1], 0) != offset:
        raise ValueError(f"missing operand store at memory offset {offset:#x}")
    return match[2]


def check_source(source):
    # Generated sources use printable ASCII and ordinary source whitespace only.
    # Reject other separators before stripping comments or normalizing whitespace.
    if any(ord(character) >= 127 or (ord(character) < 32 and character not in "\t\r\n")
           for character in source):
        raise ValueError("unsupported verifier source character")
    # Match the generated statements after stripping line comments and whitespace.
    # Block comments and other wrappers are outside the supported format.
    code = [token for line in source.split("\n") if (token := re.sub(r"\s+", "", line.split("//", 1)[0]))]
    if code[:4] != WRAPPER or any("/*" in line or "*/" in line for line in code):
        raise ValueError("unsupported verifier wrapper")
    calls = {}
    depth = 0
    top_level = set()
    for index, line in enumerate(code):
        if depth == 3:
            top_level.add(index)
        depth += line.count("{") - line.count("}")
        if "staticcall(" in line:
            match = CALL.fullmatch(line)
            if not match:
                raise ValueError("unsupported precompile call")
            calls[index] = Precompile(*(int(word, 0) for word in match.groups()))
    pairing = [index for index, call in calls.items() if call.address == 8]
    if depth or len(pairing) != 1:
        raise ValueError("expected one pairing call in a balanced verifier")
    end = pairing[0]
    pair = calls[end]
    base = pair.input_offset
    success = re.fullmatch(rf"success:=and\(eq\({LOAD.pattern},1\),success\)", code[end + 1]) if end + 1 < len(code) else None
    if (end < 12 or end not in top_level or not pair.inplace(12, 1) or not success or int(success[1], 0) != base
            or code[end + 2:] != ["ifiszero(success){revert(0,0)}", "return(0,0)", "}", "}", "}"]):
        raise ValueError("unsupported pairing call or result layout")

    # The twelve stores must be consecutive and write the very buffer read by
    # the pairing precompile. A declaration or an earlier store cannot satisfy this check.
    for word in range(12):
        operand = store_at(code[end - 12 + word], base + word * WORD)
        if word in (0, 1, 6, 7):
            if not LOAD.fullmatch(operand):
                raise ValueError("unsupported pairing G1 operand")
        else:
            point, coordinate = (G2, word - 2) if word < 6 else (NEG_S_G2, word - 8)
            if not re.fullmatch(NUMBER, operand) or int(operand, 0) != point[coordinate]:
                raise ValueError(f"noncanonical {'G2' if word < 6 else '-[s]G2'} coordinate {coordinate}")

    # snark-verifier starts its MSM with g[0]; later ECMULs also take literal
    # verification-key points, so they cannot identify the generator site.
    start = next((index for index, call in calls.items() if call.address in (6, 7)), -1)
    if not 3 <= start < end or start not in top_level:
        raise ValueError("missing generator multiplication")
    generator = calls[start]
    if generator.address != 7 or not generator.inplace(3, 2):
        raise ValueError("unsupported generator multiplication")
    coordinates = [store_at(code[start - 3 + word], generator.input_offset + word * WORD) for word in range(3)]
    if (not all(re.fullmatch(NUMBER, coordinate) for coordinate in coordinates[:2])
            or tuple(int(coordinate, 0) for coordinate in coordinates[:2]) != G0
            or not LOAD.fullmatch(coordinates[2])):
        raise ValueError("noncanonical g[0] at the ECMUL input")

    # Follow the generator multiplication through the generated straight-line
    # point arithmetic. Reject a detached calculation of the right constants.
    output = generator.output_offset
    dependent = {output, output + WORD}
    for index in range(start + 1, end):
        line = code[index]
        store = STORE.fullmatch(line)
        if store and int(store[1], 0) % WORD == 0:
            destination = int(store[1], 0)
            load = LOAD.fullmatch(store[2])
            if load and int(load[1], 0) in dependent:
                dependent.add(destination)
            elif (load and int(load[1], 0) % WORD == 0) or SCALAR.fullmatch(store[2]):
                dependent.discard(destination)
            else:
                raise ValueError("unsupported store on the pairing path")
            continue
        call = calls.get(index)
        if not call or call.address not in (6, 7) or not call.inplace(4 if call.address == 6 else 3, 2):
            raise ValueError("unsupported operation on the pairing path")
        point = {call.input_offset, call.input_offset + WORD}
        other = {word + 2 * WORD for word in point}
        if point <= dependent or (call.address == 6 and other <= dependent):
            dependent.update(point)
        else:
            dependent.difference_update(point)
    if not ({base, base + WORD} <= dependent or {base + 6 * WORD, base + 7 * WORD} <= dependent):
        raise ValueError("g[0] result is disconnected from the pairing input")


def main(directory):
    sources = set(directory.glob("*AggregatorVerifier.sol"))
    sources.update(directory / f"{name}AggregatorVerifier.sol" for name in VERIFIERS)
    for path in sorted(sources):
        try:
            check_source(path.read_text(encoding="utf-8"))
        except (OSError, ValueError) as error:
            print(f"FAIL  {path.name}: {error}", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(Path(sys.argv[1])))
