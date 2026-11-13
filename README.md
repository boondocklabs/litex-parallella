# LiteX Parallella host tools

Linux tools and the Rust kernel module for the Adapteva Parallella LiteX target.
Build and load matching gateware from the `parallella` branch of the
`boondocklabs/litex-boards` fork. See `docs/adapteva_parallella.md` in that
checkout for the Vivado build, bitstream loading, and DMA ABI.

## Build the tools

On Parallella Linux, or with an armhf cross compiler, run from this repository:

```sh
for src in tools/parallella_bench_elink_*.c; do
    "${CC:-cc}" -O2 -Wall -Wextra -o "${src%.c}" "$src" || exit
done
```

For the HP0 benchmarks, build against the build tree for the running
Rust-enabled kernel with the same architecture and toolchain. On the board:

```sh
make -C "/lib/modules/$(uname -r)/build" M="$PWD/elink-driver" modules
sudo insmod elink-driver/parallella_elink_hp.ko
```

Load the HP0 bitstream before inserting the module. Close the device and
remove the module before reprogramming the FPGA.

## Run on the board

Keep Epiphany core `0x808` idle during the tests. The push benchmark also
requires its DMA channels to be idle.

| Command | Required gateware | Test |
| --- | --- | --- |
| `sudo python3 tools/parallella_test_elink.py` | eLink | SRAM read/write smoke test |
| `sudo tools/parallella_bench_elink_dma` | Staging RAM DMA | Read/write throughput |
| `sudo tools/parallella_bench_elink_hp` | HP0 DMA | DDR-to-SRAM and SRAM-to-DDR throughput |
| `sudo tools/parallella_bench_elink_ping` | HP0 DMA | Double-buffered SRAM-to-DDR throughput |
| `sudo tools/parallella_bench_elink_ping --push` | HP0 DMA with push support | Double-buffered throughput using Epiphany DMA0 |

## Control Epiphany reset

Open `/dev/parallella-elink-hp` with `CAP_SYS_RAWIO` and call
`ioctl(fd, _IOW('E', 8, uint32_t), &enable)`. Pass 0 to assert chip reset
and stop eLink, or 1 to release reset and wait for eLink RX to come ready.
The chip remains in the requested state across close and reopen. Enable
controls reset and link bring-up. Board power stays on.

The ioctl returns `EBUSY` for a pending or stalled driver DMA transfer and
`ETIMEDOUT` if the requested hardware state does not arrive within 100 ms.
A timed-out request may still take effect. Stop Epiphany programs and other
GP1 users before asserting reset. DMA requires the chip and link to be ready.
