#!/usr/bin/env python3
"""Check Linux-to-Epiphany eLink by testing an idle core's local SRAM."""
import ctypes
import mmap
import os


LITEX_ID = 0x40000000
ELINK_STATUS = 0x40000008
ELINK_VERSION = 0x810F020C
CORE_ID = 0x808F0704
CORE_STATUS = 0x808F0404
SRAM_WORD = 0x80807FFC


def main():
    fd = os.open("/dev/mem", os.O_RDWR | os.O_SYNC)
    try:
        if read_word(fd, LITEX_ID) != 0x4C545850:
            raise RuntimeError("LiteX CSR bank did not respond with its expected ID.")
        link = read_word(fd, ELINK_STATUS)
        if link & 3 != 3:
            raise RuntimeError(f"Epiphany eLink is inactive (status {link:#010x}).")
        version = read_word(fd, ELINK_VERSION)
        print(f"FPGA eLink version: {version:#010x}", flush=True)
        core_id = read_word(fd, CORE_ID)
        if core_id & 0xFFF != 0x808:
            raise RuntimeError(f"Unexpected Epiphany core ID {core_id:#010x}")
        print(f"Epiphany core ID: {core_id:#010x}", flush=True)
        status = read_word(fd, CORE_STATUS)
        print(f"Epiphany core (32, 8) STATUS: {status:#010x}", flush=True)
        if status & 1:
            raise RuntimeError("Epiphany core is active; stop its program before testing SRAM.")
        with mmap.mmap(fd, mmap.PAGESIZE, offset=page(SRAM_WORD)) as mapping:
            word = ctypes.c_uint32.from_buffer(mapping, SRAM_WORD - page(SRAM_WORD))
            try:
                original = word.value
                try:
                    for pattern in (0xA5C35A96, 0x5A3CA569):
                        word.value = pattern
                        actual = word.value
                        if actual != pattern:
                            raise RuntimeError(f"SRAM returned {actual:#010x}, expected {pattern:#010x}")
                finally:
                    word.value = original
                if word.value != original:
                    raise RuntimeError("Could not verify restoration of the original SRAM word.")
            finally:
                del word
        print(f"Epiphany SRAM {SRAM_WORD:#010x}: two patterns passed; original word restored.")
    finally:
        os.close(fd)


def page(address):
    return address & ~(mmap.PAGESIZE - 1)


def read_word(fd, address):
    with mmap.mmap(fd, mmap.PAGESIZE, offset=page(address)) as mapping:
        return ctypes.c_uint32.from_buffer(mapping, address - page(address)).value


if __name__ == "__main__":
    main()
