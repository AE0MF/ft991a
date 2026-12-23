#!/usr/bin/env python3
# Copyright 2026 Matt Franklin
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
"""Convert the key-probe ELF into a UF2 file for the board's UF2 bootloader.

Usage: python3 uf2.py <elf> <out.uf2>

Reads the ELF's loadable segments (by physical address), so no objcopy is
needed. Family id 0xADA52840 is the nRF52840 family of Adafruit's UF2
bootloader.
"""
import struct
import sys

FAMILY = 0xADA52840
PAYLOAD = 256


def segments(elf):
    if elf[:4] != b"\x7fELF" or elf[4] != 1 or elf[5] != 1:
        sys.exit("not a 32-bit little-endian ELF")
    phoff, = struct.unpack_from("<I", elf, 28)
    phentsize, phnum = struct.unpack_from("<HH", elf, 42)
    for i in range(phnum):
        p_type, p_offset, _vaddr, p_paddr, p_filesz = struct.unpack_from(
            "<IIIII", elf, phoff + i * phentsize)
        if p_type == 1 and p_filesz and p_paddr < 0x2000_0000:
            yield p_paddr, elf[p_offset:p_offset + p_filesz]


def main():
    elf_path, out_path = sys.argv[1:3]
    with open(elf_path, "rb") as f:
        elf = f.read()
    image = {}
    for addr, data in segments(elf):
        for i, b in enumerate(data):
            image[addr + i] = b
    start = min(image) & ~(PAYLOAD - 1)
    end = max(image) + 1
    blocks = []
    for addr in range(start, end, PAYLOAD):
        chunk = bytes(image.get(a, 0xFF) for a in range(addr, addr + PAYLOAD))
        if any(a in image for a in range(addr, addr + PAYLOAD)):
            blocks.append((addr, chunk))
    out = bytearray()
    for n, (addr, chunk) in enumerate(blocks):
        header = struct.pack("<IIIIIIII", 0x0A324655, 0x9E5D5157, 0x00002000,
                             addr, PAYLOAD, n, len(blocks), FAMILY)
        out += header + chunk + bytes(476 - PAYLOAD) + struct.pack("<I", 0x0AB16F30)
    with open(out_path, "wb") as f:
        f.write(out)
    print(f"{out_path}: {len(blocks)} blocks, 0x{start:05X}-0x{end:05X}")


if __name__ == "__main__":
    main()
