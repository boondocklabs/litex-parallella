# LiteX Parallella host tools

Linux tools and the Rust kernel module for the Adapteva Parallella LiteX target.
Build and load matching gateware from the `parallella` branch of the
`boondocklabs/litex-boards` fork. See `docs/adapteva_parallella.md` in that
checkout for the Vivado build, bitstream loading, and DMA ABI.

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

For the HP0 benchmarks, build against the build tree for the running
Rust-enabled kernel with the same architecture and toolchain. On the board:

```sh
make -C "/lib/modules/$(uname -r)/build" M="$PWD/elink-driver" modules
sudo insmod elink-driver/parallella_elink_hp.ko
```

Load the HP0 bitstream before inserting the module. The module is also required for reset control and program launch. Close the device and
remove the module before reprogramming the FPGA.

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
Reset and program launch use the HP0 driver. The SRAM test needs eLink gateware.
Keep core `0x808` and its DMA channels idle during benchmarks.

| Benchmark mode | Required gateware | Measurement |
| --- | --- | --- |
| `staging` | Staging RAM DMA | Read and write throughput |
| `coherent`, `copy`, `mapped` | HP0 DMA | Read and write throughput with each Linux buffer mode |
| `single`, `double` | HP0 DMA | Single- and double-buffered read throughput |
| `push` | HP0 DMA with push support | Double-buffered read throughput using Epiphany DMA0 |

Benchmarks print CSV to stdout and report SRAM restoration on stderr.

`run` loads a freestanding, little-endian Epiphany ELF32 executable into a
single idle E16 core. All loadable segments must fit in the core's 32 KiB
SRAM. Provide a SYNC vector and ELF entry at address zero. The command
replaces the entire local SRAM, verifies it, signals SYNC, and returns
after launch. Programs that depend on external DDR, host syscalls, or
SDK workgroup setup require a different loader.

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
