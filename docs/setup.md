# Set up a Parallella board

## Build the FPGA design

The validated host ABI pairs with revision
`8b3eece6774e25f520d156f2a03ae7b8fa6b2f21` of the companion `parallella`
branch. Use the usual LiteX and Migen build environment with Vivado. The
commands below reproduce the Zynq-7010 ACP configuration. Select the
device on your own board with `--variant z7010` or `--variant z7020`.
The 7020 target requires its own bitstream. The validated build used
Vivado 2026.1, LiteX revision `cb7527b6a2e731e6e126d34756ba2c1d9fb86f0a`,
and Migen revision `4c2ae8dfeea37f235b52acb8166f12acaaae4f7c`.
[Companion branch](https://github.com/boondocklabs/litex-boards/tree/parallella)

Run these commands from the parent of the `litex-parallella` checkout.

```sh
elink_source="$(realpath litex-parallella)"
git clone --branch parallella https://github.com/boondocklabs/litex-boards.git
cd litex-boards
git switch --detach 8b3eece6774e25f520d156f2a03ae7b8fa6b2f21
python -m litex_boards.targets.adapteva_parallella --build --variant z7010 \
    --elink-source "$elink_source" --with-elink-acp-dma --with-elink-ddr \
    --elink-tx-frequency 400 --vivado-place-directive Explore \
    --vivado-route-directive Explore --output-dir build/parallella-acp
```

To use the installed eLink package instead, run
`python -m pip install -e "$elink_source"` in the LiteX environment and
replace `--elink-source "$elink_source"` with `--with-elink`.
Both options are optional for the basic LiteX CSR target.

Use `build/parallella-acp/parallella.bit.bin` for the Linux FPGA manager.
`--with-elink-hp-dma` selects HP0 in place of coherent ACP.
Double-buffered writes require ACP. The ACP gateware matches the secure AXI
domain used by the validated Parallella boot chain.

## Linux and the Rust module

For a bootable Debian 13 SD image, select the Parallella Zynq-7010 or
Zynq-7020 profile. [fpga-linux SD image instructions](https://github.com/boondocklabs/fpga-linux/blob/main/image-builder/README.md#adapteva-parallella)

For a kernel-only build, use the matching `parallella-z7010` or
`parallella-z7020` profile. [fpga-linux kernel build instructions](https://github.com/boondocklabs/fpga-linux#kernel-packages-and-apt-repository)

Use a running ARMv7 kernel with `CONFIG_RUST=y` and a complete, matching
kernel build tree. Kernel release strings alone cannot establish Rust
module compatibility. Keep the build tree, generated Rust metadata,
`Module.symvers`, and the exact compiler used to build the running kernel.
The validated setup used Linux 6.18.62, Clang/LLVM 19, Rust 1.100.0,
and bindgen 0.71.1.

The kernel configuration starts with `multi_v7_defconfig`. Enable the
Zynq support, Rust, and the FPGA manager. Install the kernel build
dependencies and the Rust source component before running
`rustavailable`. The Linux documentation lists the build requirements.
[Linux kernel Rust quick start](https://docs.kernel.org/rust/quick-start.html)

Example cross-build on a Linux workstation with the kernel source and host
tools checked out in the current directory.

```bash
kernel_src="$PWD/linux-6.18.62"
kernel_build="$PWD/kernel-out"
host_tools="$PWD/litex-parallella"
mkdir -p "$kernel_build"
kbuild=(make -C "$kernel_src" O="$kernel_build" ARCH=arm LLVM=-19
        CROSS_COMPILE=arm-linux-gnueabihf- RUSTC="$(rustup which rustc)")
"${kbuild[@]}" rustavailable
"${kbuild[@]}" multi_v7_defconfig
"$kernel_src/scripts/config" --file "$kernel_build/.config" \
    --enable ARCH_ZYNQ --enable RUST --enable DEVMEM --enable FPGA \
    --enable FPGA_MGR_ZYNQ_FPGA --enable FPGA_BRIDGE --enable FPGA_REGION \
    --enable OF_OVERLAY --enable OF_FPGA_REGION --enable CONFIGFS_FS
"${kbuild[@]}" olddefconfig
grep -x 'CONFIG_RUST=y' "$kernel_build/.config"
"${kbuild[@]}" -j"$(nproc)" DTC_FLAGS=-@ zImage modules dtbs
"${kbuild[@]}" M="$host_tools/elink-driver" modules
```

Boot the matching kernel and `zynq-parallella.dtb` using your Parallella
boot setup. The CLI needs the kernel's `/dev/mem` policy to allow the
LiteX PL MMIO regions. The device tree includes the Zynq FPGA manager
and `/fpga-region`. Leave the normal memory map in place for SRAM-only
operations. For shared DDR ELF segments, boot with the upper 32 MiB
excluded from System RAM. For the stock 1 GiB Parallella device tree,
make a separate DTB and reduce the size of `/memory@0` to `0x3e000000`.
Boot Linux with that DTB before running programs that need shared DDR.
[Parallella QSPI boot flow](https://github.com/parallella/parallella-flash)

```sh
cp "$kernel_build/arch/arm/boot/dts/xilinx/zynq-parallella.dtb" parallella-ddr.dtb
fdtput -t x parallella-ddr.dtb /memory@0 reg 0 3e000000
```

## Program the FPGA

Stop PL users and DMA and unload `parallella_elink_hp` before changing
bitstreams. Use your distribution's FPGA loader if installed.

```sh
sudo parallella-fpga-load parallella.bit.bin
```

With a working [dtbocfg](https://github.com/ikwzm/dtbocfg) installation,
you can also apply a firmware overlay to `/fpga-region`. Save this as
`parallella-load.dts`.

```dts
/dts-v1/;
/plugin/;

/ {
    fragment@0 {
        target-path = "/fpga-region";
        __overlay__ {
            firmware-name = "litex-parallella.bin";
        };
    };
};
```

Use one owner for the region. Remove any active firmware overlay with its
original loader before applying this one.

```sh
dtc -@ -I dts -O dtb -o parallella-load.dtbo parallella-load.dts
sudo install -D -m 644 parallella.bit.bin /lib/firmware/litex-parallella.bin
mountpoint -q /sys/kernel/config || sudo mount -t configfs none /sys/kernel/config
overlay=/sys/kernel/config/device-tree/overlays/litex-parallella
sudo mkdir "$overlay"
sudo tee "$overlay/dtbo" < parallella-load.dtbo > /dev/null
printf '1\n' | sudo tee "$overlay/status" > /dev/null
cat /sys/class/fpga_manager/fpga0/state
```

Once the manager reports `operating`, insert the module and check the
link and SRAM before benchmarking.

```sh
sudo insmod parallella_elink_hp.ko
sudo ./parallella control test
sudo ./parallella bench write-single --rounds 9
sudo ./parallella bench write-double --rounds 9
```
