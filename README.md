# LiteX Parallella

Native eLink gateware, a Rust CLI, and a Linux kernel module for the
Adapteva Parallella. The CLI controls Epiphany reset, verifies and
benchmarks eLink DMA, and loads Epiphany ELF programs across multiple cores.

This repository supplies the eLink PHY, controller, and DMA engines. The
companion LiteX Boards fork supplies the Parallella pins and SoC
integration. Hardware validation used a Zynq-7010 with Debian 13 armhf,
Linux 6.18.62 with Rust enabled, and native eLink at 400 MHz TX / 300 MHz RX. See the
[board setup guide](docs/setup.md) for the matching gateware revision,
Linux configuration, and bitstream loading. [LiteX Boards gateware](https://github.com/boondocklabs/litex-boards/tree/parallella)

Build Debian 13 SD images or Rust-enabled kernels for both Parallella
variants with [fpga-linux](https://github.com/boondocklabs/fpga-linux).

## Build the CLI

On Linux, use `cargo build --release --locked`. To cross-build for the board
from Linux with an ARM hard-float cross compiler installed:

```sh
rustup target add armv7-unknown-linux-gnueabihf
CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc \
    cargo build --release --locked --target armv7-unknown-linux-gnueabihf
```

Copy `target/armv7-unknown-linux-gnueabihf/release/parallella` to the board.

## Build the driver

For HP0 and ACP benchmarks, build against the build tree for the running
Rust-enabled kernel with the same architecture and toolchain. On the board:

```sh
make -C "/lib/modules/$(uname -r)/build" LLVM=-19 M="$PWD/elink-driver" modules
sudo insmod elink-driver/parallella_elink_hp.ko
```

Load an HP0 or ACP bitstream before inserting the module. The ACP bitstream
advertises its coherent port at CSR offset `0x54`. The driver then uses
coherent DMA and omits explicit cache synchronization. The module is also
required for reset control and program launch. Close the device and
remove the module before reprogramming the FPGA.

For Linux access to the FPGA's HDMI character buffer, build the separate
[Rust HDMI text driver](hdmi-driver/README.md) and use a Parallella bitstream
built with `--with-hdmi-text`.

## Run on the board

Load matching LiteX gateware with the Linux FPGA manager before using the CLI.
Run from the directory containing the binary.

```sh
sudo ./parallella control status
sudo ./parallella control test
sudo ./parallella control reset
sudo ./parallella bench double --rounds 9
sudo ./parallella run program.elf --core 0x808
```

`control enable` and `control disable` release and assert chip-wide reset.
Reset and program launch use the DMA driver. The SRAM test needs eLink gateware.
Keep core `0x808` and its DMA channels idle during benchmarks.

| Benchmark mode | Required gateware | Measurement |
| --- | --- | --- |
| `staging` | Staging RAM DMA | Read and write throughput |
| `coherent`, `copy`, `mapped` | HP0 or ACP DMA | Read and write throughput with each Linux buffer mode |
| `single`, `double` | HP0 or ACP DMA | Single- and double-buffered read throughput |
| `push` | HP0 or ACP DMA with push support | Double-buffered read throughput using Epiphany DMA0 |
| `write-single` | HP0 or ACP DMA | Sustained writes including staging-buffer fill |
| `write-double` | ACP DMA | Sustained writes with CPU fill and DMA overlapped |

Benchmarks print CSV to stdout and report SRAM restoration on stderr.
The CLI uses NEON for cached DMA payload verification when supported by the
CPU. It also uses NEON to fill the staging buffer when the driver reports
a cacheable mapping through `_IO('E', 10)`. Double-buffered reads use the
batched ioctl when the driver supports it and fall back to separate
completion and submission with older modules.

### Advance a double-buffered DMA read

After submitting the first read, call `ioctl(fd, _IOW('E', 9, uint32_t[3]),
args)` with `{current_slot, next_bytes, push}`. Use slot 0 or 1, set
`push` to 0 for an eLink read or 1 to arm an Epiphany DMA push, and start
the Epiphany DMA after the ioctl returns in push mode. The next transfer uses
the opposite slot. The driver waits for the current DMA, starts the next
transfer, and returns the completed slot to the CPU. HP0 synchronizes the
completed slot before returning.
Finish the last slot with `_IOW('E', 6, uint32_t)`.

Stop accessing the next slot before calling the ioctl. A failed call never
starts the next transfer. Invalid requests leave the pending slot available
to finish with the usual wait ioctl.

### Double-buffered writes

Map two writable 16 KiB shared staging buffers at offsets `0` and `0xc000`.
Submit a write with `_IOW('E', 11, uint32_t[2])` and
`{slot, byte_count}`. After filling the opposite slot, call
`_IOW('E', 13, uint32_t[2])` with `{current_slot, next_byte_count}` to
wait for the current DMA and submit the opposite slot. Finish the last
write with `_IOW('E', 12, uint32_t)` and the pending slot number.
Keep the CPU off a submitted slot until completion returns it.
Write completion means DMA has read the whole slot and queued the last
eLink packet.

Run `parallella bench write-single` and `parallella bench write-double`
to compare one-buffer and two-buffer writes. Both time buffer fill and
transfer, including a readback of the final word to drain the eLink tail.
They verify the last full block of each round and restore the original SRAM.

### Run a multicore ELF

```sh
sudo ./parallella run program.elf --core 0x808 --rows 2 --cols 2
```

The default is one core at `0x808`. Select a rectangular group within the
4×4 E16 mesh. The loader replicates the local image into each selected core's
32 KiB SRAM and fills the SDK configuration sections when the ELF names them.
It loads and verifies all cores before signaling SYNC on each. Use a SYNC
vector and ELF entry at address zero. The command returns after launch.
Host syscalls and SDK host-side services are outside this loader's scope.

Shared ELF segments at `0x8e000000–0x8fffffff` are loaded once into Zynq DDR
at `0x3e000000–0x3fffffff`. The loader zero-fills BSS in SRAM and DDR.
External memory requires gateware built with `--with-elink-ddr` and either
the HP0 or ACP DMA option. The Linux device tree must exclude the top 32 MiB
of DDR from System RAM. The loader checks the running device tree and
requires the entire mesh to be idle before loading shared DDR. Run
`parallella control reset` to stop the program and return the eLink route
to push DMA mode.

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

## Verification

GitHub Actions checks the Linux CLI, runs the ARMv7 NEON tests under
QEMU, and simulates the eLink packet and DMA logic. The kernel module
needs the matching kernel build tree. On hardware,
`sudo ./parallella control test` verifies SRAM access and restores the
original contents. Run the benchmarks only on an idle Epiphany.

On the validated Zynq-7010 ACP setup, the 16 KiB sustained-write benchmark
measured median rates of 521 MB/s with one buffer and 756 MB/s with two.
Both modes include staging-buffer fill and a final readback. The
`mapped` benchmark alternates writes and reads and reports its own rates.

## License

The Rust CLI and eLink gateware are [BSD-2-Clause](LICENSE). The Linux
kernel module and its Kbuild Makefile are [GPL-2.0-only](elink-driver/COPYING).
