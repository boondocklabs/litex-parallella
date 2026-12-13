use std::{
    fs::{File, OpenOptions},
    io,
    ops::Range,
    os::{fd::AsRawFd, unix::fs::FileExt},
    path::Path,
};

use ratatui_core::{
    backend::{Backend, ClearType, WindowSize},
    buffer::Cell,
    layout::{Position, Size},
    style::{Color, Modifier},
};
use unicode_width::UnicodeWidthStr;

pub const DEVICE_PATH: &str = "/dev/parallella-hdmi-text";
const BLANK: [u8; 2] = [b' ', 0x0f];
const PALETTE: [[u8; 3]; 16] = [
    [0, 0, 0],
    [170, 0, 0],
    [0, 170, 0],
    [170, 85, 0],
    [0, 0, 170],
    [170, 0, 170],
    [0, 170, 170],
    [170, 170, 170],
    [85, 85, 85],
    [255, 85, 85],
    [85, 255, 85],
    [255, 255, 85],
    [85, 85, 255],
    [255, 85, 255],
    [85, 255, 255],
    [255, 255, 255],
];

/// A Ratatui backend for the Parallella HDMI text device.
///
/// On page-flip capable gateware, changed frames are presented during vertical blanking.
/// On older gateware, the backend writes contiguous runs of changed cells. The device
/// is held open exclusively until the backend is dropped.
pub struct HdmiTextBackend {
    device: File,
    size: Size,
    cells: Vec<[u8; 2]>,
    displayed: Vec<[u8; 2]>,
    cursor: Position,
    cursor_visible: bool,
    page_flip: bool,
}

impl HdmiTextBackend {
    /// Open the device and read its geometry from the kernel driver.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let device = OpenOptions::new().read(true).write(true).open(path)?;
        let mut geometry = [0u32; 2];
        // _IOR('H', 0, [u32; 2]) on the Parallella's ARM Linux kernel.
        // SAFETY: geometry supplies the writable eight-byte output required by the ioctl.
        let result = unsafe {
            libc::ioctl(
                device.as_raw_fd(),
                0x8008_4800_u32 as _,
                geometry.as_mut_ptr(),
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut front = 0u32;
        // SAFETY: GET_FRONT writes one u32 to front on a page-flip capable driver.
        let result = unsafe { libc::ioctl(device.as_raw_fd(), 0x8004_4802_u32 as _, &mut front) };
        let page_flip = if result == 0 {
            true
        } else {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ENOTTY) {
                return Err(error);
            }
            false
        };
        let mut backend = Self::with_geometry(device, geometry)?;
        backend.page_flip = page_flip;
        Ok(backend)
    }

    fn with_geometry(device: File, [width, height]: [u32; 2]) -> io::Result<Self> {
        let count = width
            .checked_mul(height)
            .filter(|&count| count > 0 && count <= 0x4000)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid HDMI text geometry")
            })? as usize;
        Ok(Self {
            device,
            size: Size::new(width as u16, height as u16),
            cells: vec![BLANK; count],
            // A zero glyph is never emitted, so it forces the first write or a retry.
            displayed: vec![[0; 2]; count],
            cursor: Position::ORIGIN,
            cursor_visible: false,
            page_flip: false,
        })
    }

    fn index(&self, x: u16, y: u16) -> usize {
        usize::from(y) * usize::from(self.size.width) + usize::from(x)
    }

    fn flush_cells(&mut self) -> io::Result<()> {
        if self.page_flip {
            if self.cells != self.displayed {
                let bytes = self.cells.as_flattened();
                let frame = [bytes.as_ptr() as usize as u64, bytes.len() as u64];
                // SAFETY: The ioctl reads frame and copies the referenced bytes synchronously.
                let result = unsafe {
                    libc::ioctl(
                        self.device.as_raw_fd(),
                        0x4010_4801_u32 as _,
                        frame.as_ptr(),
                    )
                };
                if result < 0 {
                    // The requested flip may complete after a timeout. Force a fresh present.
                    self.displayed.fill([0; 2]);
                    return Err(io::Error::last_os_error());
                }
                self.displayed.copy_from_slice(&self.cells);
            }
            return Ok(());
        }
        let mut start = 0;
        while let Some(skip) = self.cells[start..]
            .iter()
            .zip(&self.displayed[start..])
            .position(|(cell, displayed)| cell != displayed)
        {
            start += skip;
            let len = self.cells[start..]
                .iter()
                .zip(&self.displayed[start..])
                .take_while(|(cell, displayed)| cell != displayed)
                .count();
            let end = start + len;
            let cells = &self.cells[start..end];
            let displayed = &mut self.displayed[start..end];
            if let Err(error) = self
                .device
                .write_all_at(cells.as_flattened(), (2 * start) as u64)
            {
                displayed.fill([0; 2]);
                return Err(error);
            }
            displayed.copy_from_slice(cells);
            start = end;
        }
        Ok(())
    }

    fn scroll(&mut self, region: Range<u16>, lines: u16, up: bool) -> io::Result<()> {
        if region.start > region.end || region.end > self.size.height {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid scroll region",
            ));
        }
        let start = self.index(0, region.start);
        let end = self.index(0, region.end);
        let shift =
            usize::from(lines.min(region.end - region.start)) * usize::from(self.size.width);
        let cells = &mut self.cells[start..end];
        let len = cells.len();
        if up {
            cells.copy_within(shift.., 0);
            cells[len - shift..].fill(BLANK);
        } else {
            cells.copy_within(..len - shift, shift);
            cells[..shift].fill(BLANK);
        }
        Ok(())
    }
}

impl Backend for HdmiTextBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        for (x, y, cell) in content {
            if x >= self.size.width || y >= self.size.height {
                continue;
            }
            let index = self.index(x, y);
            let encoded = encode(cell);
            self.cells[index] = encoded;

            // Ratatui omits the trailing cells of wide glyphs from its diff.
            let width = cell
                .symbol()
                .width()
                .clamp(1, usize::from(self.size.width - x));
            self.cells[index + 1..index + width].fill([b' ', encoded[1]]);
        }
        Ok(())
    }

    fn append_lines(&mut self, lines: u16) -> io::Result<()> {
        let y = self.cursor.y.saturating_add(lines);
        let last_row = self.size.height - 1;
        self.scroll(0..self.size.height, y.saturating_sub(last_row), true)?;
        self.set_cursor_position((self.cursor.x.saturating_add(1), y))
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = false;
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = true;
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.cursor)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let Position { x, y } = position.into();
        self.cursor = Position::new(x.min(self.size.width - 1), y.min(self.size.height - 1));
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear: ClearType) -> io::Result<()> {
        let index = self.index(self.cursor.x, self.cursor.y);
        let row = self.index(0, self.cursor.y);
        let row_end = row + usize::from(self.size.width);
        let range = match clear {
            ClearType::All => 0..self.cells.len(),
            ClearType::AfterCursor => index..self.cells.len(),
            ClearType::BeforeCursor => 0..index + 1,
            ClearType::CurrentLine => row..row_end,
            ClearType::UntilNewLine => index..row_end,
        };
        self.cells[range].fill(BLANK);
        self.flush()
    }

    fn size(&self) -> io::Result<Size> {
        Ok(self.size)
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        Ok(WindowSize {
            columns_rows: self.size,
            pixels: Size::ZERO,
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.cursor_visible {
            return self.flush_cells();
        }
        let index = self.index(self.cursor.x, self.cursor.y);
        let attr = self.cells[index][1];
        self.cells[index][1] = if attr >> 4 == attr & 0x0f {
            attr ^ 0xf0
        } else {
            attr.rotate_left(4)
        };
        let result = self.flush_cells();
        self.cells[index][1] = attr;
        result
    }

    fn scroll_region_up(&mut self, region: Range<u16>, lines: u16) -> io::Result<()> {
        self.scroll(region, lines, true)
    }

    fn scroll_region_down(&mut self, region: Range<u16>, lines: u16) -> io::Result<()> {
        self.scroll(region, lines, false)
    }
}

fn encode(cell: &Cell) -> [u8; 2] {
    let mut fg = color_index(cell.fg, 15);
    let mut bg = color_index(cell.bg, 0);
    if cell.modifier.contains(Modifier::BOLD) && fg != 0 {
        fg |= 8;
    }
    if cell.modifier.contains(Modifier::REVERSED) {
        std::mem::swap(&mut fg, &mut bg);
    }
    let glyph = if cell.modifier.contains(Modifier::HIDDEN) {
        b' '
    } else {
        match cell.symbol().chars().next().unwrap_or(' ') {
            ch @ ' '..='~' => ch as u8,
            '─' | '━' | '═' | '–' | '—' => b'-',
            '│' | '┃' | '║' => b'|',
            '\u{2500}'..='\u{257f}' => b'+',
            '▀'..='▟' => b'#',
            '•' | '·' => b'*',
            _ => b'?',
        }
    };
    [glyph, fg | (bg << 4)]
}

fn color_index(color: Color, default: u8) -> u8 {
    match color {
        Color::Reset => default,
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
        Color::Indexed(index @ 0..=15) => index,
        Color::Indexed(index @ 16..=231) => {
            let cube = [0, 95, 135, 175, 215, 255];
            let index = usize::from(index - 16);
            nearest([cube[index / 36], cube[index / 6 % 6], cube[index % 6]])
        }
        Color::Indexed(index) => nearest([8 + (index - 232) * 10; 3]),
        Color::Rgb(r, g, b) => nearest([r, g, b]),
    }
}

fn nearest(rgb: [u8; 3]) -> u8 {
    PALETTE
        .iter()
        .enumerate()
        .min_by_key(|(_, entry)| {
            entry
                .iter()
                .zip(rgb)
                .map(|(&a, b)| {
                    let delta = i32::from(a) - i32::from(b);
                    delta * delta
                })
                .sum::<i32>()
        })
        .map_or(0, |(index, _)| index as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui_core::{style::Style, terminal::Terminal};
    use ratatui_widgets::paragraph::Paragraph;

    #[test]
    fn ratatui_frames_write_driver_cells() -> io::Result<()> {
        // Use a regular file to test the same positional writes as the character device.
        let path =
            std::env::temp_dir().join(format!("parallella-hdmi-test-{}", std::process::id()));
        let device = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        std::fs::remove_file(path)?;
        let readback = device.try_clone()?;
        let mut terminal = Terminal::new(HdmiTextBackend::with_geometry(device, [4, 2])?)?;

        terminal.draw(|frame| {
            frame.render_widget(
                Paragraph::new("ABCD\nWXYZ").style(Style::new().fg(Color::LightCyan)),
                frame.area(),
            );
        })?;
        let mut screen = [0; 16];
        readback.read_exact_at(&mut screen, 0)?;
        assert_eq!(&screen, b"A\x0eB\x0eC\x0eD\x0eW\x0eX\x0eY\x0eZ\x0e");

        terminal.draw(|frame| {
            frame.render_widget(Paragraph::new("界─\nWXYZ"), frame.area());
            frame.set_cursor_position((2, 0));
        })?;
        readback.read_exact_at(&mut screen, 0)?;
        assert_eq!(&screen[..8], b"?\x0f \x0f-\xf0 \x0f");

        let backend = terminal.backend_mut();
        backend.hide_cursor()?;
        backend.flush()?;
        readback.read_exact_at(&mut screen, 0)?;
        assert_eq!(&screen[..8], b"?\x0f \x0f-\x0f \x0f");

        backend.scroll_region_down(0..2, 1)?;
        backend.flush()?;
        readback.read_exact_at(&mut screen, 0)?;
        assert_eq!(&screen, b" \x0f \x0f \x0f \x0f?\x0f \x0f-\x0f \x0f");

        backend.set_cursor_position((2, 1))?;
        backend.clear_region(ClearType::UntilNewLine)?;
        readback.read_exact_at(&mut screen, 0)?;
        assert_eq!(&screen[8..], b"?\x0f \x0f \x0f \x0f");
        Ok(())
    }
}
