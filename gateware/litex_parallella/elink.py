# SPDX-License-Identifier: BSD-2-Clause
"""Native eLink packet transport and Zynq interfaces for Parallella E16 boards."""
from functools import reduce
from operator import xor

from migen import *
from migen.genlib.cdc import MultiReg
from migen.genlib.resetsync import AsyncResetSynchronizer
from litex.soc.interconnect import axi


def packet(write, mode, address, data=0, source=0):
    return Cat(write, mode, Constant(0, 5), address, data, source)


class ELinkTXWide(Module):
    """Send eLink headers and payloads through the quarter-rate serializer."""
    def __init__(self, fifo, wait):
        self.data = Signal(64)
        self.frame = Signal(4)
        word = Signal(104)
        addr = word[8:40]
        # Write, 64-bit data mode, zero control mode, and an aligned address.
        burst_write = (fifo.dout[:8] == 0x07) & (fifo.dout[8:11] == 0)
        can_extend = Signal()
        next_address = Signal(30)  # Doubleword address with a carry bit to reject wraparound.
        self.sync += If(fifo.re,
            word.eq(fifo.dout),
            can_extend.eq(burst_write),
            next_address.eq(fifo.dout[11:40] + 1),
        )

        self.submodules.fsm = fsm = FSM(reset_state="IDLE")
        fsm.act("IDLE",
            If(~wait & fifo.readable, fifo.re.eq(1), NextState("HEADER")),
        )
        fsm.act("HEADER",
            self.data.eq(Cat(Constant(0, 16), addr[28:32], word[3:7], Constant(0, 7), ~word[0],
                addr[12:28], Constant(1, 1), word[0], word[1:3], addr[:12])),
            self.frame.eq(0b0111),
            NextState("PAYLOAD"),
        )
        fsm.act("PAYLOAD",
            self.data.eq(Cat(word[56:72], word[40:56], word[88:104], word[72:88])),
            self.frame.eq(0b1111),
            # Holding FRAME high sends another payload at the receiver's
            # implicit next address. WAIT ends the burst after this payload.
            If(~wait & fifo.readable,
                fifo.re.eq(1),
                # A full header starts with a deasserted FRAME pair, which
                # separates it from the preceding packet without an idle group.
                If(~(can_extend & burst_write & (next_address == fifo.dout[11:40])),
                    NextState("HEADER"),
                ),
            ).Else(NextState("IDLE")),
        )


class ELinkRX(Module):
    """Reassemble full packets and the four-pair burst continuation format."""
    def __init__(self, fifo, data, frame):
        self.overflow = Signal()
        index = Signal(3)
        sample = Signal(112)
        addr = Signal(32)
        header = Signal(8)
        continuation = Signal()
        next_address = Signal(32)
        pending = Signal()
        output = Signal(104)
        # Q1 is the first byte, Q2 the second byte of each physical pair.
        complete = Signal(112)
        self.comb += complete.eq(Cat(sample[:96], data))
        def reverse_word(value):
            return Cat(value[24:32], value[16:24], value[8:16], value[:8])
        decoded_addr = Cat(complete[44:48], complete[32:40], complete[24:32],
                           complete[16:24], complete[8:12])
        decoded_header = Cat(complete[41], complete[42:44], complete[12:16], Constant(0, 1))
        destination, flags = Signal(32), Signal(8)
        self.comb += [destination.eq(Mux(continuation, next_address, decoded_addr)),
                      flags.eq(Mux(continuation, header, decoded_header))]
        self.comb += [fifo.we.eq(pending & fifo.writable), fifo.din.eq(output)]
        self.sync += [
            next_address.eq(addr + 8),
            pending.eq(frame & (index == 6)),
            If(frame & (index == 6),
                output.eq(Cat(flags, destination, reverse_word(complete[48:80]),
                              reverse_word(complete[80:112])))),
            If(~frame, index.eq(0), continuation.eq(0)),
            If(frame,
                Case(index, {i: sample[16*i:16*(i+1)].eq(data) for i in range(7)}),
                If(index == 6,
                    If(~fifo.writable, self.overflow.eq(1)),
                    addr.eq(destination), header.eq(flags),
                    continuation.eq(1), index.eq(3),
                ).Else(index.eq(index + 1)),
            ),
        ]


class ELinkPHY(Module):
    """7-series source-synchronous DDR I/O, clocks, and Epiphany reset sequencing."""
    def __init__(self, platform, tx_fifo, rx_fifo, tx_frequency=400):
        tx_divider = {300: 4, 400: 3}[tx_frequency]
        self.soft_reset = Signal()
        self.active = Signal()
        self.chip_nreset = Signal()
        self.rx_diagnostics = Signal(26)
        for name in ("etx", "etx90", "etx_div4", "erx", "eref"):
            setattr(self.clock_domains, "cd_" + name, ClockDomain(name))
        locked = Signal()
        fb = Signal()
        outputs = [Signal() for _ in range(5)]
        phase = Signal(3)
        delay = Signal(19)
        hold = Signal()
        self.comb += hold.eq((phase == 0) | (phase == 2) | (phase == 3))
        self.sync.ps7 += [
            delay.eq(delay + 1),
            If(self.soft_reset, phase.eq(0), delay.eq(0)).Elif(delay == 0,
                Case(phase, {0: phase.eq(1), 1: If(locked, phase.eq(2)),
                             2: phase.eq(3), 3: phase.eq(4),
                             4: If(locked, phase.eq(5))})),
        ]
        self.specials += Instance("MMCME2_BASE", p_CLKIN1_PERIOD=10.0,
            p_CLKFBOUT_MULT_F=12.0, p_DIVCLK_DIVIDE=1,
            p_CLKOUT0_DIVIDE_F=2.0, p_CLKOUT1_DIVIDE=tx_divider,
            p_CLKOUT2_DIVIDE=tx_divider, p_CLKOUT2_PHASE=90.0,
            p_CLKOUT3_DIVIDE=6, p_CLKOUT4_DIVIDE=4 * tx_divider,
            i_CLKIN1=ClockSignal("ps7"), i_CLKFBIN=fb, o_CLKFBOUT=fb,
            i_RST=ResetSignal("ps7") | hold, i_PWRDWN=0, o_LOCKED=locked,
            **{"o_CLKOUT"+str(i): signal for i, signal in enumerate(outputs)})
        cclk = Signal()
        self.specials += Instance("BUFIO", i_I=outputs[0], o_O=cclk)
        for source, dest in ((outputs[1], self.cd_etx.clk),
                             (outputs[2], self.cd_etx90.clk), (outputs[3], self.cd_eref.clk),
                             (outputs[4], self.cd_etx_div4.clk)):
            self.specials += Instance("BUFG", i_I=source, o_O=dest)
        cclk_pad = platform.request("epiphany_clk")
        cclk_out = Signal()
        self.specials += [Instance("ODDR", p_DDR_CLK_EDGE="SAME_EDGE", i_C=cclk,
            i_CE=1, i_D1=1, i_D2=0, i_R=0, i_S=0, o_Q=cclk_out),
            Instance("OBUFDS", i_I=cclk_out, o_O=cclk_pad.p, o_OB=cclk_pad.n)]
        self.comb += [self.chip_nreset.eq(phase >= 3),
                     platform.request("epiphany_reset_n").eq(self.chip_nreset)]
        rx = platform.request("elink_rx")
        rx_in = Signal()
        rx_io_clk = Signal()
        self.specials += [Instance("IBUFDS", i_I=rx.clk_p, i_IB=rx.clk_n, o_O=rx_in),
            Instance("BUFIO", i_I=rx_in, o_O=rx_io_clk),
            Instance("BUFG", i_I=rx_in, o_O=self.cd_erx.clk)]
        platform.add_period_constraint(rx.clk_p, 3.333)
        # RX is forwarded by the remote chip. Only Gray-pointer synchronizers
        # and dual-port FIFO storage cross between RX and the PS/TX domains.
        platform.toolchain.pre_placement_commands.append(
            "set_clock_groups -asynchronous -group [get_clocks elink_rx_clk_p] "
            "-group [get_clocks clk_fpga_0] -group [get_clocks -of_objects "
            "[get_pins -hier -filter {{REF_PIN_NAME == CLKOUT1 || REF_PIN_NAME == CLKOUT2 || REF_PIN_NAME == CLKOUT4}}]]")
        # The receive datapath uses the forwarded clock directly. IDELAYCTRL has
        # an independent 200 MHz reference so it can start before RX is running.
        ready = Signal()
        self.specials += Instance("IDELAYCTRL", i_REFCLK=self.cd_eref.clk,
            i_RST=~locked, o_RDY=ready)
        data = Signal(16)
        frame = Signal()
        for i in range(9):
            raw, delayed, q1, q2 = Signal(), Signal(), Signal(), Signal()
            p, n = (rx.data_p[i], rx.data_n[i]) if i < 8 else (rx.frame_p, rx.frame_n)
            self.specials += [Instance("IBUFDS", p_DIFF_TERM="TRUE", i_I=p, i_IB=n, o_O=raw),
                Instance("IDELAYE2", p_DELAY_SRC="IDATAIN", p_IDELAY_TYPE="FIXED",
                    p_IDELAY_VALUE=0, p_REFCLK_FREQUENCY=200.0,
                    i_C=self.cd_eref.clk, i_CE=0, i_INC=0, i_LD=0, i_LDPIPEEN=0,
                    i_CINVCTRL=0, i_CNTVALUEIN=0, i_REGRST=0, i_DATAIN=0,
                    i_IDATAIN=raw, o_DATAOUT=delayed),
                Instance("IDDR", p_DDR_CLK_EDGE="SAME_EDGE_PIPELINED", p_SRTYPE="SYNC",
                    i_C=rx_io_clk, i_CE=1, i_D=delayed, i_R=0, i_S=0, o_Q1=q1, o_Q2=q2)]
            if i < 8:
                self.comb += [data[i].eq(q1), data[i+8].eq(q2)]
            else:
                self.comb += frame.eq(q1)
        self.submodules.rx = ClockDomainsRenamer("erx")(ELinkRX(rx_fifo, data, frame))
        wait_pad = platform.request("elink_rx_wait")
        rx_wait = Signal()
        self.comb += rx_wait.eq(rx_fifo.almost_full | ~self.chip_nreset)
        self.specials += [Instance("OBUFDS", i_I=rx_wait, o_O=wait_pad.rd_p, o_OB=wait_pad.rd_n),
                         Instance("OBUFDS", i_I=rx_wait, o_O=wait_pad.wr_p, o_OB=wait_pad.wr_n)]
        rd_wait = platform.request("elink_tx_rd_wait")
        wr_pad = platform.request("elink_tx_wr_wait")
        wr_wait = Signal()
        rd_wait_sync, wr_wait_sync = Signal(), Signal()
        self.specials += Instance("IBUFDS", p_DIFF_TERM="TRUE", i_I=wr_pad.p, i_IB=wr_pad.n, o_O=wr_wait)
        self.specials += [MultiReg(rd_wait, rd_wait_sync, "etx"), MultiReg(wr_wait, wr_wait_sync, "etx")]
        # Synchronize at wire rate so a continuous burst can stop promptly.
        # Stretch short WAIT pulses so the related quarter-rate clock sees them.
        wait_now = rd_wait_sync | wr_wait_sync
        wait_history = Signal(3)
        self.sync.etx += wait_history.eq(Cat(wait_now, wait_history[:2]))
        tx_wait = Signal()
        # Sample halfway through the serializer group to leave time for the
        # FIFO and framing decision on the next rising edge.
        self.specials += Instance("FDRE", p_IS_C_INVERTED=1, i_C=self.cd_etx_div4.clk,
            i_CE=1, i_D=wait_now | (wait_history != 0), i_R=ResetSignal("etx_div4"), o_Q=tx_wait)
        self.submodules.tx = ClockDomainsRenamer("etx_div4")(ELinkTXWide(tx_fifo, tx_wait))
        tx_pad = platform.request("elink_tx")
        for i in range(9):
            signal = Signal()
            if i < 8:
                values = [self.tx.data[16 * (n//2) + i + (8 if n % 2 == 0 else 0)] for n in range(8)]
            else:
                values = [self.tx.frame[3 - n//2] for n in range(8)]
            ports = {"i_D" + str(n+1): value for n, value in enumerate(values)}
            self.specials += Instance("OSERDESE2", p_DATA_RATE_OQ="DDR", p_DATA_WIDTH=8,
                p_SERDES_MODE="MASTER", p_INIT_OQ=0, p_SRVAL_OQ=0,
                p_DATA_RATE_TQ="SDR", p_TRISTATE_WIDTH=1,
                i_CLK=self.cd_etx.clk, i_CLKDIV=self.cd_etx_div4.clk,
                i_OCE=1, i_RST=ResetSignal("etx_div4"), o_OQ=signal,
                i_SHIFTIN1=0, i_SHIFTIN2=0, i_T1=0, i_T2=0, i_T3=0, i_T4=0,
                i_TBYTEIN=0, i_TCE=0, **ports)
            p, n = (tx_pad.data_p[i], tx_pad.data_n[i]) if i < 8 else (tx_pad.frame_p, tx_pad.frame_n)
            self.specials += Instance("OBUFDS", i_I=signal, o_O=p, o_OB=n)
        tx_clock_out = Signal()
        self.specials += [Instance("ODDR", p_DDR_CLK_EDGE="SAME_EDGE", i_C=self.cd_etx90.clk,
            i_CE=1, i_D1=1, i_D2=0, i_R=0, i_S=0, o_Q=tx_clock_out),
            Instance("OBUFDS", i_I=tx_clock_out, o_O=tx_pad.clk_p, o_OB=tx_pad.clk_n)]
        for domain in (self.cd_etx, self.cd_etx90, self.cd_etx_div4, self.cd_erx):
            self.specials += AsyncResetSynchronizer(domain, ~self.chip_nreset | ResetSignal("ps7"))
        count = Signal(8)
        gray = Signal(8)
        synced = Signal(8)
        self.sync.erx += [count.eq(count + 1), gray.eq(count ^ (count >> 1))]
        self.specials += MultiReg(gray, synced, "ps7")
        self.comb += [self.active.eq((phase == 5) & ready),
                     self.rx_diagnostics.eq(Cat(locked, ready, synced))]


class ELinkPacketFIFO(Module):
    """Gray-pointer dual-clock FIFO with early eLink backpressure."""
    def __init__(self, depth=64):
        bits = (depth - 1).bit_length()
        assert depth == 1 << bits
        self.din, self.dout = Signal(104), Signal(104)
        self.we, self.re = Signal(), Signal()
        self.readable, self.writable = Signal(), Signal(reset=1)
        self.reset_write, self.reset_read = Signal(), Signal()
        self.almost_full = Signal()
        write, read = Signal(bits+1), Signal(bits+1)
        wgray, rgray = Signal(bits+1), Signal(bits+1)
        wsynced, rsynced = Signal(bits+1), Signal(bits+1)
        next_write, next_read = Signal(bits+1), Signal(bits+1)
        self.comb += [next_write.eq(write + (self.we & self.writable)),
                      next_read.eq(read + (self.re & self.readable))]
        self.specials += [MultiReg(wgray, wsynced, "read"), MultiReg(rgray, rsynced, "write")]
        self.sync.write += If(self.reset_write, write.eq(0), wgray.eq(0), self.writable.eq(1)).Else(
            write.eq(next_write), wgray.eq(next_write ^ (next_write >> 1)),
            self.writable.eq((next_write ^ (next_write >> 1)) != (rsynced ^ (3 << (bits - 1)))))
        self.sync.read += If(self.reset_read, read.eq(0), rgray.eq(0), self.readable.eq(0)).Else(
            read.eq(next_read), rgray.eq(next_read ^ (next_read >> 1)),
            self.readable.eq((next_read ^ (next_read >> 1)) != wsynced))
        memory = Memory(104, depth)
        self.specials += memory
        writer = memory.get_port(write_capable=True, clock_domain="write")
        reader = memory.get_port(async_read=True, clock_domain="read")
        self.specials += writer, reader
        self.comb += [writer.adr.eq(write[:bits]), writer.dat_w.eq(self.din),
            writer.we.eq(self.we & self.writable & ~self.reset_write),
            reader.adr.eq(read[:bits]), self.dout.eq(reader.dat_r)]
        consumed = Signal(bits+1)
        for i in range(bits+1):
            self.sync.write += consumed[i].eq(reduce(xor, [rsynced[j] for j in range(i, bits+1)]))
        level = Signal(bits+1)
        self.sync.write += level.eq(write - consumed)
        # Registered early warning leaves 48 packet slots for synchronization
        # latency and traffic already committed by the remote transmitter.
        self.sync.write += self.almost_full.eq(level >= depth - 48)


class EpiphanyELink(Module):
    """AXI host requests, tagged DMA packets and bounded DDR access over native eLink."""
    def __init__(self, platform, bus, dma=None, external=None, external_enable=None, tx_frequency=400):
        self.submodules.tx_fifo = tx = ClockDomainsRenamer({"write": "ps7", "read": "etx_div4"})(ELinkPacketFIFO())
        self.submodules.rx_fifo = rx = ClockDomainsRenamer({"write": "erx", "read": "ps7"})(ELinkPacketFIFO())
        self.submodules.phy = phy = ELinkPHY(platform, tx, rx, tx_frequency)
        self.active = phy.active
        self.chip_nreset = phy.chip_nreset
        self.rx_diagnostics = phy.rx_diagnostics
        self.comb += [tx.reset_write.eq(~phy.chip_nreset), tx.reset_read.eq(ResetSignal("etx_div4")),
                     rx.reset_write.eq(ResetSignal("erx")), rx.reset_read.eq(~phy.chip_nreset)]
        lite = axi.AXILiteInterface(data_width=32, address_width=32)
        self.submodules.adapter = ClockDomainsRenamer("ps7")(axi.AXI2AXILite(bus, lite))
        cpu_tx_valid, cpu_tx_ready, cpu_rx_valid = Signal(), Signal(), Signal()
        cpu_tx_packet, cpu_rx_packet = Signal(104), Signal(104)
        cpu_pending = Signal()
        address, value, received = Signal(32), Signal(32), Signal(32)
        strobe = Signal(4)
        write_error = Signal()
        local = Signal()
        reset = Signal(2)
        self.comb += [phy.soft_reset.eq(reset != 0), local.eq(address[20:] == 0x810),
                     lite.b.resp.eq(Mux(write_error, 2, 0)), lite.r.data.eq(received), lite.r.resp.eq(0)]
        cpu = FSM(reset_state="IDLE")
        self.submodules.cpu = ClockDomainsRenamer("ps7")(cpu)
        cpu.act("IDLE", lite.aw.ready.eq(1), lite.ar.ready.eq(~lite.aw.valid),
            If(lite.aw.valid, NextValue(address, lite.aw.addr), NextState("WDATA"))
            .Elif(lite.ar.valid, NextValue(address, lite.ar.addr), NextState("READ")))
        cpu.act("WDATA", lite.w.ready.eq(1),
            If(lite.w.valid, NextValue(value, lite.w.data), NextValue(strobe, lite.w.strb),
                NextValue(write_error, 0), NextState("WRITE")))
        # Device MMIO callers use aligned words. Byte stores are emitted as
        # individual packets so arbitrary AXI byte strobes preserve their meaning.
        byte = Signal(2)
        cpu_default = packet(Constant(1, 1), Constant(0, 2),
            (address + byte)[:32], Cat((value >> (byte << 3))[:8], Constant(0, 24)), Constant(0, 32))
        self.comb += cpu_tx_packet.eq(cpu_default)
        cpu.act("WRITE",
            If(local,
                If(address[:20] == 0xf0200,
                    If(strobe[0], NextValue(reset, value[:2]))),
                NextState("BRESP"),
            ).Elif(strobe == 0, NextState("BRESP"))
            .Elif(strobe == 15, NextState("WORD"))
            .Else(NextValue(byte, 0), NextState("BYTES")))
        cpu.act("WORD", cpu_tx_valid.eq(1),
            cpu_tx_packet.eq(packet(Constant(1, 1), Constant(2, 2), address, value, Constant(0, 32))),
            If(cpu_tx_ready, NextState("BRESP")))
        cpu.act("BYTES",
            cpu_tx_valid.eq(Array(strobe)[byte]),
            If(~Array(strobe)[byte] | cpu_tx_ready,
                If(byte == 3, NextState("BRESP")).Else(NextValue(byte, byte + 1))))
        cpu.act("BRESP", lite.b.valid.eq(1), If(lite.b.ready, NextState("IDLE")))
        cpu.act("READ",
            If(local, NextValue(received, Mux(address[:20] == 0xf0200, reset, 0)), NextState("RRESP"))
            .Else(NextValue(cpu_pending, 1), NextState("RPACKET")))
        cpu.act("RPACKET", cpu_tx_valid.eq(1),
            cpu_tx_packet.eq(packet(Constant(0, 1), Constant(2, 2), address,
                                    Constant(0, 32), Constant(0x810d0000, 32))),
            If(cpu_tx_ready, NextState("WAIT")))
        cpu.act("WAIT", If(cpu_rx_valid,
            NextValue(received, cpu_rx_packet[40:72]), NextValue(cpu_pending, 0), NextState("RRESP")))
        cpu.act("RRESP", lite.r.valid.eq(1), If(lite.r.ready, NextState("IDLE")))
        # DDR requests are serviced in order. Every accepted read response is
        # enqueued before the next request can replace its return address.
        ddr_tx_valid, ddr_tx_ready = Signal(), Signal()
        ddr_tx_packet = Signal(104)
        ext_rx_valid, ext_rx_ready = Signal(), Signal()
        if external is not None:
            hp = external
            saved = Signal(104)
            ext = FSM(reset_state="IDLE")
            self.submodules.external = ClockDomainsRenamer("ps7")(ext)
            phys = Signal(32)
            mode = saved[1:3]
            lane = saved[8:11]
            count = Signal(4)
            self.comb += [phys.eq(0x3e000000 | saved[8:33]),
                count.eq(1 << mode), hp.aw.addr.eq(phys), hp.ar.addr.eq(phys),
                hp.aw.size.eq(mode), hp.ar.size.eq(mode), hp.aw.burst.eq(1), hp.ar.burst.eq(1),
                hp.aw.len.eq(0), hp.ar.len.eq(0),
                hp.w.data.eq(saved[40:104] << (lane << 3)),
                hp.w.strb.eq(((1 << count) - 1) << lane), hp.w.last.eq(1),
                ddr_tx_packet.eq(packet(Constant(1, 1), mode, saved[72:104],
                    (hp.r.data >> (lane << 3))[:32],
                    Mux(mode == 3, (hp.r.data >> (lane << 3))[32:64], 0)))]
            ext.act("IDLE", ext_rx_ready.eq(1),
                If(ext_rx_valid, NextValue(saved, rx.dout),
                    If(rx.dout[0], NextState("AW")).Else(NextState("AR"))))
            ext.act("AW", hp.aw.valid.eq(1), If(hp.aw.ready, NextState("W")))
            ext.act("W", hp.w.valid.eq(1), If(hp.w.ready, NextState("B")))
            ext.act("B", hp.b.ready.eq(1), If(hp.b.valid, NextState("IDLE")))
            ext.act("AR", hp.ar.valid.eq(1), If(hp.ar.ready, NextState("R")))
            ext.act("R", ddr_tx_valid.eq(hp.r.valid), hp.r.ready.eq(ddr_tx_ready),
                If(hp.r.valid & ddr_tx_ready, NextState("IDLE")))
        is_external = Signal()
        is_reply = Signal()
        self.comb += [is_external.eq((rx.dout[33:40] == 0x47) & (external_enable if external_enable is not None else 0)),
                     is_reply.eq(rx.dout[28:40] == 0x810),
                     ext_rx_valid.eq(rx.readable & is_external),
                     cpu_rx_valid.eq(rx.readable & is_reply & ~rx.dout[23] & cpu_pending),
                     cpu_rx_packet.eq(rx.dout)]
        if dma is not None:
            self.comb += [dma.rx.valid.eq(rx.readable & is_reply & rx.dout[23]),
                dma.rx.packet.eq(rx.dout), dma.push.valid.eq(rx.readable & ~is_reply & ~is_external),
                dma.push.packet.eq(rx.dout),
                rx.re.eq(rx.readable & Mux(is_external, ext_rx_ready,
                    Mux(is_reply, Mux(rx.dout[23], dma.rx.ready, 1), dma.push.ready)))]
        else:
            self.comb += rx.re.eq(rx.readable & Mux(is_external, ext_rx_ready, 1))
        # GP1 and DDR completions take precedence over bulk DMA requests.
        self.comb += [tx.we.eq(phy.active & tx.writable & (ddr_tx_valid | cpu_tx_valid |
                       (dma.tx.valid if dma is not None else 0))),
            tx.din.eq(Mux(ddr_tx_valid, ddr_tx_packet, Mux(cpu_tx_valid, cpu_tx_packet,
                      dma.tx.packet if dma is not None else 0))),
            ddr_tx_ready.eq(phy.active & tx.writable),
            cpu_tx_ready.eq(phy.active & tx.writable & ~ddr_tx_valid)]
        if dma is not None:
            self.comb += dma.tx.ready.eq(phy.active & tx.writable & ~ddr_tx_valid & ~cpu_tx_valid)
