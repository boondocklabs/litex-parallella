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

## Ratatui

Run the example on the board once the HDMI text device is ready. The user
running the example needs read/write access to the device node.

```sh
cargo run --release --features hdmi-text --example hdmi_text
```

Warp Field is a fullscreen animated tunnel drawn with Ratatui character cells.
Run it on the Parallella after loading the HDMI text bitstream and driver.

```sh
cargo run --locked --release --features hdmi-text --example warp
```

Press Ctrl+C to exit and release the device. The animation uses vertical-blank
page flips when the FPGA bitstream and driver support them. With a root-only
device node, build as your regular user with `cargo build` and run
`sudo ./target/release/examples/warp`.

Apps can enable the `hdmi-text` Cargo feature and open the device directly.

```rust
use parallella::hdmi_text::{HdmiTextBackend, DEVICE_PATH};
use ratatui::{widgets::Paragraph, Terminal};

let mut terminal = Terminal::new(HdmiTextBackend::open(DEVICE_PATH)?)?;
terminal.draw(|frame| {
    frame.render_widget(Paragraph::new("Hello from Ratatui"), frame.area());
})?;
# Ok::<(), std::io::Error>(())
```

The backend reads the screen size from the device and presents complete
frames when page flips are available. With older gateware it writes changed
cells in contiguous runs. It renders printable ASCII, approximates common borders
and blocks, and displays other glyphs as `?`. Colors map to the gateware's
16-color palette. Input is handled separately by the application, for example
through a TTY over SSH.

## Vertical-blank presentation

With double-buffered text gateware, `_IOR('H', 2, u32)` returns the current
front page. `_IOW('H', 1, [u64; 2])` accepts two native-endian 64-bit values, the
userspace address of the packed character cells and their byte count. The
payload must contain exactly one full screen. The driver uploads it to the
inactive page and returns after the FPGA switches pages during vertical
blanking. The Ratatui backend detects and uses this interface automatically.
Positional reads and writes continue to access the visible page. Older
gateware returns `ENOTTY` for the two page-flip ioctls.
