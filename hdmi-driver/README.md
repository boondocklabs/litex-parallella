# Parallella HDMI text driver

This [GPL-2.0-only](../elink-driver/COPYING) Rust module exposes the LiteX HDMI character RAM as
`/dev/parallella-hdmi-text`. Load the `--with-hdmi-text` bitstream and
initialize the ADV7513 before opening the device. Close the device and
unload the module before reprogramming the FPGA. The module maps the
board-specific GP0 addresses and checks the `TXT1` gateware signature
on open.

## Build and load

Use the prepared build tree, `Module.symvers`, and Rust compiler from the
running kernel. Two builds with the same kernel release can export
different Rust symbols.

```sh
make -C "$kernel_src" O="$kernel_build" ARCH=arm LLVM=-19 \
    CROSS_COMPILE=arm-linux-gnueabihf- RUSTC="$kernel_rustc" \
    M="$PWD/hdmi-driver" modules
sudo insmod hdmi-driver/parallella_hdmi_text.ko
```

## Character device ABI

One open file owns the screen. Each cell occupies two little-endian bytes
in row-major order. ASCII is in bits 7:0, foreground in bits 11:8, and
background in bits 15:12. Use `pread` and `pwrite` with even offsets and
lengths. The driver exposes only visible cells and returns EOF at the
end of the screen.

`_IOR('H', 0, [u32; 2])` (`0x80084800` on ARM) returns columns and rows.
The example writes cyan text at row 7, column 20, with zero-based coordinates.

```python
import fcntl
import os
import struct

with open('/dev/parallella-hdmi-text', 'r+b', buffering=0) as display:
    geometry = bytearray(8)
    fcntl.ioctl(display, 0x80084800, geometry, True)
    columns, rows = struct.unpack('<II', geometry)
    cells = b''.join(bytes((char, 0x0e)) for char in b'Hello from Linux!')
    os.pwrite(display.fileno(), cells, 2 * (7 * columns + 20))
```
