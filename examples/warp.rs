use std::{f32::consts::TAU, fs, io, time::Instant};

use parallella::hdmi_text::{HdmiTextBackend, DEVICE_PATH};
use ratatui_core::{
    layout::{Alignment, Rect},
    style::{Color, Modifier, Style},
    terminal::Terminal,
};
use ratatui_widgets::paragraph::Paragraph;

struct Ray {
    angle: u32,
    depth: u32,
    light: u8,
    grain: u8,
    star: bool,
}

fn rays(width: u16, height: u16) -> Vec<Ray> {
    let mut rays = Vec::with_capacity(usize::from(width) * usize::from(height));
    for row in 0..height {
        for col in 0..width {
            let x = (f32::from(col) + 0.5 - f32::from(width) * 0.5) / f32::from(height);
            let y = (f32::from(row) + 0.5 - f32::from(height) * 0.5) * 2.0 / f32::from(height);
            let radius = (x * x + y * y).sqrt();
            let angle = ((y.atan2(x) / TAU + 0.5) * 65_536.0) as u32;
            let depth = (8_900.0 / (radius + 0.06)) as u32;
            let light = ((radius - 0.035).clamp(0.0, 1.05) * 225.0) as u8;
            let seed = (u32::from(col) + (u32::from(row) << 12)).wrapping_mul(0x9e37_79b1);
            let grain = ((seed ^ (seed >> 17)) >> 24) as u8;
            rays.push(Ray {
                angle,
                depth,
                light,
                grain,
                star: seed.rotate_right(13) & 0xff == 0,
            });
        }
    }
    rays
}

const CYAN: [Color; 6] = [
    Color::Black,
    Color::Blue,
    Color::Blue,
    Color::LightBlue,
    Color::Cyan,
    Color::LightCyan,
];
const VIOLET: [Color; 6] = [
    Color::Black,
    Color::Blue,
    Color::Magenta,
    Color::Magenta,
    Color::LightMagenta,
    Color::White,
];

fn main() -> io::Result<()> {
    let mut terminal = Terminal::new(HdmiTextBackend::open(DEVICE_PATH)?)?;
    let size = terminal.size()?;
    let rays = rays(size.width, size.height);
    let host = fs::read_to_string("/proc/sys/kernel/hostname")?;
    let footer = format!(
        "{}   /   FPGA TEXT SCANOUT   /   VBLANK PAGE FLIPS",
        host.trim()
    );
    let start = Instant::now();
    let once = std::env::var_os("PARALLELLA_DEMO_ONCE").is_some();
    let mut window_start = start;
    let mut frames = 0;
    let mut reports = 0;

    loop {
        let elapsed = start.elapsed().as_secs_f32();
        let advance = (elapsed * 9_600.0) as u32;
        let spin = ((elapsed * 0.43).sin() * 4_600.0 + 4_600.0) as u32;
        terminal.draw(|frame| {
            let area = frame.area();
            for (cell, ray) in frame.buffer_mut().content.iter_mut().zip(&rays) {
                let along = ray.depth.wrapping_add(advance);
                let across = ray.angle.wrapping_add(spin).wrapping_add(ray.depth / 4);
                let ring = (along >> 5) & 255;
                let spoke = (across >> 4) & 255;
                let ring_dist = ring.min(255 - ring);
                let spoke_dist = spoke.min(255 - spoke);
                let band = ((across >> 12) ^ (along >> 13)) & 1;
                let palette = if band == 0 { &CYAN } else { &VIOLET };
                let light = u32::from(ray.light);

                if light < 22 {
                    if ray.star {
                        cell.set_symbol(".").set_fg(Color::LightCyan);
                    }
                    continue;
                }
                let mut level = if band == 0 { 1 } else { 0 };
                if ring_dist < 18 + light / 12 {
                    level =
                        3 + usize::from(light >= 120) + usize::from(ring_dist < 7 && light > 170);
                } else if spoke_dist < 17 {
                    level = 2 + usize::from(light > 95);
                } else if ring_dist < 44 && ray.grain < 100 {
                    level += 1;
                }
                if light < 55 {
                    level = level.saturating_sub(1);
                }
                cell.set_bg(palette[level]);
                if ray.star && level < 3 {
                    cell.set_symbol(if along & 0x1000 == 0 { "." } else { "+" });
                    cell.set_fg(if band == 0 {
                        Color::LightCyan
                    } else {
                        Color::LightMagenta
                    });
                } else if ring_dist < 8 && spoke_dist < 20 && light > 75 {
                    cell.set_symbol("+").set_fg(Color::White);
                }
            }

            frame.render_widget(
                Paragraph::new(" W A R P   F I E L D ").style(
                    Style::new()
                        .fg(Color::LightCyan)
                        .bg(Color::Black)
                        .add_modifier(Modifier::BOLD),
                ),
                Rect::new(2, 1, 23, 1),
            );
            let width = (footer.len() + 4) as u16;
            frame.render_widget(
                Paragraph::new(footer.as_str())
                    .alignment(Alignment::Center)
                    .style(Style::new().fg(Color::LightCyan).bg(Color::Black)),
                Rect::new(
                    area.right().saturating_sub(width + 2),
                    area.bottom().saturating_sub(2),
                    width,
                    1,
                ),
            );
        })?;
        if once {
            return Ok(());
        }
        frames += 1;
        let window = window_start.elapsed().as_secs_f64();
        if window >= 1.0 {
            reports += 1;
            if reports <= 5 {
                println!(
                    "Warp Field: {:.1} presented frames/s",
                    f64::from(frames) / window
                );
            }
            frames = 0;
            window_start = Instant::now();
        }
    }
}
