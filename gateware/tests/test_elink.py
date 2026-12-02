# SPDX-License-Identifier: BSD-2-Clause
"""Wire-level packet checks for the native Epiphany transport."""
import unittest
from migen import Module, Signal, ClockDomain, Record
from migen.genlib.fifo import SyncFIFO
from migen.sim import run_simulation
from litex_parallella.elink import ELinkTXWide, ELinkRX, ELinkPacketFIFO


class PacketPort:
    def __init__(self):
        self.din, self.dout = Signal(104), Signal(104)
        self.we, self.re = Signal(), Signal()
        self.writable, self.readable = Signal(reset=1), Signal()


def make_packet(address, data, source, write=1, mode=3, control=0):
    return write | (mode << 1) | (control << 3) | (address << 8) | (data << 40) | (source << 72)


def wire_pairs(address, data, source, write=1, mode=3, control=0):
    # Pairs are ordered as bytes captured on rising and falling RX clock edges.
    values = [0x0000 if write else 0x0080,
              (address >> 20) & 255 | (((address >> 12) & 255) << 8),
              ((address >> 4) & 255) | (((address & 15) << 4 | mode << 2 | write << 1 | 1) << 8)]
    values[0] |= ((control << 4) | (address >> 28)) << 8
    for value in (data, source):
        values += [((value >> 24) & 255) | (((value >> 16) & 255) << 8),
                   ((value >> 8) & 255) | ((value & 255) << 8)]
    return values


class TestELink(unittest.TestCase):
    def test_receive_full_and_continuation(self):
        port = PacketPort()
        data, frame = Signal(16), Signal()
        dut = ELinkRX(port, data, frame)
        address, low, high = 0x8e000000, 0x12345678, 0x90abcdef
        observed = []
        def bench():
            yield frame.eq(0)
            yield
            pairs = wire_pairs(address, low, high)
            # A continuous frame carries only the payload for the next doubleword.
            pairs += wire_pairs(address + 8, high, low)[3:]
            for value in pairs:
                yield data.eq(value)
                yield frame.eq(1)
                yield
                if (yield port.we):
                    observed.append((yield port.din))
            yield frame.eq(0)
            yield
            if (yield port.we):
                observed.append((yield port.din))
        run_simulation(dut, bench())
        self.assertEqual(observed, [make_packet(address, low, high),
                                    make_packet(address + 8, high, low)])

    def test_transmit_packet(self):
        port = PacketPort()
        wait = Signal(reset=1)
        dut = ELinkTXWide(port, wait)
        observed = []
        address, low, high = 0x80804000, 0x12345678, 0x90abcdef
        def bench():
            yield port.dout.eq(make_packet(address, low, high))
            yield port.readable.eq(1)
            for _ in range(4):
                yield
                self.assertEqual((yield port.re), 0)
            yield wait.eq(0)
            for _ in range(22):
                yield
                if (yield port.re):
                    yield port.readable.eq(0)
                frame = (yield dut.frame)
                data = (yield dut.data)
                for pair in range(4):
                    if frame & (1 << (3 - pair)):
                        value = (data >> (16 * pair)) & 0xffff
                        observed.append((value >> 8) | ((value & 255) << 8))
        run_simulation(dut, bench())
        self.assertEqual(observed, wire_pairs(address, low, high))

    def transmit_frames(self, packets, stall_after_header=False):
        dut = Module()
        dut.submodules.fifo = fifo = SyncFIFO(104, 16)
        wait = Signal(reset=1)
        dut.submodules.tx = tx = ELinkTXWide(fifo, wait)
        frames = []
        header_cycles = []

        def bench():
            for item in packets:
                yield fifo.din.eq(make_packet(*item))
                yield fifo.we.eq(1)
                yield
            yield fifo.we.eq(0)
            yield wait.eq(0)
            remaining_stall = 0
            framed = False
            for cycle in range(4 * len(packets) + 15):
                yield
                frame, data = (yield tx.frame), (yield tx.data)
                if frame == 0b0111:
                    header_cycles.append(cycle)
                for pair in range(4):
                    if frame & (1 << (3 - pair)):
                        if not framed:
                            frames.append([])
                        value = (data >> (16 * pair)) & 0xffff
                        frames[-1].append((value >> 8) | ((value & 255) << 8))
                        framed = True
                    else:
                        framed = False
                if stall_after_header and frame == 0b0111 and len(frames) == 1:
                    remaining_stall = 4
                    yield wait.eq(1)
                elif remaining_stall:
                    remaining_stall -= 1
                    if remaining_stall == 0:
                        yield wait.eq(0)

        run_simulation(dut, bench())
        return frames, header_cycles

    def test_transmit_sequential_writes_as_bursts(self):
        addresses = [0x80804000, 0x80804008, 0x80804010, 0x80804020, 0x80804028,
                     0x80804030, 0x80804038, 0xffffffff - 7, 0]
        packets = [(address, 0x12345670 + i, 0x90abcdef - i) for i, address in enumerate(addresses)]
        packets[4] += (1, 2)     # Narrow write terminates the burst.
        packets[5] += (0, 3)     # Reads always carry their own header.
        packets[6] += (1, 3, 5)  # Special control mode always carries its own header.
        expected = [wire_pairs(*item) for item in packets]
        frames, _ = self.transmit_frames(packets)
        self.assertEqual(frames, [expected[0] + expected[1][3:] + expected[2][3:]] + expected[3:])

    def test_transmit_reads_in_consecutive_frame_groups(self):
        packets = [(0x80804000 + 8 * i, 0, 0x810d8000 + 8 * i, 0) for i in range(4)]
        frames, headers = self.transmit_frames(packets)
        self.assertEqual(frames, [wire_pairs(*item) for item in packets])
        self.assertEqual([cycle - headers[0] for cycle in headers], [0, 2, 4, 6])

    def test_transmit_wait_ends_burst_and_preserves_queued_payloads(self):
        packets = [(0x80804000 + 8 * i, 0x12345670 + i, 0x90abcdef - i) for i in range(3)]
        expected = [wire_pairs(*item) for item in packets]
        frames, headers = self.transmit_frames(packets, stall_after_header=True)
        self.assertEqual(frames, [expected[0], expected[1] + expected[2][3:]])
        self.assertGreater(headers[1] - headers[0], 2)


class TestPacketFIFO(unittest.TestCase):
    def test_async_order_and_backpressure(self):
        dut = ELinkPacketFIFO()
        values = [make_packet(0x80800000 + n * 8, n ^ 0xa5c35a96, ~n & 0xffffffff)
                  for n in range(200)]
        observed = []
        warning = []
        def writer():
            yield dut.reset_write.eq(1)
            yield
            yield dut.reset_write.eq(0)
            for value in values:
                yield dut.we.eq(0)
                yield
                while (yield dut.almost_full):
                    warning.append(True)
                    yield
                yield dut.din.eq(value)
                yield dut.we.eq(1)
                yield
            yield dut.we.eq(0)
            for _ in range(1600):
                yield
        def reader():
            yield dut.reset_read.eq(1)
            yield
            yield dut.reset_read.eq(0)
            for cycle in range(1400):
                yield dut.re.eq(0)
                yield
                if cycle % 3 == 0 and (yield dut.readable):
                    observed.append((yield dut.dout))
                    yield dut.re.eq(1)
                    yield
        run_simulation(dut, {"write": writer(), "read": reader()},
                       clocks={"write": 10, "read": 14})
        self.assertEqual(observed, values)
        self.assertTrue(warning)


class TestHostInterface(unittest.TestCase):
    def test_word_register_store_is_one_packet(self):
        from unittest.mock import patch
        from litex.soc.interconnect import axi
        from litex_parallella.elink import EpiphanyELink
        class PHY(Module):
            def __init__(self, *args):
                self.clock_domains.cd_etx_div4 = ClockDomain("etx_div4")
                self.clock_domains.cd_erx = ClockDomain("erx")
                self.active = Signal(reset=1)
                self.chip_nreset = Signal(reset=1)
                self.rx_diagnostics = Signal(26)
                self.soft_reset = Signal()
        bus = axi.AXIInterface(data_width=32, address_width=32, id_width=12, version="axi3")
        with patch("litex_parallella.elink.ELinkPHY", PHY):
            dut = EpiphanyELink(None, bus)
        observed = []
        def host():
            yield bus.aw.addr.eq(0x808f042c)
            yield bus.aw.size.eq(2)
            yield bus.aw.valid.eq(1)
            yield bus.w.data.eq(1)
            yield bus.w.strb.eq(15)
            yield bus.w.last.eq(1)
            yield bus.w.valid.eq(1)
            yield bus.b.ready.eq(1)
            aw, data = False, False
            for _ in range(100):
                yield
                if not aw and (yield bus.aw.ready):
                    aw = True
                    yield bus.aw.valid.eq(0)
                if not data and (yield bus.w.ready):
                    data = True
                    yield bus.w.valid.eq(0)
            self.assertTrue(aw and data)
        def link():
            for _ in range(300):
                yield dut.tx_fifo.re.eq(0)
                yield
                if (yield dut.tx_fifo.readable):
                    observed.append((yield dut.tx_fifo.dout))
                    yield dut.tx_fifo.re.eq(1)
                    yield
        run_simulation(dut, {"ps7": host(), "etx_div4": link()},
                       clocks={"ps7": 10, "etx_div4": 14, "erx": 6})
        self.assertEqual(observed, [make_packet(0x808f042c, 1, 0, mode=2)])


class TestCoherentDMA(unittest.TestCase):
    def test_overlaps_ddr_read_bursts_and_preserves_order(self):
        from litex.soc.interconnect import axi
        from litex_parallella.dma import ELinkHPDMA

        link = Record([
            ("write", 1),
            *[(name, [("valid", 1), ("ready", 1), ("packet", 104)]) for name in ("tx", "rx", "push")],
        ])
        bus = axi.AXIInterface(data_width=64, address_width=32, id_width=3, version="axi3",
                               aw_user_width=5, ar_user_width=5)
        dut = ELinkHPDMA(link, bus, coherent=True)
        addresses, packets, blocked = [], [], []

        def bench():
            yield dut.base.storage.eq(0x100000)
            yield dut.words.storage.eq(125)
            yield dut.command.storage.eq(3)
            yield dut.command.re.eq(1)
            yield bus.ar.ready.eq(1)
            yield
            yield dut.command.re.eq(0)
            beat = 0
            for cycle in range(360):
                yield bus.r.valid.eq(len(addresses) == 4 and beat < 63)
                yield bus.r.last.eq(beat in (15, 31, 47, 62))
                yield bus.r.data.eq((beat << 32) | (0x12340000 + beat))
                yield link.tx.ready.eq(cycle > 55 and cycle % 3 != 0)
                yield
                if (yield bus.ar.valid):
                    self.assertEqual((yield bus.ar.id), 0)
                    addresses.append(((yield bus.ar.addr), (yield bus.ar.len) + 1))
                if (yield bus.r.valid):
                    if (yield bus.r.ready):
                        beat += 1
                    else:
                        blocked.append(beat)
                if (yield link.tx.valid) and (yield link.tx.ready):
                    packets.append((yield link.tx.packet))
                if (yield dut.status.status) & 4:
                    self.assertEqual((yield dut.status.status), 4)
                    return
            self.fail("DMA did not complete")

        run_simulation(dut, bench())
        self.assertEqual(addresses, [(0x100000 + i * 128, length)
                                     for i, length in enumerate((16, 16, 16, 15))])
        self.assertEqual(packets, [make_packet(0x80804000 + i * 8, 0x12340000 + i, i,
                                              mode=2 if i == 62 else 3) for i in range(63)])
        self.assertTrue(blocked)

    def test_cache_line_writes_and_partial_tail(self):
        from litex.soc.interconnect import axi
        from litex_parallella.dma import ELinkHPDMA

        link = Record([
            ("write", 1),
            *[(name, [("valid", 1), ("ready", 1), ("packet", 104)]) for name in ("tx", "rx", "push")],
        ])
        bus = axi.AXIInterface(data_width=64, address_width=32, id_width=3, version="axi3",
                               aw_user_width=5, ar_user_width=5)
        dut = ELinkHPDMA(link, bus, coherent=True)
        addresses, strobes = [], []

        def bench():
            yield dut.base.storage.eq(0x100000)
            yield dut.words.storage.eq(15)
            yield dut.command.storage.eq(1)
            yield dut.command.re.eq(1)
            yield link.tx.ready.eq(1)
            yield bus.aw.ready.eq(1)
            yield bus.w.ready.eq(1)
            yield
            yield dut.command.re.eq(0)
            replies = []
            for _ in range(100):
                yield
                if (yield link.tx.valid):
                    request = (yield link.tx.packet)
                    mode = (request >> 1) & 3
                    address = request >> 72
                    replies.append(make_packet(address, address, 0, mode=mode))
                yield link.rx.valid.eq(bool(replies))
                if replies:
                    yield link.rx.packet.eq(replies.pop(0))
                if (yield bus.aw.valid):
                    self.assertEqual((yield bus.aw.user), 1)
                    self.assertEqual((yield bus.aw.cache), 0xf)
                    addresses.append(((yield bus.aw.addr), (yield bus.aw.len) + 1))
                yield bus.b.valid.eq(0)
                if (yield bus.w.valid):
                    last = (yield bus.w.last)
                    strobes.append(((yield bus.w.strb), last))
                    yield bus.b.valid.eq(last)
                if (yield dut.status.status) & 4:
                    self.assertEqual((yield dut.status.status), 4)
                    return
            self.fail("DMA did not complete")

        run_simulation(dut, bench())
        self.assertEqual(addresses, [(0x100000, 4), (0x100020, 3), (0x100038, 1)])
        self.assertEqual(strobes, [(0xff, 0)] * 3 + [(0xff, 1)] +
                         [(0xff, 0)] * 2 + [(0xff, 1), (0x0f, 1)])
